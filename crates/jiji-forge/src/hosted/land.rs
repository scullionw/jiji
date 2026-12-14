//! Manual and watched landing use the same strict candidate read. Only
//! direct merges of one reviewed head are allowed through these adapters.
use super::*;
use crate::github::{AsyncMerge, Restack};
use crate::land::Mergeable;
use crate::{MergeMethod, MergeStateStatus, PrLandState, ReadinessForge, SubmitForge};

impl Project<'_> {
    fn policy(&self, number: u64, data: &Value) -> Result<(Mergeable, MergeStateStatus)> {
        use crate::land::Mergeable::*;
        use MergeStateStatus as State;
        Ok(match self.service() {
            GitLab => match data["detailed_merge_status"].as_str() {
                Some("mergeable") => (Mergeable, State::Clean),
                Some("conflict") => (Conflicting, State::Dirty),
                Some("need_rebase") => (Mergeable, State::Behind),
                Some("checking" | "preparing" | "unchecked") | None => (Unknown, State::Unknown),
                _ => (Mergeable, State::Blocked),
            },
            Codeberg => match data["mergeable"].as_bool() {
                Some(true) => (Mergeable, State::Clean),
                Some(false) => (Conflicting, State::Dirty),
                None => (Unknown, State::Unknown),
            },
            CursorOrigin => {
                // A native stack merge can also land unreviewed ancestors.
                // Jiji publishes and merges ordinary base-linked requests.
                if data.get("stack").is_some_and(|v| !v.is_null()) {
                    return Err(self.error("This request belongs to an Origin stack. Review and land its whole prefix on Origin."));
                }
                let view = self.get(&format!("{}/mergeability", self.pull(number)))?;
                match view["verdict"].as_str() {
                    Some("mergeable") => (Mergeable, State::Clean),
                    Some("pending") => (Unknown, State::Unknown),
                    _ => (Mergeable, State::Blocked),
                }
            }
            GitHub => unreachable!(),
        })
    }

    fn merge_methods(&self) -> Result<(bool, bool, bool)> {
        let result = self.get("")?;
        let repo = result.get("repo").unwrap_or(&result);
        Ok(match self.service() {
            GitLab => {
                let squash = repo["squash_option"].as_str();
                (squash != Some("never"), squash != Some("always"), false)
            }
            Codeberg => (
                repo["allow_squash_merge"] != false,
                repo["allow_merge_commits"] != false,
                repo["allow_rebase"] == true,
            ),
            CursorOrigin => {
                if repo["mirror"]["status"] == "inbound" {
                    return Err(self.error("Land this mirror on its upstream service."));
                }
                (
                    repo["allowSquashMerge"] != false,
                    repo["allowMergeCommit"] != false,
                    false,
                )
            }
            GitHub => unreachable!(),
        })
    }

    fn unavailable(&self) -> ForgeError {
        self.error("Use an ordinary dependent request with direct landing on this service.")
    }
}

