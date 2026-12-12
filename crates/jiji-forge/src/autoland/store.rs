//! One job per workspace and head bookmark. Serialize only the read/modify/
//! replace step so separate repositories can watch concurrently.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::AutoLandState;
use crate::ForgeError;

fn lock_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Repository-wide writer shared by CLI and Desktop, including sibling
/// workspaces. The OS releases the lock when its last handle closes.
#[derive(Debug)]
pub struct MutationLock {
    dir: PathBuf,
    _file: File,
}

impl MutationLock {
    pub fn acquire(workspace: &Path) -> Result<Self, ForgeError> {
        let repo = jiji_core::settings::repository_path(workspace)
            .map_err(|e| ForgeError::WorkflowLock(e.to_string()))?;
        Self::in_dir(&repo.join("jiji"))
    }

    pub fn in_dir(dir: &Path) -> Result<Self, ForgeError> {
        Self::try_writer(dir)?.ok_or_else(|| {
            ForgeError::WorkflowLock(format!(
                "Another Jiji workflow owns {}.",
                dir.join("cli.lock").display()
            ))
        })
    }

    pub(super) fn try_writer(dir: &Path) -> Result<Option<Self>, ForgeError> {
        let path = dir.join("cli.lock");
        let file = fs::create_dir_all(dir)
            .and_then(|()| lock_file(&path))
            .map_err(|e| {
                ForgeError::WorkflowLock(format!("Cannot open {}. {e}", path.display()))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                dir: dir.to_owned(),
                _file: file,
            })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(err) => Err(ForgeError::WorkflowLock(format!(
                "Cannot lock {}. {err}",
                path.display()
            ))),
        }
    }

    // Claim a head before releasing the startup writer. Two watches must
    // never drive the same branch, even from different workspaces.
    pub(super) fn claim(&self, head: &str) -> Result<WatchLock, ForgeError> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut key = DefaultHasher::new();
        head.hash(&mut key);
        let path = self.dir.join(format!("watch-{:016x}.lock", key.finish()));
        let file = lock_file(&path).map_err(|e| ForgeError::WorkflowLock(e.to_string()))?;
        file.try_lock().map_err(|err| {
            ForgeError::WorkflowLock(format!("Cannot start another watch for {head}. {err}"))
        })?;
        Ok(WatchLock {
            dir: self.dir.clone(),
            _file: file,
        })
    }
}

#[derive(Debug)]
pub(super) struct WatchLock {
    pub dir: PathBuf,
    _file: File,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLandRecord {
    /// The repo the job was queued in (`RepoSnapshot::repo_path`).
    pub repo_path: String,
    pub state: AutoLandState,
    pub saved_at_ms: u64,
}

/// A live job can be stopped by this host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLandStatus {
    pub record: AutoLandRecord,
    pub live: bool,
}

#[derive(Serialize)]
struct Records<'a> {
    version: u32,
    records: &'a [AutoLandRecord],
}

/// Reads never rewrite the store. One broken job should not hide its peers.
pub fn read_autoland_records(path: &Path) -> io::Result<Vec<AutoLandRecord>> {
    load(path, false)
}

fn load(path: &Path, updating: bool) -> io::Result<Vec<AutoLandRecord>> {
    let managed = path == crate::prefs::data_dir().join(crate::prefs::AUTOLAND);
    read_store(path, updating, managed)
}

fn read_store(path: &Path, updating: bool, managed: bool) -> io::Result<Vec<AutoLandRecord>> {
    let bytes = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut damaged = false;
    let mut records = Vec::new();
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(mut value) => {
            let rows = match value["version"].as_u64() {
                Some(1) => vec![value],
                Some(2) if managed && !value["records"].is_array() => {
                    damaged = true;
                    vec![]
                }
                Some(2) => serde_json::from_value(value["records"].take())?,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Unsupported auto-land record format",
                    ))
                }
            };
            for row in rows {
                match serde_json::from_value(row) {
                    Ok(job) => records.push(job),
                    Err(_) if managed => damaged = true,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Err(_) if managed => damaged = true,
        Err(err) => return Err(err.into()),
    }
    if damaged {
        if updating {
            // Keep the exact original before the first replacement. Never
            // repair on a read, on an unknown version, or over a custom file.
            let dir = path.parent().unwrap_or(Path::new("."));
            let mut copy = tempfile::Builder::new()
                .prefix("autoland-damaged-")
                .suffix(".json")
                .tempfile_in(dir)?;
            io::Write::write_all(&mut copy, &bytes)?;
            copy.as_file().sync_all()?;
            let (_, backup) = copy.keep()?;
            #[cfg(unix)]
            File::open(dir)?.sync_all()?;
            log::warn!("Saved the damaged auto-land file at {}", backup.display());
        } else if records.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                "The auto-land file is damaged. Queue a new watch to keep a backup and start fresh."));
        }
    }
    Ok(records)
}

