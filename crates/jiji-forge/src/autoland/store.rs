//! One job per workspace and head bookmark. Serialize only the read/modify/
//! replace step so separate repositories can watch concurrently.

use std::fs::{self, File};
use std::io;
use std::path::Path;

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

/// The CLI and desktop watch share this guard across sibling workspaces.
/// Keep the original lock name so existing CLI writers still exclude us.
pub struct MutationLock(File);

impl MutationLock {
    pub fn acquire(workspace: &Path) -> Result<Self, ForgeError> {
        let repo = jiji_core::settings::repository_path(workspace)
            .map_err(|e| ForgeError::WorkflowLock(e.to_string()))?;
        Self::in_dir(&repo.join("jiji"))
    }

    pub fn in_dir(dir: &Path) -> Result<Self, ForgeError> {
        let path = dir.join("cli.lock");
        let file = fs::create_dir_all(dir)
            .and_then(|()| lock_file(&path))
            .map_err(|e| {
                ForgeError::WorkflowLock(format!("Cannot open {}. {e}", path.display()))
            })?;
        file.try_lock().map_err(|e| {
            ForgeError::WorkflowLock(format!(
                "Another Jiji workflow owns {}, or the lock is unavailable. {e}",
                path.display()
            ))
        })?;
        Ok(Self(file))
    }
}

impl Drop for MutationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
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

/// Only a missing file is empty. Never overwrite a corrupt or newer store.
pub fn read_autoland_records(path: &Path) -> io::Result<Vec<AutoLandRecord>> {
    let bytes = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
    match value["version"].as_u64() {
        Some(2) => Ok(serde_json::from_value(value["records"].take())?),
        // v1 put the version alongside a single record.
        Some(1) => Ok(vec![serde_json::from_value(value)?]),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported auto-land record format",
        )),
    }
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
    let mut records = read_autoland_records(path)?;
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
