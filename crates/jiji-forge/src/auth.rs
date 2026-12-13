//! Forge authentication by service host.
//!
//! Jiji's own storage is the system keychain (macOS Keychain Services via
//! the `keyring` crate) — the desktop-app equivalent of `gh auth login`.
//! Zero-config setups keep working through the same fallback chain jjpr
//! uses: an explicit environment token, then the `gh` CLI's stored
//! credentials. The resolved source is surfaced to the UI so
//! externally-managed tokens read as such (disconnecting in Jiji only
//! clears the keychain).

use std::process::Command;
use std::sync::{atomic::AtomicBool, Mutex};
use std::time::Duration;
use jiji_core::process::{executable, run};

use serde::{Deserialize, Serialize};

use crate::error::ForgeError;
use crate::remote::{ForgeRepo, ForgeProvider};

/// Where the active token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TokenSource {
    /// Stored by Jiji in the system keychain (the in-app login).
    Keychain,
    /// `GITHUB_TOKEN` / `GH_TOKEN` environment variable.
    Environment,
    /// Read from the `gh` CLI's credential store (`gh auth token`).
    GhCli,
    GlabCli,
    TeaCli,
    OriginCli,
}

impl TokenSource {
    pub fn description(self) -> &'static str {
        match self {
            Self::Keychain => "the system keychain",
            Self::Environment => "the environment",
            Self::GhCli => "the gh CLI",
            Self::GlabCli => "the glab CLI",
            Self::TeaCli => "the tea CLI",
            Self::OriginCli => "the origin CLI",
        }
    }
}

/// Authentication state for the UI: which token would be used, and the
/// login it verified as (when a verification has happened this session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeAuth {
    /// `None` — no token anywhere; the UI offers connecting.
    pub source: Option<TokenSource>,
    /// Account the token last verified as, when known.
    pub login: Option<String>,
}

/// Everything the Publish surface needs to render the forge connection:
/// the detected repository plus authentication state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeStatus {
    /// Project behind the open jj repo's preferred remote, when one is.
    pub repo: Option<ForgeRepo>,
    pub auth: ForgeAuth,
}

/// A token plus where it came from.
#[derive(Clone)]
pub struct ResolvedToken {
    pub token: String,
    pub source: TokenSource,
}

impl std::fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedToken")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Persistent token storage. One implementation is the real keychain; tests
/// use the in-memory store.
pub trait TokenStore: Send + Sync {
    fn host(&self) -> &str {
        "github.com"
    }
    fn get(&self) -> Result<Option<String>, ForgeError>;
    fn set(&self, token: &str) -> Result<(), ForgeError>;
    fn delete(&self) -> Result<(), ForgeError>;
}

/// System-keychain storage, one entry per forge host. On macOS the entry
/// lands in Keychain Services as service "jiji.github" with the host as the
/// account, so a future GitHub Enterprise host gets its own token.
pub struct KeychainTokenStore {
    host: String,
}

impl KeychainTokenStore {
    pub fn new(host: impl Into<String>) -> Self {
        Self { host: host.into() }
    }

    fn entry(&self) -> Result<keyring::Entry, ForgeError> {
        keyring::Entry::new("jiji.github", &self.host)
            .map_err(|err| ForgeError::Keychain(err.to_string()))
    }
}

impl TokenStore for KeychainTokenStore {
    fn host(&self) -> &str {
        &self.host
    }

    fn get(&self) -> Result<Option<String>, ForgeError> {
        match self.entry()?.get_password() {
            Ok(token) if token.is_empty() => Ok(None),
            Ok(token) => Ok(Some(token)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(ForgeError::Keychain(err.to_string())),
        }
    }

    fn set(&self, token: &str) -> Result<(), ForgeError> {
        self.entry()?
            .set_password(token)
            .map_err(|err| ForgeError::Keychain(err.to_string()))
    }

    fn delete(&self) -> Result<(), ForgeError> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(ForgeError::Keychain(err.to_string())),
        }
    }
}

/// In-memory store for tests and stubbed hosts.
#[derive(Default)]
pub struct MemoryTokenStore {
    token: Mutex<Option<String>>,
}

impl TokenStore for MemoryTokenStore {
    fn get(&self) -> Result<Option<String>, ForgeError> {
        Ok(self.token.lock().expect("token lock poisoned").clone())
    }

