//! REST adapters for dependent requests outside GitHub. The request planner
//! and Git push still use the same operation and lease checks as GitHub.
mod checks;
mod land;
mod publish;
mod read;
mod reviews;
#[cfg(test)]
mod tests;

use std::io::Read;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::Method;
use serde_json::{json, Value};

use crate::client::{ForgeClient, Publishing};
use crate::github::feedback::{Check, Feedback};
use crate::ForgeProvider::{self, Codeberg, CursorOrigin, GitHub, GitLab};
use crate::{
    ChecksRollup, CiRerunReport, ForgeError, ForgeRepo, LandForge, PrState, PrStateReport,
    PrSummary, RepoPrState, ReviewDecision,
};

const MAX_PAGES: usize = 100;
const MAX_RESPONSE: u64 = 16 << 20;
type Result<T> = std::result::Result<T, ForgeError>;

pub(super) struct Hosted {
    service: ForgeProvider,
    base: String,
    http: Client,
    account_id: std::sync::OnceLock<u64>,
}

/// One transaction can remember which exact stack comment to update.
/// A later plan always reads its markers from the service again.
struct Project<'a> {
    connection: &'a Hosted,
    repo: &'a ForgeRepo,
    comments: std::sync::Mutex<Vec<publish::Comment>>,
}

struct Page {
    data: Value,
    more: Option<bool>,
}

fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn positive(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn sha(v: &Value) -> Option<String> {
    text(v)
        .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| s.to_ascii_lowercase())
}

impl Hosted {
    pub(super) fn new(repo: &ForgeRepo, token: &str) -> Result<Self> {
        let service = repo.provider;
        if service == GitHub || ForgeProvider::for_host(&repo.host) != Some(service) {
            return Err(ForgeError::Service(
                "Unrecognized API host for this repository.".into(),
            ));
        }
        let scheme = if service == Codeberg {
            "token"
        } else {
            "Bearer"
        };
        let mut headers = HeaderMap::new();
        let mut auth = HeaderValue::from_str(&format!("{scheme} {token}"))
            .map_err(|_| ForgeError::Service("Invalid token format.".into()))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        let http = Client::builder()
            .user_agent(concat!("jiji/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| ForgeError::Service("Could not initialize the API client.".into()))?;
        Ok(Self {
            service,
            base: repo.api_root(),
            http,
            account_id: Default::default(),
        })
    }

    fn bind<'a>(&'a self, repo: &'a ForgeRepo) -> Project<'a> {
        Project {
            connection: self,
            repo,
            comments: Default::default(),
        }
    }

    fn error(&self, why: impl std::fmt::Display) -> ForgeError {
        ForgeError::Service(format!("{}: {why}", self.service.name()))
    }

    fn request(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Page> {
        // Paths are constructed locally. Never follow a Link or a redirect
        // with the Authorization header. Cap decompressed response sizes.
        let read = method == Method::GET;
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        if let Some(json) = body {
            request = request.json(json);
        }
        let response = request.send().map_err(|_| {
            self.error(if read {
            "Could not reach the API. Check the connection and try again."
        } else {
            "The service did not confirm this write. Refresh before deciding whether to try again."
        })
        })?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err(ForgeError::ServiceAuth(format!(
                "{} rejected the token. Reconnect or replace it.",
                self.service.name()
            )));
        }
        if !status.is_success() {
            return Err(self.error(match status.as_u16() {
                403 => "Access denied. Check the token permissions and project rules.".to_owned(),
                404 => "The project, branch or request is missing or inaccessible.".to_owned(),
                409 | 412 => "The request changed or cannot be merged. Refresh and check its head."
                    .to_owned(),
                429 => "Rate limit reached. Wait and refresh.".to_owned(),
                n => format!("API returned HTTP {n}. Check the request and refresh."),
            }));
        }
        let headers = response.headers();
        let more = headers
            .get("x-next-page")
            .map(|v| !v.is_empty())
            .or_else(|| {
                headers
                    .get(header::LINK)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.contains("rel=\"next\"") || s.contains("rel=next"))
            });
        let mut data = Vec::new();
        response
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut data)
            .map_err(|_| self.error("Incomplete API response."))?;
        if data.len() as u64 > MAX_RESPONSE {
            return Err(self.error("The API response was too large."));
        }
        let data = if data.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&data).map_err(|_| self.error("Expected a JSON response."))?
        };
        Ok(Page { data, more })
    }
}

