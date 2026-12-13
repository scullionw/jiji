//! Shared paste-ready launcher definitions. Printing or copying these
//! never opens a repository and never changes the user's configuration.
use clap::ValueEnum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ToolConfig {
    Jj,
    Git,
}

impl ToolConfig {
    pub fn name(self) -> &'static str {
        match self {
            Self::Jj => "jj",
            Self::Git => "git",
        }
    }

    pub fn snippet(self, program: &str) -> Result<String, &'static str> {
        if program.trim().is_empty() || program.chars().any(char::is_control) {
            return Err("Use a nonempty executable name or path without control characters.");
        }
        // For this restricted alphabet a JSON string is also a quoted
        // TOML or Git config string. Git then hands its value to a shell.
        let quote = |value: &str| serde_json::to_string(value).expect("serializing a string");
        Ok(match self {
            Self::Jj => format!(
                r#"[merge-tools.jiji]
program = {}
diff-args = ["tool", "diff", "--", "$left", "$right"]
edit-args = ["tool", "split", "--", "$left", "$right"]
merge-args = ["tool", "merge", "--path=$path", "--", "$base", "$left", "$right", "$output"]
"#,
                quote(program)
            ),
            Self::Git => {
                let program = format!("'{}'", program.replace('\'', r#"'\''"#));
                let diff = format!(r#"{program} tool diff -- "$LOCAL" "$REMOTE""#);
                let merge =
                    format!(r#"{program} tool merge -- "$BASE" "$LOCAL" "$REMOTE" "$MERGED""#);
                format!(
                    "[difftool \"jiji\"]\n    cmd = {}\n[mergetool \"jiji\"]\n    cmd = {}\n    trustExitCode = true\n",
                    quote(&diff),
                    quote(&merge)
                )
            }
        })
    }
}
