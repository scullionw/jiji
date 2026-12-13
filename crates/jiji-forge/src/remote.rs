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
    GitLab,
    Codeberg,
    CursorOrigin,
}

impl ForgeProvider {
    pub fn name(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::GitLab => "GitLab",
            Self::Codeberg => "Codeberg",
            Self::CursorOrigin => "Cursor Origin",
        }
    }

    pub fn login_help(self) -> &'static str {
        match self {
            Self::GitHub => "Connect here, set GITHUB_TOKEN or run gh auth login.",
            Self::GitLab => "Connect here, set GITLAB_TOKEN or run glab auth login.",
            Self::Codeberg => {
                "Connect here, set CODEBERG_TOKEN or run tea login add for codeberg.org."
            }
            Self::CursorOrigin => "Run origin auth login or set CURSOR_ORIGIN_TOKEN.",
        }
    }

    pub fn for_host(host: &str) -> Option<Self> {
        match host {
            "gitlab.com" => Some(Self::GitLab),
            "codeberg.org" => Some(Self::Codeberg),
            "origin.cursor.com" => Some(Self::CursorOrigin),
            _ if is_github_host(host) => Some(Self::GitHub),
            _ => None,
        }
    }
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
        if self.provider != other.provider || !self.host.eq_ignore_ascii_case(&other.host) {
            return false;
        }
        if self.provider == ForgeProvider::GitHub {
            self.owner.eq_ignore_ascii_case(&other.owner)
                && self.name.eq_ignore_ascii_case(&other.name)
        } else {
            self.owner == other.owner && self.name == other.name
        }
    }

    pub fn project_url(&self) -> String {
        match self.provider {
            ForgeProvider::CursorOrigin => format!("https://cursor.com/codebase/{}", self.slug()),
            _ => format!("https://{}/{}", self.host, self.slug()),
        }
    }

    pub fn request_url(&self, number: u64) -> String {
        let path = match self.provider {
            ForgeProvider::GitHub | ForgeProvider::CursorOrigin => "pull",
            ForgeProvider::GitLab => "-/merge_requests",
            ForgeProvider::Codeberg => "pulls",
        };
        format!("{}/{path}/{number}", self.project_url())
    }

    pub fn compose_url(&self, base: &str, head: &str) -> Option<String> {
        let project = self.project_url();
        let encoded = |branch: &str| {
            url::form_urlencoded::byte_serialize(branch.as_bytes()).collect::<String>()
        };
        match self.provider {
            ForgeProvider::GitHub => Some(format!(
                "{project}/compare/{}...{}?expand=1",
                encoded(base),
                encoded(head)
            )),
            ForgeProvider::GitLab => {
                let mut url = url::Url::parse(&format!("{project}/-/merge_requests/new")).ok()?;
                url.query_pairs_mut()
                    .append_pair("merge_request[source_branch]", head)
                    .append_pair("merge_request[target_branch]", base);
                Some(url.into())
            }
            ForgeProvider::Codeberg => Some(format!(
                "{project}/compare/{}...{}",
                encoded(base),
                encoded(head)
            )),
            ForgeProvider::CursorOrigin => None,
        }
    }

    pub fn no_token(&self) -> ForgeError {
        if self.provider == ForgeProvider::GitHub {
            ForgeError::NoToken
        } else {
            ForgeError::MissingToken(format!(
                "No {} token. {}",
                self.provider.name(),
                self.provider.login_help()
            ))
        }
    }

    /// A watch may keep its authenticated client while the Git remote changes.
    pub(crate) fn check_remote(&self, snap: &jiji_core::RepoSnapshot) -> Result<(), ForgeError> {
        let remote = configured(snap, &self.remote)?;
        if !parse_forge_url(&self.remote, &remote.url).is_some_and(|r| self.same_project(&r)) {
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
        match self.provider {
            ForgeProvider::GitLab => return "https://gitlab.com/api/v4/".to_owned(),
            ForgeProvider::Codeberg => return "https://codeberg.org/api/v1/".to_owned(),
            ForgeProvider::CursorOrigin => return "https://api.cursor.com/v1/origin/".to_owned(),
            ForgeProvider::GitHub => {}
        }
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

/// Only recognized Git hosts get API credentials. Both origin and push URL
/// have to resolve to the same project before the planner can push.
pub fn parse_forge_url(remote_name: &str, url: &str) -> Option<ForgeRepo> {
    if let Some(github) = parse_github_url(remote_name, url) {
        return Some(github);
    }
    let (host, path) = split_host_and_path(url)?;
    let host = host.to_ascii_lowercase();
    let provider = ForgeProvider::for_host(&host)?;
    if provider == ForgeProvider::GitHub || url.starts_with("http://") {
        return None;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = if provider == ForgeProvider::CursorOrigin {
        path.strip_prefix("git/").unwrap_or(path)
    } else {
        path
    };
    let (owner, name) = path.rsplit_once('/')?;
    if (provider != ForgeProvider::GitLab && owner.contains('/'))
        || !path.split('/').all(|s| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return None;
    }
    Some(ForgeRepo {
        provider,
        host,
        owner: owner.to_owned(),
        name: name.to_owned(),
        remote: remote_name.to_owned(),
    })
}

pub fn detect_forge_repo<'a>(
    remotes: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<ForgeRepo> {
    remotes
        .into_iter()
        .filter_map(|(name, url)| parse_forge_url(name, url))
        .min_by(|a, b| {
            (remote_rank(&a.remote), &a.remote).cmp(&(remote_rank(&b.remote), &b.remote))
        })
}

pub fn no_forge_remote() -> ForgeError {
    ForgeError::Service("No GitHub, GitLab, Codeberg or Cursor Origin remote was found.".into())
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
    let repo = parse_forge_url(name, &remote.url);
    let matches = match (&repo, remote.push_url.as_deref()) {
        (Some(repo), Some(push)) => {
            parse_forge_url(name, push).is_some_and(|target| repo.same_project(&target))
        }
        // Plain Git Ship still requires exactly one destination. A malformed
        // GitHub remote cannot silently become a plain Git target.
        (None, Some(push)) => {
            push == remote.url
                && !split_host_and_path(push).is_some_and(|(h, _)| {
                    ForgeProvider::for_host(&h.to_ascii_lowercase()).is_some()
                })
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

    #[test]
    fn every_forge_is_addressed_by_exact_host_and_project() {
        let gl = detect_forge_repo([
            ("upstream", "git@github.com:me/proj.git"),
            ("origin", "ssh://git@gitlab.com:22/team/sub/proj.git"),
        ])
        .unwrap();
        assert_eq!(gl.owner, "team/sub");
        assert_eq!(
            gl.request_url(3),
            "https://gitlab.com/team/sub/proj/-/merge_requests/3"
        );
        let url = url::Url::parse(&gl.compose_url("main", "a/b&c").unwrap()).unwrap();
        assert_eq!(url.query_pairs().next().unwrap().1, "a/b&c");
        let cb = parse_forge_url("origin", "git@codeberg.org:me/proj.git").unwrap();
        assert_eq!(cb.request_url(9), "https://codeberg.org/me/proj/pulls/9");
        let cursor =
            parse_forge_url("origin", "https://origin.cursor.com/git/me/proj.git").unwrap();
        assert_eq!(
            cursor.request_url(20),
            "https://cursor.com/codebase/me/proj/pull/20"
        );
        assert!(cursor.compose_url("main", "topic").is_none());
        for url in [
            "https://gitlab.com.evil.invalid/team/x",
            "https://codeberg.org/a/b/c",
            "https://u:p@gitlab.com/a/b",
            "https://gitlab.com/a/../b",
            "git@origin.cursor.com:a/b?q",
        ] {
            assert!(parse_forge_url("origin", url).is_none(), "{url}");
        }
        assert!(parse_github_url("origin", "https://gitlab.com/a/b").is_none());
    }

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