impl Project<'_> {
    fn service(&self) -> ForgeProvider {
        self.connection.service
    }
    fn error(&self, reason: impl std::fmt::Display) -> ForgeError {
        self.connection.error(reason)
    }
    fn data(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Page> {
        if self.repo.provider != self.service()
            || ForgeProvider::for_host(&self.repo.host) != Some(self.service())
        {
            return Err(self.error("The repository now uses another service."));
        }
        let slug = self.repo.slug();
        let endpoint = match self.service() {
            GitLab => format!("projects/{}{path}", encode(&slug)),
            Codeberg | CursorOrigin => format!("repos/{slug}{path}"),
            GitHub => unreachable!(),
        };
        self.connection.request(method, &endpoint, body)
    }

    fn get(&self, path: &str) -> Result<Value> {
        Ok(self.data(Method::GET, path, None)?.data)
    }

    fn send(&self, method: Method, path: &str, body: Value) -> Result<Value> {
        Ok(self.data(method, path, Some(&body))?.data)
    }

    fn route(&self) -> &'static str {
        if self.service() == GitLab {
            "/merge_requests"
        } else {
            "/pulls"
        }
    }

    fn pull(&self, number: u64) -> String {
        format!("{}/{number}", self.route())
    }

    /// The limits are upper bounds. Some servers silently lower a page
    /// size, so prefer explicit pagination headers whenever available.
    fn pages(
        &self,
        path: &str,
        field: &str,
        mut visit: impl FnMut(&[Value]) -> Result<bool>,
    ) -> Result<()> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut token = String::new();
        let mut cursors = std::collections::HashSet::new();
        for n in 1..=MAX_PAGES {
            let (query, limit) = match self.service() {
                GitLab => (format!("per_page=100&page={n}"), 100),
                Codeberg => (format!("limit=50&page={n}"), 50),
                CursorOrigin => (format!("pageSize=100{token}"), 100),
                GitHub => unreachable!(),
            };
            let Page { data, more } =
                self.data(Method::GET, &format!("{path}{sep}{query}"), None)?;
            let list = if self.service() == CursorOrigin {
                &data[field]
            } else {
                &data
            };
            let rows = list
                .as_array()
                .ok_or_else(|| self.error(format!("Expected a list of {field}.")))?;
            if visit(rows)? {
                return Ok(());
            }
            if self.service() == CursorOrigin {
                let Some(next) = text(&data["nextPageToken"]) else {
                    return Ok(());
                };
                if !cursors.insert(next.clone()) || next.len() > 4096 {
                    return Err(self.error("Repeated or invalid page token. Refresh and retry."));
                }
                token = format!("&pageToken={}", encode(&next));
            } else if !more.unwrap_or(rows.len() >= limit) {
                return Ok(());
            }
            if rows.is_empty() {
                break;
            }
        }
        Err(self.error("The API list is incomplete. Refresh before continuing."))
    }
}

impl ForgeClient for Hosted {
    fn viewer(&self) -> Result<String> {
        // Origin tokens can represent an installation with no user login.
        if self.service == CursorOrigin {
            let answer = self.request(Method::GET, "rate_limit", None)?;
            if !answer.data.is_object() {
                return Err(self.error("Expected an Origin account."));
            }
            return Ok("Origin".to_owned());
        }
        let answer = self.request(Method::GET, "user", None)?;
        if let Some(id) = positive(&answer.data["id"]) {
            let _ = self.account_id.set(id);
        }
        let field = if self.service == GitLab {
            "username"
        } else {
            "login"
        };
        text(&answer.data[field]).ok_or_else(|| self.error("The account has no login."))
    }

    fn open_prs(&self, repo: &ForgeRepo) -> Result<RepoPrState> {
        let project = self.bind(repo);
        project.ensure_writable_origin()?;
        let report = project.open_list(true)?;
        Ok(RepoPrState::new(report, &repo.owner))
    }

    fn pr(&self, repo: &ForgeRepo, number: u64) -> Result<PrSummary> {
        let project = self.bind(repo);
        let (mut pr, _) = project.with_checks(number)?;
        pr.review = project.review_decision(&pr).unwrap_or(pr.review);
        Ok(pr)
    }

    fn feedback(&self, repo: &ForgeRepo, number: u64) -> Result<Feedback> {
        self.bind(repo).with_checks(number).map(|(_, f)| f)
    }

    fn rerun_failed_ci(&self, _repo: &ForgeRepo, _head: &str) -> Result<CiRerunReport> {
        Err(self.error("Open this request on the service to retry its jobs."))
    }

    fn publishing<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn Publishing + 'a> {
        Box::new(self.bind(repo))
    }
    fn land<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn LandForge + 'a> {
        Box::new(self.bind(repo))
    }
}