impl LandForge for Project<'_> {
    fn service_name(&self) -> &'static str {
        self.service().name()
    }
    fn find_merged_pr(&self, branch: &str) -> Result<Option<PrSummary>> {
        self.merged_for(branch)
    }

    fn pr_land_state(&self, number: u64, _base: &str) -> Result<PrLandState> {
        let (mut pr, data) = self.detail(number)?;
        if pr.state == PrState::Open && !self.own(&pr) {
            return Err(self
                .error("This request comes from a different repository. Land it on the service."));
        }
        let open = pr.state == PrState::Open;
        let (mergeable, mut merge_state) = if open {
            pr.checks = self.checks(&pr, &data)?.0;
            // GitLab already exposes mandatory policy in detailed_merge_status.
            // Forgejo reports requested changes only in the reviews list.
            pr.review = if self.service() == Codeberg {
                self.review_decision(&pr)?
            } else {
                self.review_decision(&pr).unwrap_or(pr.review)
            };
            // Forgejo sets mergeable=false on drafts even when the
            // trees merge. The merge step reads policy again after promotion.
            if self.service() == Codeberg && pr.is_draft {
                (Mergeable::Mergeable, MergeStateStatus::Draft)
            } else {
                self.policy(number, &data)?
            }
        } else {
            (Mergeable::Unknown, MergeStateStatus::Unknown)
        };
        if merge_state == MergeStateStatus::Clean
            && (matches!(
                pr.checks,
                ChecksRollup::Pending | ChecksRollup::Failing | ChecksRollup::Warning
            ) || matches!(
                pr.review,
                ReviewDecision::ReviewRequired | ReviewDecision::ChangesRequested
            ))
        {
            merge_state = MergeStateStatus::Blocked;
        }
        let (allows_squash, allows_merge, allows_rebase) = if open {
            self.merge_methods()?
        } else {
            (false, false, false)
        };
        Ok(PrLandState {
            node_id: format!("{number}:{}", pr.head_commit),
            state: pr.state,
            is_draft: pr.is_draft,
            mergeable,
            merge_state,
            review: pr.review,
            checks: pr.checks,
            base_branch: pr.base_branch,
            head_commit: pr.head_commit,
            merge_commit: pr.merge_commit,
            stack: None,
            auto_merge_enabled: data["merge_when_pipeline_succeeds"] == true
                || data["autoMerge"].is_object(),
            in_merge_queue: false,
            auto_merge_allowed: false,
            queue_on_base: false,
            queue_method: None,
            allows_squash,
            allows_merge,
            allows_rebase,
        })
    }

    fn merge_pr(
        &self,
        number: u64,
        method: MergeMethod,
        expected_head: &str,
        title: Option<&str>,
        message: Option<&str>,
    ) -> Result<()> {
        if sha(&Value::String(expected_head.into())).is_none() {
            return Err(self.error("A full reviewed head is required."));
        }
        let path = format!("{}/merge", self.pull(number));
        let squash = method == MergeMethod::Squash;
        let (verb, payload) = match self.service() {
            GitLab => {
                if method == MergeMethod::Rebase {
                    return Err(self.unavailable());
                }
                let mut body = json!({"sha":expected_head,"squash":squash,"should_remove_source_branch":false});
                let text = [title, message]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !text.is_empty() {
                    body[if squash {
                        "squash_commit_message"
                    } else {
                        "merge_commit_message"
                    }] = text.into();
                }
                (Method::PUT, body)
            }
            Codeberg => {
                let mut body = json!({"Do":method.rest_name(),"head_commit_id":expected_head,"delete_branch_after_merge":false});
                if let Some(t) = title {
                    body["MergeTitleField"] = t.into()
                }
                if let Some(m) = message {
                    body["MergeMessageField"] = m.into()
                }
                (Method::POST, body)
            }
            CursorOrigin => {
                if method == MergeMethod::Rebase {
                    return Err(self.unavailable());
                }
                let mut body =
                    json!({"expectedHeadSha":expected_head,"mergeMethod":method.rest_name()});
                if let Some(t) = title {
                    body["commitTitle"] = t.into()
                }
                if let Some(m) = message {
                    body["commitMessage"] = m.into()
                }
                (Method::POST, body)
            }
            GitHub => unreachable!(),
        };
        let answer = self.send(verb, &path, payload)?;
        if self.service() == GitLab && answer["state"] != "merged" {
            return Err(
                self.error("The service has not confirmed a merge. Refresh before continuing.")
            );
        }
        if let Some(merged) = answer["mergedPullNumbers"].as_array() {
            if merged.len() != 1 || positive(&merged[0]) != Some(number) {
                return Err(self.error(
                    "Origin reported a different set of merged changes. Refresh to reconcile.",
                ));
            }
        }
        Ok(())
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<()> {
        SubmitForge::update_pr_base(self, number, base)
    }
    fn mark_ready(&self, id: &str) -> Result<()> {
        ReadinessForge::mark_ready(self, id)
    }
    fn open_prs_based_on(&self, base: &str) -> Result<Vec<PrSummary>> {
        Ok(self
            .open_list(false)?
            .prs
            .into_iter()
            .filter(|p| p.base_branch == base)
            .collect())
    }
    fn enable_auto_merge(
        &self,
        _: &str,
        _: MergeMethod,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<()> {
        Err(self.unavailable())
    }
    fn enqueue_pr(&self, _: &str, _: &str) -> Result<()> {
        Err(self.unavailable())
    }
    fn merge_stacked(
        &self,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: bool,
    ) -> Result<AsyncMerge> {
        Err(self.unavailable())
    }
    fn enqueue_stacked(&self, _: u64, _: &str) -> Result<AsyncMerge> {
        Err(self.unavailable())
    }
    fn await_restack(&self, _: u64, _: &str) -> Result<Restack> {
        Err(self.unavailable())
    }
}
