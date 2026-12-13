//! Boundary-safe forge errors, mirroring `jiji-core`'s `BackendError` shape:
//! plain-language messages plus a stable machine-readable code for the UI.

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("{0}")]
    Service(String),
    #[error("{0}")]
    MissingToken(String),
    #[error("{0}")]
    ServiceAuth(String),
    #[error(
        "No GitHub token found. Connect in the Publish section, set GITHUB_TOKEN, or run `gh auth login`"
    )]
    NoToken,
    #[error("GitHub rejected the token: {0}")]
    AuthFailed(String),
    /// A 403 that is neither a rate limit nor a refused endpoint: missing
    /// scopes, SSO enforcement or an organization's policy. It gives
    /// GitHub's reason rather than blame the token, and keeps a rejected
    /// token's code, so whatever reads codes is unchanged.
    #[error("GitHub refused the request: {0}")]
    Forbidden(String),
    #[error("GitHub rate limit exceeded: try again in {0}s")]
    RateLimited(u64),
    #[error("Not found on GitHub: {0}")]
    NotFound(String),
    #[error("GitHub request failed: {0}")]
    Api(String),
    /// The repository, or its host, has no stacked pull requests: the
    /// stacks endpoints answer a bare 404 there. Kept apart from other
    /// failed requests because a publish that links a stack only by a
    /// setting goes on without the link.
    #[error("GitHub request failed: {0}")]
    NoStacks(String),
    /// GitHub answered an asynchronous merge with "failed": it merged
    /// nothing, and `reason` is its own message. Kept apart so a landing
    /// can say what that means for a stack.
    #[error("GitHub request failed: GitHub did not merge #{number}: {reason}")]
    MergeFailed { number: u64, reason: String },
    #[error("Could not reach GitHub: {0}")]
    Network(String),
    #[error("Could not access the system keychain: {0}")]
    Keychain(String),
    #[error("{0}")]
    WorkflowLock(String),
    #[error("Cannot submit this stack: {0}")]
    Plan(String),
    #[error("Cannot land this stack: {0}")]
    Land(String),
    #[error("Cannot ship this stack: {0}")]
    Ship(String),
}

impl ForgeError {
    /// Stable machine-readable code for the UI.
    pub fn code(&self) -> &'static str {
        match self {
            ForgeError::Service(_) => "forge_failed",
            ForgeError::NoToken | ForgeError::MissingToken(_) => "no_token",
            ForgeError::ServiceAuth(_) => "auth_failed",
            ForgeError::AuthFailed(_) | ForgeError::Forbidden(_) => "auth_failed",
            ForgeError::RateLimited(_) => "rate_limited",
            ForgeError::NotFound(_) => "not_found",
            ForgeError::Api(_) | ForgeError::NoStacks(_) | ForgeError::MergeFailed { .. } => {
                "api_failed"
            }
            ForgeError::Network(_) => "network_failed",
            ForgeError::Keychain(_) => "keychain_failed",
            ForgeError::WorkflowLock(_) => "cli_busy",
            ForgeError::Plan(_) => "plan_failed",
            ForgeError::Land(_) => "plan_failed",
            ForgeError::Ship(_) => "plan_failed",
        }
    }
}
