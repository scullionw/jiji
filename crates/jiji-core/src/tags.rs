//! Local tags and the remote state recorded by the last fetch or push.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub operation_id: String,
    pub tags: Vec<Tag>,
    pub destinations: Vec<Destination>,
}

/// Compare the actual push address again at confirmation time. Git
/// configuration can change without a new jj operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    pub name: String,
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub name: String,
    pub local: Vec<String>,
    pub conflicted: bool,
    pub remotes: Vec<Remote>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub name: String,
    pub tracked: bool,
    pub targets: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Create {
        revision: String,
    },
    Move {
        revision: String,
    },
    DeleteLocal,
    /// Only create missing tags. Never replace a published tag.
    Publish(Destination),
    /// Delete the matching tag on every tracked remote, then locally.
    DeletePublished(Vec<Destination>),
}

impl Index {
    pub fn tracked(&self, tag: &Tag) -> Result<Vec<Destination>, String> {
        let mut destinations = Vec::new();
        for remote in tag.remotes.iter().filter(|r| r.tracked) {
            if tag.conflicted || tag.local.len() != 1 || remote.targets != tag.local {
                return Err(format!(
                    "Check the target of {} on {} before deleting it.",
                    tag.name, remote.name
                ));
            }
            let dest = self
                .destinations
                .iter()
                .find(|d| d.name == remote.name)
                .ok_or_else(|| format!("Check the push address of {}.", remote.name))?;
            destinations.push(dest.clone());
        }
        if destinations.is_empty() {
            return Err("No tracked remote holds this tag.".into());
        }
        Ok(destinations)
    }
}
