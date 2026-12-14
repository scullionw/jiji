//! Ship the same skill as the repository. Installing is an explicit
//! directory creation, never an edit to an agent's configuration.
use crate::{Error, Output, Result};
use serde_json::json;
use std::{fs, path::Path};

const SKILL: &str = include_str!("../../../skills/jiji-review/SKILL.md");
const UI: &str = include_str!("../../../skills/jiji-review/agents/openai.yaml");

pub(super) fn run(parent: Option<&Path>, out: &mut Output) -> Result<i32> {
    if let Some(parent) = parent {
        fs::create_dir_all(parent)?;
        let parent = parent.canonicalize()?;
        let dest = parent.join("jiji-review");
        if dest.symlink_metadata().is_ok() {
            return Err(Error::usage(
                "jiji-review already exists in that folder. Choose another destination.",
            ));
        }
        let stage = tempfile::Builder::new()
            .prefix(".jiji-stage-")
            .tempdir_in(&parent)?;
        let skill = stage.path().join("jiji-review");
        fs::create_dir_all(skill.join("agents"))?;
        fs::write(skill.join("SKILL.md"), SKILL)?;
        fs::write(skill.join("agents/openai.yaml"), UI)?;
        jiji_core::checkout::publish_to_new_directory(&skill, &dest)?;
        out.emit(
            &json!({"path":dest}),
            format!(
                "Installed Jiji Review in {}\n",
                crate::output::clean(&dest.display().to_string())
            ),
        )?;
    } else {
        out.emit(
            &json!({"name":"jiji-review","instructions":SKILL,"metadata":UI}),
            SKILL,
        )?;
    }
    Ok(0)
}

/// A project-scoped stdio stanza for a user to add to a client.
pub fn mcp_configuration(command: &str, workspace: &str, desktop: bool) -> String {
    let mut args = vec!["-R", workspace, "mcp", "--agent", "reviewer"];
    if desktop {
        args.push("--desktop");
    }
    serde_json::to_string_pretty(&json!({"mcpServers":{"jiji":{"command":command,"args":args}}}))
        .expect("strings serialize as JSON")
}

#[test]
fn copied_arguments_work_with_spaces_and_expose_only_requested_tools() {
    use clap::Parser as _;
    let path = "/repos/metro team/one";
    for enabled in [false, true] {
        let json: serde_json::Value = serde_json::from_str(&mcp_configuration(
            "/Applications/Jiji Desktop",
            path,
            enabled,
        ))
        .unwrap();
        let server = &json["mcpServers"]["jiji"];
        let args = server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(args.contains(&"--desktop"), enabled);
        assert!(!args.contains(&"--requests"));
        assert!(!args.contains(&"--workspace-dir"));
        let cli = crate::args::Cli::try_parse_from(
            std::iter::once(server["command"].as_str().unwrap()).chain(args),
        )
        .unwrap();
        assert_eq!(cli.repo, Path::new(path));
        assert!(matches!(cli.command, Some(crate::args::Command::Mcp(_))));
    }
}
