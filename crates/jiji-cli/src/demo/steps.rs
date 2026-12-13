use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use jiji_core::{
    RepoBackend,
    review::{Action, Actor, Edit, HUMAN, ReviewStore},
};
use jiji_forge::{
    AutoLandPhase, AutoLandPrs, AutoLandState, ChecksRollup, SubmitHead, SubmitOptions,
    WorkflowRepo,
};

use super::DemoReport;
use super::workspace::{BASE, TOP, Workspace};
use crate::{Error, Result};

fn context(step: &str) -> impl FnOnce(Error) -> Error + '_ {
    move |e| Error::new("demo_failed", format!("{step}. {}", e.message))
}

fn ensure(ok: bool, reason: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::new("demo_failed", reason))
    }
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

fn split(ws: &Workspace, report: &mut DemoReport) -> Result<(String, String)> {
    let b = &ws.backend;
    let root = ws.path();
    let store = ReviewStore::new(ws.demo.data_dir());
    let doc = b
        .review_reader(root, "@")?
        .review_document(&AtomicBool::new(false))?
        .expect("an uncancelled read");
    let status = store.status(&doc)?;
    let edits = [("README.md", None), ("schedule.js", Some(1))]
        .into_iter()
        .enumerate()
        .map(|(offset, (path, hunk))| Edit {
            actor: Actor::Human,
            commit_id: status.commit_id.clone(),
            version: status.version + offset as u64,
            action: Action::Mark {
                path: path.into(),
                hunk,
                reviewed: true,
            },
        });
    let status = store.edit_many(b, "@", &doc, edits, false)?;
    let selection = status.selection(HUMAN, true);
    store.with_version(&doc, status.version, || {
        b.split_change(
            root,
            &status.commit_id,
            &selection,
            "Run trams through midnight",
        )
    })?;
    let snap = b.open(root)?;
    let upper = snap.working_copy;
    let lower = snap
        .nodes
        .iter()
        .find(|n| n.id == upper)
        .and_then(|n| n.parents.first())
        .ok_or_else(|| Error::new("demo_failed", "Expected two changes after splitting."))?
        .clone();
    b.describe(root, &upper, "Pad single-digit minutes")?;
    b.new_change(root, &upper)?;
    report.add("Split a mixed change",
        "The last tram runs later and times need leading zeros. Mark the hours in the README and the first hunk in schedule.js as reviewed. Split those into their own change.",
        vec![format!("{lower}   Run trams through midnight"),format!("{upper}   Pad single-digit minutes")]);
    Ok((lower, upper))
}

fn amend(ws: &Workspace, lower: &str, upper: &str) -> Result<()> {
    let root = ws.path();
    let path = root.join("schedule.test.js");
    ws.backend.edit_change(root, lower)?;
    let tests = std::fs::read_to_string(&path)?;
    std::fs::write(
        &path,
        tests.replace(
            "assert.equal(nextDeparture(1440), null);",
            "assert.equal(nextDeparture(1440), 1440);\nassert.equal(nextDeparture(1441), null);",
        ),
    )?;
    ws.backend.refresh(root)?;
    ws.backend.new_change(root, upper)?;
    ws.publish(
        SubmitHead::Bookmark { name: TOP.into() },
        SubmitOptions::default(),
    )
}

