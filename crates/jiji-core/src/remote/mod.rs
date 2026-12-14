//! Desktop workspaces reached over an explicitly opened OpenSSH session.
//! Only the helper interprets filesystem paths. The client routes by opaque
//! workspace ID and never retries a command after a broken connection.
mod backend;
pub mod deploy;
mod diff;
mod server;
mod wire;

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::{BackendError, RepoSnapshot};

pub use server::serve;
use wire::{Wire, VERSION};

type Result<T> = std::result::Result<T, BackendError>;

fn failed(error: impl std::fmt::Display) -> BackendError {
    BackendError::MutationFailed(error.to_string())
}

pub fn is_remote(key: &str) -> bool {
    key.starts_with("ssh://")
}

pub fn validate_host(host: &str) -> Result<()> {
    if host.is_empty()
        || host.len() > 255
        || host.matches('@').count() > 1
        || host
            .split('@')
            .any(|part| part.is_empty() || part.starts_with('-'))
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-@:".contains(&c))
    {
        return Err(failed(
            "Enter a host, user@host or SSH alias. Set custom ports in SSH config.",
        ));
    }
    Ok(())
}

/// Suggestions only. Do not evaluate Match commands or expand includes.
/// OpenSSH handles the actual config when the user connects.
pub fn aliases(config: &Path) -> Vec<String> {
    let mut contents = String::new();
    if std::fs::File::open(config)
        .and_then(|f| f.take(1 << 20).read_to_string(&mut contents))
        .is_err()
    {
        return vec![];
    }
    let mut hosts = BTreeSet::new();
    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some((name, rest)) = line.split_once([' ', '\t', '=']) {
            if name.eq_ignore_ascii_case("host") {
                for token in rest.trim_start_matches([' ', '\t', '=']).split_whitespace() {
                    let host = token.trim_matches('"');
                    if validate_host(host).is_ok() {
                        hosts.insert(host.to_owned());
                    }
                }
            }
        }
        if hosts.len() >= 2000 {
            break;
        }
    }
    hosts.into_iter().take(2000).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub folder: String,
}

