use super::*;
use crate::comment::{is_stack_comment, parse_stack_data};
use crate::{
    ExistingComment, PrDraftState, ReadinessForge, ShipForge, StackCommentSource, SubmitForge,
};

#[derive(Clone)]
pub(super) struct Comment {
    endpoint: String,
    body: String,
}

pub(super) fn clean_title(service: ForgeProvider, title: &str) -> &str {
    if matches!(service, Codeberg | GitLab) {
        for prefix in ["Draft:", "WIP:", "[Draft]", "[WIP]", "(Draft)", "(WIP)"] {
            if title
                .get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
            {
                return title[prefix.len()..].trim_start();
            }
        }
    }
    title
}

impl Project<'_> {
    fn title(&self, title: &str, draft: bool) -> String {
        let prefix = match self.service() {
            GitLab if draft => "Draft: ",
            Codeberg if draft => "WIP: ",
            _ => "",
        };
        format!("{prefix}{title}")
    }

    fn patch(&self, number: u64, update: Value) -> Result<()> {
        let method = if self.service() == GitLab {
            Method::PUT
        } else {
            Method::PATCH
        };
        self.send(method, &self.pull(number), update)?;
        Ok(())
    }

    fn ready(&self, id: &str, draft: bool) -> Result<()> {
        // The readiness plan re-reads before each action. Do not reopen a
        // closed request if the branch advanced between those calls.
        let (number, head) = id
            .split_once(':')
            .ok_or_else(|| self.error("Missing request head."))?;
        let number = number
            .parse::<u64>()
            .map_err(|_| self.error("Invalid request number."))?;
        let (pr, _) = self.detail(number)?;
        if pr.state != PrState::Open || pr.head_commit != head {
            return Err(self.error("Request changed. Refresh before changing its draft state."));
        }
        if pr.is_draft == draft {
            return Ok(());
        }
        if self.service() == CursorOrigin {
            self.patch(number, json!({"draft":draft}))
        } else {
            self.patch(number, json!({"title":self.title(&pr.title,draft)}))
        }
    }

    fn discussion(&self, n: u64) -> String {
        match self.service() {
            GitLab => format!("/merge_requests/{n}/notes"),
            Codeberg => format!("/issues/{n}/comments"),
            CursorOrigin => format!("/pulls/{n}/comments"),
            GitHub => unreachable!(),
        }
    }

    fn owns_comment(&self, item: &Value) -> Result<bool> {
        let author = match self.service() {
            GitLab => &item["author"],
            Codeberg => &item["user"],
            CursorOrigin => return Ok(true),
            GitHub => unreachable!(),
        };
        let Some(author) = positive(&author["id"]) else {
            return Ok(false);
        };
        // Stack markers are public. A takeover can leave another
        // publisher's marker in the thread. Check the token's own ID.
        if self.connection.account_id.get().is_none() {
            self.connection.viewer()?;
        }
        let id = self
            .connection
            .account_id
            .get()
            .ok_or_else(|| self.error("Could not verify the author of a stack comment."))?;
        Ok(author == *id)
    }

    fn comment_id(&self, number: u64, item: &Value, body: String) -> Result<ExistingComment> {
        // Cursor IDs are opaque strings and GitLab note IDs need the MR
        // number. The shared planner only needs a transaction-local handle.
        let id = text(&item["id"])
            .or_else(|| positive(&item["id"]).map(|n| n.to_string()))
            .filter(|id| !matches!(id.as_str(), "." | "..") && id.len() <= 256)
            .ok_or_else(|| self.error("Invalid comment identifier."))?;
        let id = encode(&id);
        let endpoint = match self.service() {
            GitLab => format!("{}/{id}", self.discussion(number)),
            Codeberg => format!("/issues/comments/{id}"),
            CursorOrigin => format!("/pulls/comments/{id}"),
            GitHub => unreachable!(),
        };
        let mut entries = self.comments.lock().unwrap();
        let id = entries.len() as u64;
        entries.push(Comment {
            endpoint,
            body: body.clone(),
        });
        Ok(ExistingComment { id, body })
    }

    fn no_links(&self) -> ForgeError {
        self.error("Native GitHub stack links are unavailable. Publish dependent requests instead.")
    }
}

