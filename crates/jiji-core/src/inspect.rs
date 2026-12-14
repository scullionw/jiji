//! File inspection pins immutable versions, even when a change is rewritten.
use serde::{Deserialize, Serialize};

use crate::snapshot::FileStatus;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileKey {
    pub commit_id: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Revision {
    pub key: FileKey,
    pub change_id: String,
    pub title: String,
    pub author: String,
    pub timestamp: String,
    pub status: FileStatus,
    pub from_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub revisions: Vec<Revision>,
    pub truncated: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub key: FileKey,
    pub bytes: Vec<u8>,
    pub executable: bool,
    pub absent: bool,
    pub conflict: bool,
    pub editable: bool,
}

impl Version {
    pub fn text(&self) -> Option<&str> {
        if self.absent || self.bytes.contains(&0) {
            return None;
        }
        std::str::from_utf8(&self.bytes).ok()
    }
}

/// Turn a graph node or pinned version into an explicit jj ID expression.
/// Plain user-entered revisions go through normal symbol resolution.
pub fn id_revset(id: &str) -> String {
    if id.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("commit_id({id:?})")
    } else {
        format!("change_id({id:?})")
    }
}

pub use crate::jj::compare_files;