pub(super) fn walk() -> Result<DemoReport> {
    let mut report = DemoReport::default();
    let ws = Workspace::new().map_err(context("Setting up Metro"))?;
    let origin = &ws.origin;
    let start = origin.head("main")?;
    let (lower, upper) = split(&ws, &mut report).map_err(context("Splitting the change"))?;
    ws.publish(
        SubmitHead::Change {
            change: upper.clone(),
        },
        SubmitOptions {
            per_change: true,
            branch_names: BTreeMap::from([
                (lower.clone(), BASE.into()),
                (upper.clone(), TOP.into()),
            ]),
            ..Default::default()
        },
    )
    .map_err(context("Publishing two requests"))?;
    let one = origin.get(1)?;
    let two = origin.get(2)?;
    let base = origin.read(&one.head_commit, "schedule.js")?;
    ensure(
        one.head_branch == BASE
            && one.base_branch == "main"
            && two.head_branch == TOP
            && two.base_branch == BASE
            && base.contains("24 * 60")
            && !base.contains("padStart")
            && origin
                .read(&two.head_commit, "schedule.js")?
                .contains("padStart"),
        "The two published requests did not match the split.",
    )?;
    report.add("Publish a stack",
        "Choose one request per change. Jiji creates both bookmarks in one operation, pushes both branches and opens two linked pull requests. The second shows only the formatting change.",
        [&one,&two].map(|p|format!("#{}   {} → {}    {}",p.number,p.head_branch,p.base_branch,short(&p.head_commit))).into());

    let (waiting, why) = ws
        .poll(AutoLandState::queued(TOP, ws.repo.clone()))
        .map_err(context("Checking the stack"))?;
    ensure(
        one.checks == ChecksRollup::Failing
            && waiting.merged.is_empty()
            && waiting.rounds == 0
            && origin.head("main")? == start
            && !why.is_empty(),
        "Expected auto-land to wait for the failing check.",
    )?;
    report.checkpoints.push("blocked".into());
    report.add("Catch a failing check",
        "Queue auto-land on the top request. The old test still expects no tram at midnight. The watcher stops here for the walkthrough and saves its progress.",
        vec![why[0].clone(),format!("main   {}   unchanged",short(&start))]);

    amend(&ws, &lower, &upper).map_err(context("Updating the requests"))?;
    let first = origin.get(1)?;
    let second = origin.get(2)?;
    ensure(
        first.checks == ChecksRollup::Passing
            && second.checks == ChecksRollup::Passing
            && first.head_commit != one.head_commit
            && second.head_commit != two.head_commit
            && origin.open_prs()?.by_branch.len() == 2,
        "Expected two updated requests with passing checks.",
    )?;
    report.add("Fix the lower change",
        "Edit the first change to test the new last departure. jj rebases the formatting change on top. Publish again to update the same two requests.",
        [&first,&second].map(|p|format!("#{}   {}   {}   checks passing",p.number,p.head_branch,short(&p.head_commit))).into());

    let (progress, reasons) = ws
        .poll(AutoLandState::resumed(waiting))
        .map_err(context("Landing the first request"))?;
    let middle = origin.head("main")?;
    let rebased = origin.get(2)?;
    ensure(
        progress.merged.len() == 1
            && progress.merged[0].number == 1
            && origin.get(1)?.merge_commit.as_ref() == Some(&middle)
            && rebased.base_branch == "main"
            && rebased.head_commit != second.head_commit,
        &format!(
            "Expected one verified merge and a rebased second request. {}",
            reasons.join(" ")
        ),
    )?;
    report.checkpoints.push("restacked".into());
    report.add("Land the first request",
        "Resume the saved job. Jiji verifies the squash commit on main, rebases the next change, pushes it and retargets the second request. Save the job again before checking the new head.",
        vec![format!("#1   landed on main    {}",short(&middle)),format!("#2   {} → main    {}",rebased.head_branch,short(&rebased.head_commit))]);

    let (done, _) = ws
        .poll(AutoLandState::resumed(progress))
        .map_err(context("Landing the second request"))?;
    let finish = origin.head("main")?;
    let schedule = origin.read(&finish, "schedule.js")?;
    ensure(
        done.phase == AutoLandPhase::Done
            && done.merged.iter().map(|m| m.number).eq([1, 2])
            && origin.get(2)?.merge_commit.as_ref() == Some(&finish)
            && schedule.contains("24 * 60")
            && schedule.contains("padStart")
            && origin.open_prs()?.by_branch.is_empty(),
        "Expected both changes on main in order.",
    )?;
    report.checkpoints.push("done".into());
    report.add("Verify the result",
        "Resume once more. With the new checks passing, Jiji lands the second request and verifies it on main. Both changes are present. Jiji removes the temporary repositories when the walkthrough finishes.",
        vec![format!("main   {} → {} → {}",short(&start),short(&middle),short(&finish)),
        format!("{} verified merges   ·   {} rounds   ·   0 open requests",done.merged.len(),done.rounds)]);
    report.commits = vec![start, middle, finish];
    report.operations = ws
        .read_snapshot()?
        .operations
        .into_iter()
        .map(|o| o.description)
        .filter(|s| !s.is_empty())
        .collect();
    Ok(report)
}
