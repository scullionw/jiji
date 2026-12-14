//! Review badges are advisory. The live merge policy still comes from the
//! service, and a positive badge can never override a blocking decision.
use super::*;
use std::collections::HashMap;

impl Project<'_> {
    pub(super) fn review_decision(&self, pr: &PrSummary) -> Result<ReviewDecision> {
        if pr.state != PrState::Open || pr.review != ReviewDecision::None {
            return Ok(pr.review);
        }
        match self.service() {
            GitLab => {
                let data = self.get(&format!("{}/approvals", self.pull(pr.number)))?;
                if positive(&data["iid"]) != Some(pr.number)
                    || data["sha"]
                        .as_str()
                        .is_some_and(|sha| sha != pr.head_commit)
                {
                    return Err(self.error("Approvals belong to another request or revision."));
                }
                // approved=true also covers projects with zero required reviews.
                Ok(if positive(&data["approvals_left"]).is_some() {
                    ReviewDecision::ReviewRequired
                } else if data["approved"] != false
                    && data["approved_by"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|row| positive(&row["user"]["id"]).is_some())
                    })
                {
                    ReviewDecision::Approved
                } else {
                    ReviewDecision::None
                })
            }
            Codeberg => self.forgejo_reviews(pr),
            CursorOrigin => Ok(pr.review),
            GitHub => unreachable!(),
        }
    }

    fn forgejo_reviews(&self, pr: &PrSummary) -> Result<ReviewDecision> {
        // One effective vote per reviewer. A later dismissal must not
        // resurrect an earlier approval, even across page boundaries.
        let mut votes = HashMap::new();
        self.pages(
            &format!("{}/reviews", self.pull(pr.number)),
            "reviews",
            |rows| {
                for row in rows {
                    let mut decision = match row["state"].as_str() {
                        Some("APPROVED") => ReviewDecision::Approved,
                        Some("REQUEST_CHANGES") => ReviewDecision::ChangesRequested,
                        _ => continue,
                    };
                    let Some(user) = positive(&row["user"]["id"]) else {
                        continue;
                    };
                    let id =
                        positive(&row["id"]).ok_or_else(|| self.error("Missing review ID."))?;
                    if row["dismissed"] == true
                        || row["stale"] == true
                        || (decision == ReviewDecision::Approved
                            && row["commit_id"] != pr.head_commit)
                    {
                        decision = ReviewDecision::None;
                    }
                    let latest = votes.entry(user).or_insert((id, decision));
                    if id > latest.0 {
                        *latest = (id, decision);
                    }
                }
                Ok(false)
            },
        )?;
        let mut result = ReviewDecision::None;
        for (_, decision) in votes.into_values() {
            if decision == ReviewDecision::ChangesRequested {
                return Ok(decision);
            }
            if decision == ReviewDecision::Approved {
                result = decision;
            }
        }
        Ok(result)
    }
}
