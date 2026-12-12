//! Details for one open PR. Never request annotations
//! on the background badge refresh, and never use this page as a land gate.
use serde_json::{json, Value};

use super::GitHubClient;
use crate::{ForgeError, ForgeRepo};

const QUERY: &str = "\
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      title url headRefOid
      commits(last: 1) { nodes { commit {
        oid
        statusCheckRollup { contexts(first: 100) {
          totalCount nodes {
            ... on StatusContext { context state targetUrl description }
            ... on CheckRun {
              name status conclusion detailsUrl permalink
              annotations(first: 10) {
                totalCount nodes { path location { start { line } } message }
              }
            }
          }
        } }
      } } }
    }
  }
}";

#[derive(Debug, Default)]
pub struct Feedback {
    pub title: String,
    pub url: String,
    pub checks: Vec<Check>,
    pub partial: bool,
}

#[derive(Debug, Default)]
pub struct Check {
    pub name: String,
    pub state: String,
    pub url: Option<String>,
    pub description: Option<String>,
    pub annotations: Vec<Annotation>,
}

#[derive(Debug)]
pub struct Annotation {
    pub path: String,
    pub line: u32,
    pub message: String,
}

impl GitHubClient {
    pub fn feedback(&self, repo: &ForgeRepo, number: u64) -> Result<Feedback, ForgeError> {
        let data = self.graphql(
            QUERY,
            json!({"owner": repo.owner, "name": repo.name, "number": number}),
        )?;
        parse(&data["repository"]["pullRequest"], number)
    }
}

fn nodes<'a>(page: &'a Value, partial: &mut bool) -> &'a [Value] {
    let nodes = page["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    *partial |= page["totalCount"]
        .as_u64()
        .is_some_and(|n| n > nodes.len() as u64);
    nodes
}

// External check providers control these URLs.
fn link(value: &Value) -> Option<String> {
    let url = url::Url::parse(value.as_str()?).ok()?;
    matches!(url.scheme(), "https" | "http").then(|| url.into())
}

fn parse(pr: &Value, number: u64) -> Result<Feedback, ForgeError> {
    if pr.is_null() {
        return Err(ForgeError::NotFound(format!("pull request #{number}")));
    }
    let required = |v: &Value, field: &str| {
        v[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ForgeError::Api(format!("PR #{number} feedback missing {field}")))
    };
    let commit = &pr["commits"]["nodes"][0]["commit"];
    let head = required(pr, "headRefOid")?;
    if commit["oid"] != head {
        return Err(ForgeError::Api(format!(
            "PR #{number} changed while reading checks. Refresh to try again."
        )));
    }

    let mut partial = false;
    let mut checks = Vec::new();
    let contexts = &commit["statusCheckRollup"]["contexts"];
    for item in nodes(contexts, &mut partial) {
        let annotations = nodes(&item["annotations"], &mut partial)
            .iter()
            .filter_map(|v| {
                Some(Annotation {
                    path: v["path"].as_str()?.to_owned(),
                    line: v["location"]["start"]["line"].as_u64()?.try_into().ok()?,
                    message: v["message"].as_str()?.to_owned(),
                })
            })
            .collect();
        checks.push(Check {
            name: required(item, "name").or_else(|_| required(item, "context"))?,
            state: ["conclusion", "status", "state"]
                .iter()
                .find_map(|key| item[key].as_str())
                .unwrap_or("UNKNOWN")
                .to_owned(),
            url: ["detailsUrl", "targetUrl", "permalink"]
                .iter()
                .find_map(|key| link(&item[key])),
            description: item["description"].as_str().map(str::to_owned),
            annotations,
        });
    }
    Ok(Feedback {
        title: required(pr, "title")?,
        url: link(&pr["url"]).ok_or_else(|| ForgeError::Api("Missing PR URL".into()))?,
        checks,
        partial,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_incomplete_checks_and_rejects_changed_heads() {
        let mut pr = json!({
            "url":"https://github.com/a/b/pull/9","title":"Work",
            "headRefOid":"head",
            "commits":{"nodes":[{"commit":{"oid":"head","statusCheckRollup":{"contexts":{"totalCount":3,"nodes":[
                {"context":"lint", "state":"ERROR","targetUrl":"file:///local"},
                {"name":"tests","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://ci.test/job",
                 "annotations":{"nodes":[{"path":"src/lib.rs","location":{"start":{"line":3}},"message":"failed"}]}}
            ]}}}}]}
        });
        let detail = parse(&pr, 9).unwrap();
        assert!(detail.partial);
        let (lint, tests) = (&detail.checks[0], &detail.checks[1]);
        assert!(lint.url.is_none());
        assert_eq!(tests.state, "FAILURE");
        assert_eq!(tests.annotations[0].line, 3);
        pr["headRefOid"] = json!("new");
        assert!(parse(&pr, 9).is_err());
    }
}