    fn set(&self, token: &str) -> Result<(), ForgeError> {
        *self.token.lock().expect("token lock poisoned") = Some(token.to_owned());
        Ok(())
    }

    fn delete(&self) -> Result<(), ForgeError> {
        *self.token.lock().expect("token lock poisoned") = None;
        Ok(())
    }
}

/// Resolve the token Jiji should use: the keychain (Jiji's own login),
/// then `GITHUB_TOKEN`/`GH_TOKEN`, then the `gh` CLI's stored credentials.
/// `None` means nothing anywhere — the UI's connect state. A keychain read
/// failure degrades to the fallbacks (an env token should still work when
/// the keychain is locked) and is logged, not returned.
pub fn resolve_token(store: &dyn TokenStore) -> Result<Option<ResolvedToken>, ForgeError> {
    resolve_token_impl(store, &|var| std::env::var(var).ok(), &|| {
        cli_token(store.host())
    })
}

fn resolve_token_impl(
    store: &dyn TokenStore,
    env: &dyn Fn(&str) -> Option<String>,
    cli: &dyn Fn() -> Option<String>,
) -> Result<Option<ResolvedToken>, ForgeError> {
    let Some(service) = ForgeProvider::for_host(store.host()) else {
        return Ok(None);
    };
    match store.get() {
        Ok(Some(token)) => {
            return Ok(Some(ResolvedToken {
                token,
                source: TokenSource::Keychain,
            }));
        }
        Ok(None) => {}
        Err(err) => log::warn!("keychain token read failed; trying fallbacks: {err}"),
    }
    // No public token variable applies to an enterprise host. Never fall
    // back to another forge's CLI just because an environment key is unset.
    let keys: &[&str] = match store.host() {
        "github.com" => &["GITHUB_TOKEN", "GH_TOKEN"],
        "gitlab.com" => &["GITLAB_TOKEN", "GLAB_TOKEN"],
        "codeberg.org" => &["CODEBERG_TOKEN", "FORGEJO_TOKEN"],
        "origin.cursor.com" => &["CURSOR_ORIGIN_TOKEN"],
        _ => &[],
    };
    if let Some(token) = keys
        .iter()
        .filter_map(|key| env(key))
        .find(|t| !t.trim().is_empty())
    {
        return Ok(Some(ResolvedToken {
            token: token.trim().to_owned(),
            source: TokenSource::Environment,
        }));
    }
    Ok(cli().map(|token| ResolvedToken {
        token,
        source: match service {
            ForgeProvider::GitHub => TokenSource::GhCli,
            ForgeProvider::GitLab => TokenSource::GlabCli,
            ForgeProvider::Codeberg => TokenSource::TeaCli,
            ForgeProvider::CursorOrigin => TokenSource::OriginCli,
        },
    }))
}

/// Read only the selected host's noninteractive CLI credential. Never log
/// output or include the returned credential in an argument or an error.
fn cli_token(host: &str) -> Option<String> {
    let (program, args): (_, &[&str]) = match ForgeProvider::for_host(host)? {
        ForgeProvider::GitHub => ("gh", &["auth", "token", "--hostname", host]),
        ForgeProvider::GitLab => ("glab", &["config", "get", "token", "--host", host]),
        ForgeProvider::Codeberg => ("tea", &["login", "helper", "get"]),
        ForgeProvider::CursorOrigin => ("origin", &["auth", "token"]),
    };
    let binary = executable(program).ok().or_else(|| {
        ["/opt/homebrew/bin", "/usr/local/bin"]
            .into_iter()
            .map(|dir| std::path::Path::new(dir).join(program))
            .find(|p| p.is_absolute() && p.is_file())
    })?;
    let mut command = Command::new(binary);
    command
        .args(args)
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GLAB_PROMPT_DISABLED", "1");
    let input = (host == "codeberg.org").then(|| b"protocol=https\nhost=codeberg.org\n\n".to_vec());
    let output = run(
        &mut command,
        input,
        64 * 1024,
        Duration::from_secs(5),
        &AtomicBool::new(false),
    )
    .ok()?;
    if !output.success() || output.truncated {
        return None;
    }
    parse_cli_token(host, std::str::from_utf8(&output.stdout).ok()?)
}

