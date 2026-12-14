//! Gerrit publishes a commit and its unpublished ancestors through
//! refs/for. Uploaded Git objects can differ from their local jj versions.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub remote: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "action")]
pub enum Action {
    Upload,
    /// A number can associate a patch set uploaded from another machine.
    Update {
        number: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub struct Request {
    pub revision: String,
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    pub number: u64,
    pub version: u64,
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub change: String,
    pub commit: String,
    pub title: String,
    pub gerrit_id: String,
    pub known: Option<Patch>,
    pub latest: Option<Patch>,
    pub link: Option<String>,
    pub local_edits: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Incoming {
    pub replaces_local: bool,
    pub description: String,
    pub paths: Vec<String>,
    pub more_paths: u32,
    pub conflicts: bool,
    pub descendants: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preview {
    pub operation: String,
    pub target: Target,
    pub action: Action,
    /// Bottom first. Recheck every remembered patch set, even when the
    /// selected tip is being uploaded for the first time.
    pub changes: Vec<Change>,
    pub incoming: Option<Incoming>,
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    pub up_to_date: bool,
    /// No patch number was recorded. Confirm absence on Gerrit before a retry.
    pub unverified_first_upload: bool,
    #[serde(skip)]
    pub(crate) project: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub summary: String,
    pub links: Vec<String>,
    pub warnings: Vec<String>,
    pub operation: Option<String>,
}
