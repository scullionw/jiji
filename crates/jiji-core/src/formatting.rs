//! Preview and results of applying the user's jj fix tools.
use crate::snapshot::MutationOutcome;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Tool {
    #[serde(default)]
    pub enabled: Option<bool>,
    pub command: Vec<String>,
    pub patterns: Vec<String>,
    #[serde(default)]
    pub line_range_args: Option<Vec<String>>,
    #[serde(default)]
    pub line_range_arg: Option<String>,
    #[serde(default)]
    pub run_tool_if_zero_line_ranges: Option<bool>,
}

impl Tool {
    pub fn ranges(&self) -> Option<&[String]> {
        self.line_range_args
            .as_deref()
            .or_else(|| self.line_range_arg.as_ref().map(std::slice::from_ref))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub operation: String,
    pub commits: Vec<String>,
    pub affected: usize,
    pub tools: std::collections::BTreeMap<String, Tool>,
    pub(crate) aliases: std::collections::BTreeMap<String, String>,
    pub workspace: std::path::PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Failure {
    pub path: String,
    pub tool: String,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub outcome: MutationOutcome,
    pub checked_commits: usize,
    pub fixed_commits: usize,
    pub changed_versions: usize,
    pub failed_versions: usize,
    /// A bounded sample. One path can have different contents at each revision.
    pub failures: Vec<Failure>,
}