impl AutoLandRecord {
    pub fn is_for(&self, repo_path: &str, head_bookmark: &str) -> bool {
        self.repo_path == repo_path && self.state.head_bookmark == head_bookmark
    }

    pub fn publish(path: &Path, repo: &str, state: &AutoLandState) -> io::Result<Vec<Self>> {
        update(path, |records| {
            let record = Self {
                repo_path: repo.into(),
                state: state.clone(),
                saved_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            };
            match records
                .iter_mut()
                .find(|r| r.is_for(repo, &state.head_bookmark))
            {
                Some(slot) => *slot = record,
                None => records.push(record),
            }
            Ok(())
        })
    }

    /// Dismiss only the exact record the user saw.
    pub fn dismiss(&self, path: &Path) -> io::Result<Vec<Self>> {
        update(path, |records| {
            if let Some(index) = records
                .iter()
                .position(|r| r.is_for(&self.repo_path, &self.state.head_bookmark))
            {
                if records[index] != *self {
                    return Err(io::Error::other(
                        "The saved job changed. Check its progress before dismissing it.",
                    ));
                }
                records.remove(index);
            }
            Ok(())
        })
    }
}

fn update(
    path: &Path,
    edit: impl FnOnce(&mut Vec<AutoLandRecord>) -> io::Result<()>,
) -> io::Result<Vec<AutoLandRecord>> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // The data file is replaced on every update. Lock a stable sibling.
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let lock = lock_file(Path::new(&name))?;
    lock.lock()?;
    let mut records = load(path, true)?;
    edit(&mut records)?;
    if records.is_empty() {
        match fs::remove_file(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    } else {
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(
            tmp.as_file(),
            &Records {
                version: 2,
                records: &records,
            },
        )?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
    }
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_watches_preserve_each_other_and_dismiss_only_seen_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/autoland.json");
        std::thread::scope(|scope| {
            for repo in ["/a", "/b"] {
                for head in ["topic", "other"] {
                    let path = &path;
                    scope.spawn(move || {
                        AutoLandRecord::publish(
                            path,
                            repo,
                            &AutoLandState::queued(head, crate::test_support::forge_repo()),
                        )
                        .unwrap()
                    });
                }
            }
        });
        let mut jobs = read_autoland_records(&path).unwrap();
        assert_eq!(jobs.len(), 4);
        let old = &jobs[0];
        let mut next = old.state.clone();
        next.rounds = 3;
        let updated = AutoLandRecord::publish(&path, &old.repo_path, &next).unwrap();
        assert_eq!(updated[0].state, next);
        assert_eq!(updated[1..], jobs[1..]);
        assert!(old.dismiss(&path).is_err());
        jobs = read_autoland_records(&path).unwrap();
        assert_eq!(jobs, updated);
        for job in jobs {
            job.dismiss(&path).unwrap();
        }
        assert!(!path.exists());
    }

    #[test]
    fn a_damaged_job_keeps_its_peers_and_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::prefs::AUTOLAND);
        let state = AutoLandState::queued("topic", crate::test_support::forge_repo());
        let jobs = AutoLandRecord::publish(&path, "/a", &state).unwrap();
        let data = serde_json::json!({"version":2,"records":[jobs[0], {}]}).to_string();
        fs::write(&path, &data).unwrap();
        let read = |updating| read_store(&path, updating, true);
        assert_eq!(read(false).unwrap(), jobs);
        assert_eq!(fs::read_to_string(&path).unwrap(), data);
        assert_eq!(read(true).unwrap(), jobs);
        fs::write(&path, "truncated").unwrap();
        assert!(read(false).is_err());
        assert!(read(true).unwrap().is_empty());
        assert!(AutoLandRecord::publish(&path, "/a", &state).is_err()); // custom path
        let originals: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("autoland-damaged-")
            })
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(originals.contains(&data) && originals.contains(&"truncated".into()));
        fs::write(&path, r#"{"version":99,"records":[]}"#).unwrap();
        assert!(read(true).is_err());
    }

    #[test]
    fn legacy_record_is_kept_and_invalid_stores_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs");
        let state = AutoLandState::queued("topic", crate::test_support::forge_repo());
        let v1 = serde_json::json!({"version":1,"repoPath":"/a","state":state,"savedAtMs":10});
        fs::write(&path, v1.to_string()).unwrap();
        let jobs = AutoLandRecord::publish(&path, "/b", &state).unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(jobs[0].is_for("/a", "topic"));
        assert_eq!(jobs[0].saved_at_ms, 10);
        for text in [
            "broken",
            r#"{"version":99,"records":[]}"#,
            r#"{"version":2,"records":[{}]}"#,
        ] {
            fs::write(&path, text).unwrap();
            assert!(AutoLandRecord::publish(&path, "/a", &state).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}
