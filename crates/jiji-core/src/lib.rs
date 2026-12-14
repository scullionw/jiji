//! JJ-native repo snapshot and mutation boundaries for Jiji.
//!
//! This crate should stay focused on local repository state and JJ operations.
//! Remote forges, PRs, and auto-land orchestration belong in `jiji-forge`.
//!
//! The UI consumes immutable snapshot DTOs (`snapshot`) produced through the
//! `RepoBackend` boundary (`backend`). The real implementation is the
//! jj-lib-backed `JjBackend` (`jj`); a deterministic mock (`mock`) remains
//! available for UI development against stable data.

pub mod backend;
pub mod bisect;
pub mod checkout;
pub mod completion;
pub mod control;
pub mod convergence;
pub mod formatting;
pub mod funcname;
pub mod gerrit;
pub mod inspect;
pub mod intraline;
pub mod jj;
pub(crate) mod merge_tool;
pub mod mock;
pub mod moves;
pub mod overview;
pub mod process;
pub mod reader;
pub mod remote;
pub mod request;
pub mod review;
pub mod settings;
pub mod snapshot;
pub mod tags;
pub mod watch;

pub use backend::{BackendError, MockBackend, RepoBackend};
pub use jj::JjBackend;
/// Use jj's spelling for workspaces and paths passed to Git. On Windows,
/// std canonicalization adds a verbatim prefix that Git can mistake for
/// a network share. jj removes it only where doing so preserves the path.
pub use jj_lib::file_util::canonicalize as canonicalize_path;
pub use settings::UserConfigSource;
pub use snapshot::RepoSnapshot;
pub use watch::RepoWatcher;

/// "a", "a and b", "a, b and c" in plans, warnings and operation summaries.
pub fn name_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}
