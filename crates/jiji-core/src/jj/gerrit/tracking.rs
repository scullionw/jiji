//! Share a local receipt between workspaces of this project and branch.
//! Keep exact versions, never credentials, raw command output or file data.
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Record {
    pub patch: Option<Patch>,
    pub link: Option<String>,
    pub local: Option<String>,
    /// Persisted before invoking jj. Interrupted or unverified uploads
    /// cannot silently be retried over a newer Gerrit edit.
    pub uncertain: bool,
}

pub(super) type Receipts = BTreeMap<String, Record>;

pub(super) fn project(workspace: &Workspace, remote: &GitRemote, branch: &str) -> Result<String> {
    let shared = workspace.repo_path().canonicalize().map_err(mutation_err)?;
    let mut hash = Sha256::new();
    hash.update(shared.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(remote.url.as_bytes());
    hash.update([0]);
    hash.update(branch.as_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) struct Storage(PathBuf);

impl Storage {
    pub fn new(data: &Path, project: &str) -> Self {
        Self(data.join("gerrit").join(format!("{project}.json")))
    }

    pub fn lock(&self) -> Result<fs::File> {
        fs::create_dir_all(self.0.parent().unwrap()).map_err(mutation_err)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.0.with_extension("lock"))
            .map_err(mutation_err)?;
        file.try_lock()
            .map_err(|_| mutation_err("A Gerrit operation is already in progress."))?;
        Ok(file)
    }

    pub fn read(&self) -> Result<Receipts> {
        match fs::read(&self.0) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(mutation_err),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Receipts::new()),
            Err(err) => Err(mutation_err(err)),
        }
    }

    pub fn write(&self, receipts: &Receipts) -> Result<()> {
        let mut temp =
            tempfile::NamedTempFile::new_in(self.0.parent().unwrap()).map_err(mutation_err)?;
        serde_json::to_writer(&mut temp, receipts).map_err(mutation_err)?;
        temp.flush().map_err(mutation_err)?;
        temp.as_file().sync_all().map_err(mutation_err)?;
        temp.persist(&self.0).map_err(mutation_err)?;
        Ok(())
    }
}
