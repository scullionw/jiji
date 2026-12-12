//! Detecting the forge repository behind a git remote.
//!
//! Pure URL parsing: the host hands in the remote list (the snapshot carries
//! it), and detection picks the preferred GitHub remote the same way jj's
//! default `trunk()` ranks remotes — origin first, then upstream, then the
//! rest by name.

use serde::{Deserialize, Serialize};

use crate::error::ForgeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForgeProvider {
    GitHub,
}

/// The forge-side identity of a repository, derived from one git remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeRepo {
    pub provider: ForgeProvider,
    /// Name of the git remote this was derived from (e.g. "origin").
    pub remote: String,
    /// Forge host (e.g. "github.com", or a GitHub Enterprise host).
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl ForgeRepo {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub(crate) fn same_project(&self, other: &Self) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
    }

    /// A watch may keep its GitHub client while the Git remote changes.
    pub(crate) fn check_remote(&self, snap: &jiji_core::RepoSnapshot) -> Result<(), ForgeError> {
        let remote = configured(snap, &self.remote)?;
        if !parse_github_url(&self.remote, &remote.url).is_some_and(|r| self.same_project(&r)) {
            return Err(ForgeError::Plan(format!(
                "Remote {} no longer points to {}/{}. Check the remote before continuing.",
                self.remote,
                self.host,
                self.slug()
            )));
        }
        Ok(())
    }

    /// REST API root for this repo's host.
    pub fn api_root(&self) -> String {
        if self.host == "github.com" {
            "https://api.github.com/".to_owned()
        } else {
            // GitHub Enterprise Server convention. GHE cloud (ghe.com data
            // residency) uses api.<subdomain>.ghe.com instead — revisit if a
            // user actually runs one.
            format!("https://{}/api/v3/", self.host)
        }
    }

    /// GraphQL endpoint for this repo's host.
    pub fn graphql_url(&self) -> String {
        if self.host == "github.com" {
            "https://api.github.com/graphql".to_owned()
        } else {
            format!("https://{}/api/graphql", self.host)
        }
    }
}

/// Parse a GitHub remote URL into a repo identity.
///
/// Supports HTTPS (`https://github.com/owner/repo.git`),
/// SCP-style SSH (`git@github.com:owner/repo.git`),
/// `ssh://git@github.com[:port]/owner/repo.git`,
/// and GitHub Enterprise subdomains (`company.github.com`).
pub fn parse_github_url(remote_name: &str, url: &str) -> Option<ForgeRepo> {
    let (host, path) = split_host_and_path(url)?;
    let host = if host.eq_ignore_ascii_case("ssh.github.com")
        && (url.starts_with("ssh://") || url.starts_with("git@"))
    {
        "github.com".into()
    } else {
        host.to_ascii_lowercase()
    };
    if !is_github_host(&host) {
        return None;
    }
    let (owner, name) = path.strip_suffix('/').unwrap_or(path).split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    for part in [owner, name] {
        if matches!(part, "" | "." | "..")
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return None;
        }
    }
    Some(ForgeRepo {
        provider: ForgeProvider::GitHub,
        remote: remote_name.to_owned(),
        host,
        owner: owner.into(),
        name: name.into(),
    })
}

fn configured<'a>(
    snapshot: &'a jiji_core::RepoSnapshot,
    name: &str,
) -> Result<&'a jiji_core::snapshot::GitRemote, ForgeError> {
    snapshot
        .git_remotes
        .iter()
        .find(|r| r.name == name)
        .ok_or_else(|| ForgeError::Plan(format!("No Git remote named {name}")))
}

/// A preview may name only one destination. Allow different transports
/// to the same GitHub repository, never another project or a mirror.
pub(crate) fn check_push(snapshot: &jiji_core::RepoSnapshot, name: &str) -> Result<(), ForgeError> {
    let remote = configured(snapshot, name)?;
    let repo = parse_github_url(name, &remote.url);
    let matches = match (&repo, remote.push_url.as_deref()) {
        (Some(repo), Some(push)) => {
            parse_github_url(name, push).is_some_and(|target| repo.same_project(&target))
        }
        // Plain Git Ship still requires exactly one destination. A malformed
        // GitHub remote cannot silently become a plain Git target.
        (None, Some(push)) => {
            push == remote.url
                && !split_host_and_path(push)
                    .is_some_and(|(h, _)| is_github_host(&h.to_ascii_lowercase()))
        }
        (_, None) => false,
    };
    if !matches {
        return Err(ForgeError::Plan(format!(
            "Check the push URL for {name}. This plan needs one push destination matching the fetched repository."
        )));
    }
    Ok(())
}

/// Pick the GitHub repo Jiji should talk to from a repo's git remotes,
/// ranked like jj ranks remotes for `trunk()`: origin, then upstream, then
/// the rest in name order. Non-GitHub remotes are skipped.
pub fn detect_github_repo<'a>(
    remotes: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<ForgeRepo> {
    let mut candidates: Vec<ForgeRepo> = remotes
        .into_iter()
        .filter_map(|(name, url)| parse_github_url(name, url))
        .collect();
    candidates.sort_by(|a, b| {
        (remote_rank(&a.remote), a.remote.as_str()).cmp(&(remote_rank(&b.remote), b.remote.as_str()))
    });
    candidates.into_iter().next()
}

/// The host has no GitHub remote to act on. A helper so every caller words
/// the refusal identically.
pub fn no_github_remote() -> ForgeError {
    ForgeError::NotFound(
        "this repository has no GitHub remote; add one with `jj git remote add`".to_owned(),
    )
}

