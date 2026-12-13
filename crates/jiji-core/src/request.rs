//! Review checkout is addressed to a configured remote. A pasted link only
//! identifies the project and request number. Never fetch a URL from it.
use crate::{snapshot::GitRemote, BackendError};
use serde::Serialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Project {
    pub host: String,
    pub path: String,
    pub port: Option<u16>,
}

impl Project {
    /// Parse an effective HTTP(S), SSH, Git or scp-like Git URL. Do not keep
    /// the username, password, query or fragment.
    pub fn parse(remote: &str) -> Option<Self> {
        if !remote.contains("://") {
            let (host, path) = remote.split_once(':')?;
            if host.contains(['/', '\\']) || path.starts_with(':') || host.len() <= 1 {
                return None;
            }
            return Self::parse(&format!("ssh://{host}/{}", path.trim_start_matches('/')));
        }
        let url = url::Url::parse(remote).ok()?;
        if !matches!(url.scheme(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let path = url.path().trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        if path.is_empty()
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || path.contains(['%', '\\'])
        {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let path = if host == "origin.cursor.com" {
            path.strip_prefix("git/").unwrap_or(path)
        } else {
            path
        };
        Some(Self {
            host,
            path: path.to_string(),
            port: matches!(url.scheme(), "http" | "https")
                .then(|| url.port())
                .flatten(),
        })
    }

    pub fn address(&self) -> String {
        let port = self.port.map(|p| format!(":{p}")).unwrap_or_default();
        format!("{}{port}/{}", self.host, self.path)
    }

    fn matches(&self, other: &Self) -> bool {
        self.host == other.host
            && self.port == other.port
            && (self.path == other.path
                || (self.host == "github.com" && self.path.eq_ignore_ascii_case(&other.path)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Kind {
    Pull,
    Merge,
}

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub remote: String,
    pub project: Option<Project>,
    pub number: u64,
    pub kind: Kind,
    pub reference: String,
    pub head: String,
    pub suggested_name: String,
    pub destination: PathBuf,
    /// Other workspaces on this exact commit. Opening one is always an
    /// explicit choice, since they can have local edits.
    pub existing: Vec<PathBuf>,
    #[serde(skip)]
    pub(crate) origin: String,
    #[serde(skip)]
    pub(crate) repository: PathBuf,
}

#[derive(Debug)]
pub(crate) struct Request {
    pub kind: Kind,
    pub number: u64,
    project: Option<Project>,
}

fn invalid() -> BackendError {
    BackendError::MutationFailed(
        "Enter a pull request or merge request URL, #123 for a PR or !123 for an MR.".into(),
    )
}

impl Request {
    pub(crate) fn new(value: &str) -> Result<Self, BackendError> {
        let value = value.trim();
        let link;
        let (kind, number, project) =
            if value.starts_with("https://") || value.starts_with("http://") {
                let mut url = url::Url::parse(value).map_err(|_| invalid())?;
                if !url.username().is_empty() || url.password().is_some() || value.contains('\\') {
                    return Err(invalid());
                }
                link = url.path().trim_end_matches('/').to_owned();
                let (kind, project, number) = [
                    ("/-/merge_requests/", Kind::Merge),
                    ("/pull/", Kind::Pull),
                    ("/pulls/", Kind::Pull),
                ]
                .into_iter()
                .find_map(|(delimiter, kind)| {
                    link.rsplit_once(delimiter)
                        .map(|(project, number)| (kind, project, number))
                })
                .ok_or_else(invalid)?;
                if project.trim_matches('/').split('/').count() < 2 {
                    return Err(invalid());
                }
                let project = if url.host_str() == Some("cursor.com") && kind == Kind::Pull {
                    url.set_host(Some("origin.cursor.com"))
                        .map_err(|_| invalid())?;
                    project.strip_prefix("/codebase/").ok_or_else(invalid)?
                } else {
                    project
                };
                url.set_path(project);
                let project = Project::parse(url.as_str()).ok_or_else(invalid)?;
                (
                    kind,
                    number.split('/').next().unwrap_or_default(),
                    Some(project),
                )
            } else if let Some(n) = value
                .strip_prefix('!')
                .or_else(|| value.strip_prefix("mr:"))
            {
                (Kind::Merge, n, None)
            } else {
                (
                    Kind::Pull,
                    value
                        .strip_prefix('#')
                        .or_else(|| value.strip_prefix("pr:"))
                        .unwrap_or(value),
                    None,
                )
            };
        if !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let number = number
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        Ok(Self {
            number,
            kind,
            project,
        })
    }

    pub(crate) fn remote<'a>(
        &self,
        remotes: &'a [GitRemote],
        selected: Option<&str>,
    ) -> Result<&'a GitRemote, BackendError> {
        let choices: Vec<_> = remotes
            .iter()
            .filter(|r| {
                selected.is_none_or(|name| name == r.name)
                    && self.project.as_ref().is_none_or(|project| {
                        Project::parse(&r.url).is_some_and(|candidate| project.matches(&candidate))
                    })
            })
            .collect();
        match choices.as_slice() {
            [] => Err(BackendError::MutationFailed(
                "No configured remote matches this project. Check the repository and remote name."
                    .into(),
            )),
            [only] => Ok(only),
            others => others
                .iter()
                .copied()
                .find(|r| r.name == "origin")
                .ok_or_else(|| {
                    BackendError::MutationFailed("Select which Git remote to use.".into())
                }),
        }
    }

    pub(crate) fn reference(&self) -> String {
        let space = match self.kind {
            Kind::Pull => "pull",
            Kind::Merge => "merge-requests",
        };
        format!("refs/{space}/{}/head", self.number)
    }

    pub(crate) fn name(&self) -> String {
        let prefix = match self.kind {
            Kind::Pull => "pr",
            Kind::Merge => "mr",
        };
        format!("{prefix}-{}", self.number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_web_links_bind_to_origin_git_only() {
        let req = Request::new("https://cursor.com/codebase/team/demo/pull/8").unwrap();
        let remotes = [remote(
            "origin",
            "https://origin.cursor.com/git/team/demo.git",
        )];
        assert!(req.remote(&remotes, None).is_ok());
        assert_eq!(req.reference(), "refs/pull/8/head");
        assert!(
            Request::new("https://cursor.com/codebase/other/demo/pull/8")
                .unwrap()
                .remote(&remotes, None)
                .is_err()
        );
    }

    fn remote(name: &str, url: &str) -> GitRemote {
        GitRemote {
            name: name.into(),
            url: url.into(),
            push_url: None,
        }
    }
    #[test]
    fn only_address_the_configured_project_including_nested_groups() {
        let choices = [
            remote("origin", "git@gitlab.com:team/sub/metro.git"),
            remote("fork", "git@gitlab.com:other/sub/metro.git"),
        ];
        let mr = Request::new("https://gitlab.com/team/sub/metro/-/merge_requests/123/diffs?x=y")
            .unwrap();
        assert_eq!(mr.reference(), "refs/merge-requests/123/head");
        assert_eq!(mr.remote(&choices, None).unwrap().name, "origin");
        assert!(mr.remote(&choices, Some("fork")).is_err());
        let pr = Request::new("https://github.com/Owner/Metro/pull/7/files#xyz").unwrap();
        assert_eq!(pr.reference(), "refs/pull/7/head");
        assert!(pr.remote(&choices, None).is_err());
        assert!(pr
            .remote(
                &[remote("origin", "ssh://git@github.com/owner/metro.git")],
                None
            )
            .is_ok());
        assert!(pr
            .remote(
                &[remote(
                    "origin",
                    "https://github.com.example/owner/metro.git"
                )],
                None
            )
            .is_err());
        assert_eq!(Request::new("!19").unwrap().name(), "mr-19");
        assert_eq!(
            Request::new("https://codeberg.org/org/metro/pulls/19")
                .unwrap()
                .name(),
            "pr-19"
        );
        for bad in [
            "0",
            "https://example.com/x/pull/1",
            "3:refs/heads/other",
            "mr:-3",
            "https://secret@github.com/a/b/pull/11",
        ] {
            assert!(Request::new(bad).is_err());
        }
    }
}
