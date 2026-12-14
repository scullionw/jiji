use super::*;

fn label(state: ChecksRollup) -> String {
    match state {
        ChecksRollup::Passing => "SUCCESS",
        ChecksRollup::Failing => "FAILURE",
        ChecksRollup::Warning => "WARNING",
        ChecksRollup::Pending => "PENDING",
        ChecksRollup::None => "NEUTRAL",
    }
    .to_owned()
}

fn forgejo_status(raw: &Value) -> ChecksRollup {
    if raw == "warning" {
        ChecksRollup::Warning
    } else {
        rollup(raw)
    }
}

fn rollup(raw: &Value) -> ChecksRollup {
    match raw.as_str() {
        Some("success" | "passed" | "neutral" | "skipped") => ChecksRollup::Passing,
        Some(
            "error" | "failure" | "failed" | "cancelled" | "canceled" | "timed_out"
            | "action_required" | "stale",
        ) => ChecksRollup::Failing,
        _ => ChecksRollup::Pending,
    }
}

/// Only web links can go into a check badge. Never launch a service-supplied
/// custom URL scheme or a link containing user credentials.
fn link(url: &Value) -> Option<String> {
    let parsed = url::Url::parse(url.as_str()?).ok()?;
    (parsed.scheme() == "https" && parsed.username().is_empty() && parsed.password().is_none())
        .then(|| parsed.into())
}

pub(super) fn pipeline(mr: &Value) -> (ChecksRollup, Vec<Check>) {
    let run = mr
        .get("head_pipeline")
        .filter(|v| !v.is_null())
        .or_else(|| mr.get("pipeline").filter(|v| !v.is_null()));
    if let Some(run) = run {
        let checks = rollup(&run["status"]);
        let check = Check {
            name: positive(&run["id"])
                .map_or_else(|| "Pipeline".into(), |n| format!("Pipeline #{n}")),
            state: label(checks),
            description: text(&run["status"]),
            url: link(&run["web_url"]),
            ..Check::default()
        };
        return (checks, vec![check]);
    }
    let checks = match mr["detailed_merge_status"].as_str() {
        Some("ci_must_pass") => ChecksRollup::Failing,
        Some("ci_still_running" | "preparing" | "checking") => ChecksRollup::Pending,
        _ => ChecksRollup::None,
    };
    (checks, Vec::new())
}

impl Project<'_> {
    pub(super) fn checks(
        &self,
        pr: &PrSummary,
        detail: &Value,
    ) -> Result<(ChecksRollup, Vec<Check>)> {
        let head = &pr.head_commit;
        match self.service() {
            GitLab => Ok(pipeline(detail)),
            Codeberg => {
                let result = self.get(&format!("/commits/{head}/status"))?;
                let rows = result["statuses"].as_array();
                let empty = result["total_count"] == 0
                    && (result["statuses"].is_null() || rows.is_some_and(Vec::is_empty));
                // Some Forgejo responses take their SHA from the first status.
                // Only an explicitly empty result can lack that first row.
                if result["sha"]
                    .as_str()
                    .is_some_and(|sha| sha != head && !(sha.is_empty() && empty))
                {
                    return Err(self.error("Received checks for a different revision."));
                }
                if empty {
                    return Ok((ChecksRollup::None, Vec::new()));
                }
                let mut checks = Vec::new();
                if let Some(rows) = rows {
                    for status in rows {
                        let state = forgejo_status(&status["status"]);
                        checks.push(Check {
                            name: text(&status["context"]).unwrap_or_else(|| "Status".into()),
                            description: text(&status["description"]),
                            state: label(state),
                            url: link(&status["target_url"]),
                            ..Check::default()
                        });
                    }
                }
                let summary = forgejo_status(&result["state"]);
                if checks.is_empty() && summary != ChecksRollup::None {
                    checks.push(Check {
                        name: "Commit status".into(),
                        state: label(summary),
                        ..Check::default()
                    });
                }
                Ok((summary, checks))
            }
            CursorOrigin => {
                let mut failed = false;
                let mut pending = false;
                let mut checks = Vec::new();
                self.pages(
                    &format!("/commits/{head}/check-runs"),
                    "checkRuns",
                    |rows| {
                        for run in rows {
                            let state = if run["status"] == "completed" {
                                rollup(&run["conclusion"])
                            } else {
                                ChecksRollup::Pending
                            };
                            pending |= state == ChecksRollup::Pending;
                            failed |= state == ChecksRollup::Failing;
                            checks.push(Check {
                                name: text(&run["name"]).unwrap_or_else(|| "Check".into()),
                                state: label(state),
                                url: link(&run["detailsUrl"]),
                                description: text(&run["conclusion"])
                                    .or_else(|| text(&run["status"])),
                                ..Check::default()
                            });
                        }
                        Ok(false)
                    },
                )?;
                let summary = if checks.is_empty() {
                    ChecksRollup::None
                } else if pending {
                    ChecksRollup::Pending
                } else if failed {
                    ChecksRollup::Failing
                } else {
                    ChecksRollup::Passing
                };
                Ok((summary, checks))
            }
            GitHub => unreachable!(),
        }
    }

    pub(super) fn with_checks(&self, number: u64) -> Result<(PrSummary, Feedback)> {
        let (mut pr, detail) = self.detail(number)?;
        let (rollup, checks) = self.checks(&pr, &detail)?;
        pr.checks = rollup;
        let feedback = Feedback {
            title: pr.title.clone(),
            url: pr.url.clone(),
            checks,
            partial: false,
        };
        Ok((pr, feedback))
    }

    /// Keep the badge fanout bounded even on very busy projects. A direct
    /// request read or landing plan always fetches that head's checks again.
    pub(super) fn fill_badges(&self, prs: &mut [PrSummary]) {
        let mut pending: Vec<_> = prs.iter_mut().filter(|p| self.own(p)).take(16).collect();
        if pending.is_empty() {
            return;
        }
        let stride = pending.len().div_ceil(4);
        std::thread::scope(|scope| {
            for group in pending.chunks_mut(stride) {
                scope.spawn(|| {
                    for pr in group {
                        let result = if self.service() == GitLab {
                            self.detail(pr.number).and_then(|(current, _)| {
                                if current.head_commit != pr.head_commit {
                                    return Err(self.error("Request head changed."));
                                }
                                pr.review = current.review;
                                Ok(current.checks)
                            })
                        } else {
                            self.checks(pr, &Value::Null).map(|(state, _)| state)
                        };
                        if result.is_ok() {
                            pr.review = self.review_decision(pr).unwrap_or(pr.review);
                        }
                        pr.checks = result.unwrap_or(ChecksRollup::Pending);
                    }
                });
            }
        });
    }
}
