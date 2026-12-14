use super::*;
use std::collections::HashMap;

impl Project<'_> {
    pub(super) fn ensure_writable_origin(&self) -> Result<()> {
        if self.service() == CursorOrigin {
            let data = self.get("")?;
            let repo = data.get("repo").unwrap_or(&data);
            if repo["mirror"]["status"]
                .as_str()
                .or_else(|| repo["mirrorStatus"].as_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("inbound"))
            {
                return Err(self.error("This project mirrors GitHub. Open the upstream project to manage pull requests."));
            }
        }
        Ok(())
    }

    pub(super) fn open_list(&self, checks: bool) -> Result<PrStateReport> {
        // Updating an MR must not move it across our page boundary. New
        // GitLab requests append, then the overview shows newest first.
        let query = if self.service() == GitLab {
            "state=opened&scope=all&order_by=created_at&sort=asc"
        } else {
            "state=open"
        };
        let mut prs: Vec<PrSummary> = Vec::new();
        let mut ids = HashMap::<u64, usize>::new();
        let route = format!("{}?{query}", self.route());
        self.pages(&route, "pullRequests", |rows| {
            for item in rows {
                let pr = self.parse(item)?;
                let changed = || {
                    self.error(
                        "The list of open requests changed during loading. Refresh and retry.",
                    )
                };
                if pr.state != PrState::Open {
                    return Err(changed());
                }
                if let Some(&index) = ids.get(&pr.number) {
                    // A page can overlap its neighbour. Accept refreshed
                    // metadata only while both branches and the tip agree.
                    let old = &prs[index];
                    if old.head_branch != pr.head_branch
                        || old.head_owner != pr.head_owner
                        || old.head_commit != pr.head_commit
                        || old.base_branch != pr.base_branch
                    {
                        return Err(changed());
                    }
                    prs[index] = pr;
                } else {
                    ids.insert(pr.number, prs.len());
                    prs.push(pr);
                }
            }
            Ok(false)
        })?;
        if self.service() == GitLab {
            prs.reverse();
        }
        if checks {
            self.fill_checks(&mut prs);
        }
        Ok(PrStateReport {
            prs,
            truncated: false,
        })
    }

    pub(super) fn own(&self, p: &PrSummary) -> bool {
        p.head_owner.as_deref() == Some(self.repo.owner.as_str())
    }

    pub(super) fn detail(&self, number: u64) -> Result<(PrSummary, Value)> {
        let mut data = self.get(&self.pull(number))?;
        if data["pullRequest"].is_object() {
            data = data["pullRequest"].take();
        }
        let pr = self.parse(&data)?;
        if pr.number != number {
            return Err(self.error("The service returned another request."));
        }
        Ok((pr, data))
    }

    pub(super) fn parse(&self, raw: &Value) -> Result<PrSummary> {
        let v = raw.get("pullRequest").unwrap_or(raw);
        let bad =
            || self.error("Incomplete request data. Refresh and check access to both branches.");
        let gl = self.service() == GitLab;
        let num = positive(&v[if gl { "iid" } else { "number" }]).ok_or_else(bad)?;
        let state = match v["state"].as_str() {
            Some("opened" | "open") => PrState::Open,
            Some("merged") => PrState::Merged,
            Some("closed") if v["merged"] == true || !v["merged_at"].is_null() => PrState::Merged,
            Some("closed" | "locked") => PrState::Closed,
            _ => return Err(bad()),
        };
        let title = text(&v["title"]).ok_or_else(bad)?;
        let draft = v["draft"] == true
            || v["work_in_progress"] == true
            || (self.service() == Codeberg
                && (title.to_ascii_lowercase().starts_with("wip:")
                    || title.to_ascii_lowercase().starts_with("draft:")));
        let title = if draft {
            publish::clean_title(self.service(), &title).to_owned()
        } else {
            title
        };
        let head = &v["head"];
        let local = match self.service() {
            GitLab => positive(&v["source_project_id"])
                .is_some_and(|source| Some(source) == positive(&v["target_project_id"])),
            Codeberg => {
                let full = text(&head["repo"]["full_name"]);
                let head_id = positive(&head["repo_id"]).or_else(|| positive(&head["repo"]["id"]));
                let base_id =
                    positive(&v["base"]["repo_id"]).or_else(|| positive(&v["base"]["repo"]["id"]));
                match (head_id, base_id) {
                    (Some(h), Some(b)) => h == b,
                    _ => full.is_some_and(|slug| slug.eq_ignore_ascii_case(&self.repo.slug())),
                }
            }
            CursorOrigin => {
                text(&head["repo"]["fullName"]).is_none_or(|slug| slug == self.repo.slug())
            }
            GitHub => unreachable!(),
        };
        // A fork may have the same namespace or branch name. An absent owner
        // prevents push, takeover, and automatic attachment to a local bookmark.
        let head_owner = local.then(|| self.repo.owner.clone());
        let reference = |side: &str, gl_name: &str| -> Result<String> {
            let branch = text(if gl { &v[gl_name] } else { &v[side]["ref"] }).ok_or_else(bad)?;
            Ok(branch
                .strip_prefix("refs/heads/")
                .unwrap_or(&branch)
                .to_owned())
        };
        let head_commit = sha(if gl { &v["sha"] } else { &head["sha"] })
            .or_else(|| sha(&v["version"]["headSha"]))
            .ok_or_else(bad)?;
        let mut pr = PrSummary {
            number: num,
            title,
            url: self.repo.request_url(num),
            state,
            is_draft: draft,
            head_branch: reference("head", "source_branch")?,
            head_commit,
            head_owner,
            base_branch: reference("base", "target_branch")?,
            body: text(&v[if gl { "description" } else { "body" }]),
            review: match v["detailed_merge_status"].as_str() {
                Some("requested_changes") => ReviewDecision::ChangesRequested,
                Some("not_approved") => ReviewDecision::ReviewRequired,
                _ if v["approved"] == true => ReviewDecision::Approved,
                _ => ReviewDecision::None,
            },
            checks: ChecksRollup::None,
            merge_commit: sha(&v["merge_commit_sha"])
                .or_else(|| sha(&v["squash_commit_sha"]))
                .or_else(|| sha(&v["mergeCommitSha"])),
            stack: None,
            author: text(&v["author"]["username"])
                .or_else(|| text(&v["user"]["login"]))
                .or_else(|| text(&v["author"]["login"]))
                .or_else(|| text(&v["author"]["name"])),
        };
        if gl {
            pr.checks = checks::pipeline(v).0;
        }
        Ok(pr)
    }

    pub(super) fn merged_for(&self, branch: &str) -> Result<Option<PrSummary>> {
        let query = match self.service() {
            GitLab => format!(
                "state=merged&scope=all&source_branch={}&order_by=updated_at",
                encode(branch)
            ),
            CursorOrigin => format!("state=closed&head={}", encode(branch)),
            Codeberg => format!("state=closed&sort=recentclose&head={}", encode(branch)),
            GitHub => unreachable!(),
        };
        let mut found = None;
        self.pages(
            &format!("{}?{query}", self.route()),
            "pullRequests",
            |rows| {
                for row in rows {
                    let candidate = if self.service() == GitLab {
                        &row["source_branch"]
                    } else {
                        &row["head"]["ref"]
                    };
                    if candidate
                        .as_str()
                        .map(|s| s.strip_prefix("refs/heads/").unwrap_or(s))
                        != Some(branch)
                    {
                        continue;
                    }
                    let p = self.parse(row)?;
                    if p.state == PrState::Merged && self.own(&p) {
                        found = Some(p);
                        return Ok(true);
                    }
                }
                Ok(false)
            },
        )?;
        Ok(found)
    }

    pub(super) fn branch(&self, branch: &str) -> Result<String> {
        match self.service() {
            GitLab | Codeberg => {
                let route = if self.service() == GitLab {
                    "/repository"
                } else {
                    ""
                };
                let answer = self.get(&format!("{route}/branches/{}", encode(branch)))?;
                sha(&answer["commit"]["id"]).or_else(|| sha(&answer["commit"]["sha"]))
            }
            CursorOrigin => {
                let mut hit = None;
                self.pages("/branches", "branches", |rows| {
                    hit = rows
                        .iter()
                        .find(|row| row["name"] == branch)
                        .and_then(|row| sha(&row["sha"]).or_else(|| sha(&row["commit"]["sha"])));
                    Ok(hit.is_some())
                })?;
                hit
            }
            GitHub => unreachable!(),
        }
        .ok_or_else(|| self.error(format!("Could not read the tip of {branch}.")))
    }
}