fn remote_rank(name: &str) -> usize {
    match name {
        "origin" => 0,
        "upstream" => 1,
        _ => 2,
    }
}

fn is_github_host(host: &str) -> bool {
    host == "github.com"
        || (host.ends_with(".github.com")
            && host.split('.').all(|s| {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
}

fn split_host_and_path(url: &str) -> Option<(&str, &str)> {
    // SCP-style SSH: git@host:path
    if let Some(rest) = url.strip_prefix("git@") {
        return rest.split_once(':');
    }
    // ssh://git@host[:port]/path
    if let Some(rest) = url.strip_prefix("ssh://git@") {
        let (host, path) = rest.split_once('/')?;
        return Some((strip_ssh_port(host), path));
    }
    for prefix in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return rest.split_once('/');
        }
    }
    None
}

fn strip_ssh_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(url: &str) -> Option<ForgeRepo> {
        parse_github_url("origin", url)
    }

    #[test]
    fn a_publish_destination_must_match_the_preview() {
        use jiji_core::snapshot::GitRemote;
        let mut snap = crate::test_support::snapshot(vec![], vec![]);
        assert!(check_push(&snap, "missing").is_err());
        snap.git_remotes = vec![GitRemote::new("origin", "git@github.com:me/r")];
        for (url, ok) in [
            (Some("https://github.com/me/r.git"), true),
            (Some("git@github.com:me/r/extra"), false),
            (Some("https://github.com/Me/R.git"), true),
            (Some("https://github.com/team/r"), false),
            (None, false),
        ] {
            snap.git_remotes[0].push_url = url.map(String::from);
            assert_eq!(check_push(&snap, "origin").is_ok(), ok, "{url:?}");
        }
        snap.git_remotes[0] = GitRemote::new("origin", "git@github.com:ME/r");
        repo("https://github.com/me/R")
            .unwrap()
            .check_remote(&snap)
            .unwrap();
        snap.git_remotes[0] = GitRemote::new("origin", "git@github.com:me/r/extra");
        assert!(check_push(&snap, "origin").is_err());
    }

    #[test]
    fn parses_https_urls() {
        let r = repo("https://github.com/scullionw/jiji.git").unwrap();
        assert_eq!(r.host, "github.com");
        assert_eq!(r.owner, "scullionw");
        assert_eq!(r.name, "jiji");
        // No .git suffix.
        assert_eq!(repo("https://github.com/o/r").unwrap().name, "r");
        for path in [
            "o/r/tree/main",
            "o/.",
            "../r",
            "o/..",
            "o/r?x=1",
            "o/r#x",
            "o/r%2fx",
        ] {
            assert!(
                repo(&format!("https://github.com/{path}")).is_none(),
                "{path}"
            );
        }
        assert!(repo("https://me@company.github.com/o/r").is_none());
    }

    #[test]
    fn parses_ssh_urls() {
        assert_eq!(repo("git@github.com:o/r.git").unwrap().owner, "o");
        assert_eq!(
            repo("ssh://git@ssh.github.com:443/o/r").unwrap().host,
            "github.com"
        );
        assert_eq!(repo("ssh://git@github.com/o/r.git").unwrap().name, "r");
        let with_port = repo("ssh://git@github.com:22/o/r.git").unwrap();
        assert_eq!(with_port.host, "github.com");
        assert_eq!(with_port.owner, "o");
    }

    #[test]
    fn parses_enterprise_subdomains() {
        let r = repo("https://company.github.com/team/tool.git").unwrap();
        assert_eq!(r.host, "company.github.com");
        assert_eq!(r.api_root(), "https://company.github.com/api/v3/");
        assert_eq!(r.graphql_url(), "https://company.github.com/api/graphql");
    }

    #[test]
    fn github_com_api_endpoints() {
        let r = repo("https://github.com/o/r.git").unwrap();
        assert_eq!(r.api_root(), "https://api.github.com/");
        assert_eq!(r.graphql_url(), "https://api.github.com/graphql");
    }

    #[test]
    fn rejects_non_github_hosts_and_junk() {
        assert!(repo("https://gitlab.com/o/r.git").is_none());
        assert!(repo("git@gitlab.com:o/r.git").is_none());
        assert!(repo("https://notgithub.com/o/r.git").is_none());
        assert!(repo("").is_none());
        assert!(repo("https://github.com/only-owner").is_none());
        assert!(repo("https://github.com//r.git").is_none());
    }

    #[test]
    fn detection_prefers_origin_then_upstream_then_name_order() {
        let remotes = [
            ("zeta", "https://github.com/zeta/r.git"),
            ("upstream", "https://github.com/up/r.git"),
            ("origin", "https://github.com/or/r.git"),
        ];
        let picked = detect_github_repo(remotes.iter().map(|(n, u)| (*n, *u))).unwrap();
        assert_eq!(picked.remote, "origin");

        let remotes = [
            ("zeta", "https://github.com/zeta/r.git"),
            ("alpha", "https://github.com/alpha/r.git"),
        ];
        let picked = detect_github_repo(remotes.iter().map(|(n, u)| (*n, *u))).unwrap();
        assert_eq!(picked.remote, "alpha");
    }

    #[test]
    fn detection_skips_non_github_remotes() {
        let remotes = [
            ("origin", "https://gitlab.com/o/r.git"),
            ("mirror", "https://github.com/o/r.git"),
        ];
        let picked = detect_github_repo(remotes.iter().map(|(n, u)| (*n, *u))).unwrap();
        assert_eq!(picked.remote, "mirror");

        assert!(detect_github_repo([("origin", "https://example.com/o/r.git")]).is_none());
        assert!(detect_github_repo([]).is_none());
    }
}