fn parse_cli_token(host: &str, output: &str) -> Option<String> {
    let token = if host == "codeberg.org" {
        if output
            .lines()
            .filter_map(|line| line.strip_prefix("host="))
            .any(|name| name != host)
        {
            return None;
        }
        output
            .lines()
            .find_map(|line| line.strip_prefix("password="))?
    } else {
        output.trim()
    };
    (!token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())).then(|| token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn no_gh() -> Option<String> {
        None
    }

    #[test]
    fn keychain_wins_over_everything() {
        let store = MemoryTokenStore::default();
        store.set("stored").unwrap();
        let resolved = resolve_token_impl(&store, &|_| Some("from-env".into()), &|| {
            Some("from-gh".into())
        })
        .unwrap()
        .unwrap();
        assert_eq!(resolved.token, "stored");
        assert_eq!(resolved.source, TokenSource::Keychain);
    }

    #[test]
    fn env_wins_over_gh_and_prefers_github_token() {
        let store = MemoryTokenStore::default();
        let resolved = resolve_token_impl(
            &store,
            &|var| match var {
                "GITHUB_TOKEN" => Some("primary".into()),
                "GH_TOKEN" => Some("secondary".into()),
                _ => None,
            },
            &|| Some("from-gh".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved.token, "primary");
        assert_eq!(resolved.source, TokenSource::Environment);

        // An empty GITHUB_TOKEN falls through to GH_TOKEN.
        let resolved = resolve_token_impl(
            &store,
            &|var| match var {
                "GITHUB_TOKEN" => Some(String::new()),
                "GH_TOKEN" => Some("secondary".into()),
                _ => None,
            },
            &no_gh,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved.token, "secondary");
    }

    #[test]
    fn gh_cli_is_the_last_fallback_and_none_means_none() {
        let store = MemoryTokenStore::default();
        let resolved = resolve_token_impl(&store, &no_env, &|| Some("gho_x".into()))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.source, TokenSource::GhCli);

        assert!(resolve_token_impl(&store, &no_env, &no_gh)
            .unwrap()
            .is_none());
    }

    #[test]
    fn broken_keychain_degrades_to_fallbacks() {
        struct BrokenStore(&'static str);
        impl TokenStore for BrokenStore {
            fn host(&self) -> &str {
                self.0
            }
            fn get(&self) -> Result<Option<String>, ForgeError> {
                Err(ForgeError::Keychain("locked".into()))
            }
            fn set(&self, _: &str) -> Result<(), ForgeError> {
                unreachable!()
            }
            fn delete(&self) -> Result<(), ForgeError> {
                unreachable!()
            }
        }
        let env = |var: &str| match var {
            "GH_HOST" => Some("company.github.com".into()),
            "GITHUB_TOKEN" => Some("env-token".into()),
            _ => None,
        };
        for (host, var) in [
            ("gitlab.com", "GITLAB_TOKEN"),
            ("codeberg.org", "CODEBERG_TOKEN"),
            ("origin.cursor.com", "CURSOR_ORIGIN_TOKEN"),
        ] {
            assert!(resolve_token_impl(&BrokenStore(host), &env, &no_gh)
                .unwrap()
                .is_none());
            let token = resolve_token_impl(&BrokenStore(host), &|key| Some(key.to_owned()), &no_gh)
                .unwrap()
                .unwrap();
            assert_eq!(token.token, var);
        }
        assert!(
            resolve_token_impl(&BrokenStore("gitlab.com.example"), &env, &|| Some(
                "wrong".into()
            ))
            .unwrap()
            .is_none()
        );
        assert_eq!(
            parse_cli_token("codeberg.org", "host=codeberg.org\npassword=test\n").as_deref(),
            Some("test")
        );
        assert_eq!(
            parse_cli_token("codeberg.org", "host=elsewhere\npassword=test\n"),
            None
        );
        assert_eq!(parse_cli_token("gitlab.com", "unexpected\nmessage"), None);
        let resolved = resolve_token_impl(&BrokenStore("github.com"), &env, &no_gh)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.source, TokenSource::Environment);
        assert!(
            resolve_token_impl(&BrokenStore("company.github.com"), &env, &no_gh)
                .unwrap()
                .is_none()
        );
    }
}
