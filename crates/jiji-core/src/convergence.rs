//! Choosing how to reconcile all visible versions of a divergent change.

use serde::{Deserialize, Serialize};

/// A missing choice asks jj to merge this field using the evolution
/// graph. An explicit version is always a full commit id from the plan.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choices {
    pub author: Option<String>,
    pub description: Option<String>,
    pub parents: Option<String>,
    pub contents: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub commit_id: String,
    pub author: String,
    pub description: String,
    pub parents: Vec<String>,
    pub parents_available: bool,
    pub paths: Vec<String>,
    pub more_paths: u32,
}

impl Version {
    pub fn keep(&self) -> Choices {
        Choices {
            author: Some(self.commit_id.clone()),
            description: Some(self.description.clone()),
            parents: Some(self.commit_id.clone()),
            contents: Some(self.commit_id.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub operation_id: String,
    pub change_id: String,
    pub versions: Vec<Version>,
    pub choices: Choices,
    /// Absent attributes require an explicit choice before applying.
    pub author: Option<String>,
    pub description: Option<String>,
    pub parents: Option<Vec<String>>,
    pub conflicts: Vec<String>,
    pub descendants: Vec<String>,
    pub bookmarks: Vec<String>,
    pub workspaces: Vec<String>,
}

impl Preview {
    pub fn ready(&self) -> bool {
        self.author.is_some() && self.description.is_some() && self.parents.is_some()
    }
}