impl StackCommentSource for Project<'_> {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>> {
        let mut answer = None;
        let mut find = |rows: &[Value]| {
            for item in rows {
                let Some(body) = text(&item["body"]) else {
                    continue;
                };
                if !is_stack_comment(&body) || parse_stack_data(&body).is_none() {
                    continue;
                }
                if item["system"] == true || item["canEdit"] == false || !self.owns_comment(item)? {
                    continue;
                }
                answer = Some(self.comment_id(number, item, body)?);
                return Ok(true);
            }
            Ok(false)
        };
        let path = self.discussion(number);
        if self.service() == Codeberg {
            // Forgejo returns all comments on one issue. It ignores page
            // and limit, even when there are more than 50 comments.
            let data = self.get(&path)?;
            find(
                data.as_array()
                    .ok_or_else(|| self.error("Expected a list of comments."))?,
            )?;
        } else {
            self.pages(&path, "comments", find)?;
        }
        Ok(answer)
    }
}

impl SubmitForge for Project<'_> {
    fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PrSummary> {
        self.ensure_writable_origin()?;
        let title = self.title(title, draft);
        let mut input = if self.service() == GitLab {
            json!({"source_branch":head,"target_branch":base,"title":title,"description":body})
        } else {
            json!({"head":head,"base":base,"title":title,"body":body})
        };
        if self.service() == CursorOrigin {
            input["draft"] = draft.into();
        }
        let data = self.send(Method::POST, self.route(), input)?;
        let pr = self.parse(&data)?;
        if pr.state != PrState::Open
            || pr.head_branch != head
            || pr.base_branch != base
            || !self.own(&pr)
        {
            return Err(self.error(
                "The new request did not confirm the expected branches. Refresh before continuing.",
            ));
        }
        Ok(pr)
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<()> {
        let body = if self.service() == GitLab {
            json!({"target_branch":base})
        } else {
            json!({"base":base})
        };
        self.patch(number, body)
    }

    fn update_pr_text(&self, number: u64, title: Option<&str>, body: &str) -> Result<()> {
        let mut update = if self.service() == GitLab {
            json!({"description":body})
        } else {
            json!({"body":body})
        };
        if let Some(title) = title {
            let pr = self.detail(number)?.0;
            if pr.state != PrState::Open {
                return Err(self.error("The request closed during publishing."));
            }
            update["title"] = self.title(title, pr.is_draft).into();
        }
        self.patch(number, update)
    }
    fn create_comment(&self, number: u64, body: &str) -> Result<()> {
        self.send(Method::POST, &self.discussion(number), json!({"body":body}))?;
        Ok(())
    }
    fn update_comment(&self, id: u64, body: &str) -> Result<()> {
        let item = self
            .comments
            .lock()
            .unwrap()
            .get(id as usize)
            .cloned()
            .ok_or_else(|| self.error("Refresh the stack comments."))?;
        if item.body == body {
            return Ok(());
        }
        let method = if self.service() == GitLab {
            Method::PUT
        } else {
            Method::PATCH
        };
        self.send(method, &item.endpoint, json!({"body":body}))?;
        Ok(())
    }
    fn create_stack(&self, _: &[u64]) -> Result<u64> {
        Err(self.no_links())
    }
    fn add_to_stack(&self, _: u64, _: &[u64]) -> Result<()> {
        Err(self.no_links())
    }
    fn unstack(&self, _: u64) -> Result<Vec<u64>> {
        Err(self.no_links())
    }
}

impl ReadinessForge for Project<'_> {
    fn pr_draft_state(&self, number: u64) -> Result<PrDraftState> {
        let (pr, _) = self.detail(number)?;
        Ok(PrDraftState {
            node_id: format!("{number}:{}", pr.head_commit),
            open: pr.state == PrState::Open,
            is_draft: pr.is_draft,
        })
    }
    fn mark_ready(&self, id: &str) -> Result<()> {
        self.ready(id, false)
    }
    fn convert_to_draft(&self, id: &str) -> Result<()> {
        self.ready(id, true)
    }
}

impl ShipForge for Project<'_> {
    fn service_name(&self) -> &'static str {
        self.service().name()
    }
    fn update_pr_base(&self, n: u64, base: &str) -> Result<()> {
        SubmitForge::update_pr_base(self, n, base)
    }
    fn unstack(&self, _: u64) -> Result<Vec<u64>> {
        Err(self.no_links())
    }
    fn create_stack(&self, _: &[u64]) -> Result<u64> {
        Err(self.no_links())
    }
    fn await_merged(&self, numbers: &[u64]) -> Result<Vec<(u64, PrState)>> {
        for attempt in 0..4 {
            let states = numbers
                .iter()
                .map(|n| self.detail(*n).map(|(p, _)| (*n, p.state)))
                .collect::<Result<Vec<_>>>()?;
            if attempt == 3 || states.iter().all(|(_, state)| *state != PrState::Open) {
                return Ok(states);
            }
            std::thread::sleep(Duration::from_millis(800));
        }
        unreachable!()
    }
    fn branch_head(&self, name: &str) -> Result<String> {
        self.branch(name)
    }
}