impl Endpoint {
    pub fn key(&self) -> String {
        // The folder is opaque, including drive prefixes on Windows.
        let slash = if self.folder.starts_with('/') {
            ""
        } else {
            "/"
        };
        format!("ssh://{}{slash}{}", self.host, self.folder)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Folder {
    pub path: String,
    pub parent: Option<String>,
    pub children: Vec<(String, String)>,
    pub truncated: bool,
    pub jj: bool,
    pub git: bool,
    pub can_init: bool,
}

/// An SSH session before choosing the one repository the helper may use.
pub struct Browser {
    host: String,
    platform: String,
    helper: Option<deploy::Helper>,
    wire: Wire,
}

impl Browser {
    pub fn connect(host: &str) -> Result<Self> {
        Self::launch(host, None)
    }

    pub fn in_profile(host: &str, profile: &Path) -> Result<Self> {
        Self::launch(host, deploy::receipt(host, profile)?)
    }

    fn launch(host: &str, helper: Option<deploy::Helper>) -> Result<Self> {
        let script = match &helper {
            Some(installed) => {
                if !installed.verify(host, &std::sync::atomic::AtomicBool::new(false))? {
                    return Err(failed("Helper missing. Install it again or run jiji remote use-path with the host name."));
                }
                installed.command()?
            }
            None => "jiji remote serve".into(),
        };
        let wire = Wire::connect(host, &script)?;
        let (version, platform): (u32, String) =
            wire.call("hello", VERSION, None).map_err(|err| {
                let hint = if helper.is_some() {
                    "The helper checksum matched. Check the host architecture, runtime libraries and execute permissions."
                } else {
                    "Check key access, known_hosts and jiji on the host's PATH."
                };
                failed(format!("{err}. {hint}"))
            })?;
        if version != VERSION {
            return Err(failed("Install a matching Jiji helper on the host."));
        }
        Ok(Self {
            host: host.into(),
            helper,
            platform,
            wire,
        })
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub fn browse(&self, folder: &str) -> Result<Folder> {
        self.wire.call("browse", folder, None)
    }

    pub fn select(self, folder: &str, initialize: bool) -> Result<Connection> {
        let folder: String = self.wire.call(
            if initialize { "initialize" } else { "select" },
            folder,
            None,
        )?;
        if folder.is_empty() || folder.chars().any(char::is_control) {
            return Err(failed("Invalid remote folder."));
        }
        Ok(Connection {
            endpoint: Endpoint {
                host: self.host,
                folder,
            },
            platform: self.platform,
            helper: self.helper,
            wire: self.wire,
            operation: Mutex::new(None),
            graph: Mutex::new(None),
        })
    }
}

pub struct Connection {
    endpoint: Endpoint,
    platform: String,
    helper: Option<deploy::Helper>,
    wire: Wire,
    operation: Mutex<Option<String>>,
    graph: Mutex<Option<(u64, Arc<RepoSnapshot>)>>,
}

impl Connection {
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub fn error(&self) -> Option<String> {
        self.wire.error()
    }

    pub fn disconnect(&self) {
        self.operation.lock().unwrap().take();
        self.wire.close("Disconnected.".into());
    }

    fn expected(&self) -> Result<String> {
        self.operation
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| failed("Reconnect and refresh before editing."))
    }
}

#[derive(Clone, Default)]
pub struct Hub {
    frozen: Option<(Arc<Connection>, String)>,
    connections: Arc<Mutex<HashMap<String, Arc<Connection>>>>,
}

impl Hub {
    pub fn get(&self, key: &str) -> Option<Arc<Connection>> {
        self.connections.lock().unwrap().get(key).cloned()
    }

    pub fn attach(&self, connection: Connection) -> Result<String> {
        let key = connection.endpoint.key();
        let mut connections = self.connections.lock().unwrap();
        if connections
            .get(&key)
            .is_some_and(|other| other.error().is_none())
        {
            return Err(failed("This remote workspace is already connected."));
        }
        connections.insert(key.clone(), Arc::new(connection));
        Ok(key)
    }

    pub fn reconnect(&self, key: &str) -> Result<()> {
        let previous = self.get(key).ok_or_else(|| failed("This tab is closed."))?;
        let endpoint = previous.endpoint();
        let next = Browser::launch(&endpoint.host, previous.helper.clone())?
            .select(&endpoint.folder, false)?;
        if next.endpoint != *endpoint {
            return Err(failed("The remote folder changed. Choose it again."));
        }
        let mut connections = self.connections.lock().unwrap();
        if !connections
            .get(key)
            .is_some_and(|c| Arc::ptr_eq(c, &previous))
        {
            return Err(failed("The remote session changed."));
        }
        previous.disconnect();
        connections.insert(key.into(), Arc::new(next));
        Ok(())
    }

    pub fn remove(&self, key: &str) {
        let previous = self.connections.lock().unwrap().remove(key);
        if let Some(connection) = previous {
            connection.disconnect();
        }
    }

    /// Only grant writes against a snapshot accepted by the host. Reading a
    /// background preview, a cancelled view or an overview grants nothing.
    pub fn published(&self, snapshot: &RepoSnapshot) {
        if let Some(connection) = self.get(&snapshot.repo_path) {
            *connection.operation.lock().unwrap() =
                snapshot.operations.first().map(|op| op.id.clone());
        }
    }

    /// Capture at the input event, before a background worker can queue
    /// behind a refresh or outlive a disconnect and reconnect.
    pub fn pin(&self, snapshot: &RepoSnapshot) -> Result<Self> {
        let connection = self.connection(Path::new(&snapshot.repo_path))?;
        let expected = connection.expected()?;
        if snapshot
            .operations
            .first()
            .is_none_or(|op| op.id != expected)
        {
            return Err(BackendError::StalePreview);
        }
        Ok(Self {
            frozen: Some((connection, expected)),
            connections: self.connections.clone(),
        })
    }

    fn expected(&self, active: &Arc<Connection>) -> Result<String> {
        let op = active.expected()?;
        if let Some((original, expected)) = &self.frozen {
            if !Arc::ptr_eq(original, active) || expected != &op {
                return Err(BackendError::StalePreview);
            }
        }
        Ok(op)
    }

    fn connection(&self, key: &Path) -> Result<Arc<Connection>> {
        key.to_str()
            .and_then(|k| self.get(k))
            .ok_or_else(|| failed("Remote repository is closed."))
    }
}
