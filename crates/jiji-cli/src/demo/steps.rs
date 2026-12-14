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

use super::{DemoChange, DemoReport, DemoState};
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

const HOURS: &str = "Run trams through midnight";
const FORMAT: &str = "Pad single-digit minutes";

fn local(ws: &Workspace, id: &str, title: &str) -> Result<DemoChange> {
    let commit = ws.backend.review_reader(ws.path(), id)?.commit_id();
    Ok(DemoChange {
        title: title.into(),
        number: None,
        state: DemoState::Local,
        diff: ws.backend.change_diff(ws.path(), &commit)?,
    })
}

/// Read the pushed heads before each rewrite. After a verified landing,
/// show the actual squash commit on main, including its new parent.
fn published(ws: &Workspace) -> Result<[DemoChange; 2]> {
    let capture = |number| -> Result<DemoChange> {
        let pr = ws.origin.get(number)?;
        let (commit, state) = match (&pr.merge_commit, pr.checks) {
            (Some(landed), _) => (landed, DemoState::Landed),
            (None, ChecksRollup::Passing) => (&pr.head_commit, DemoState::Passing),
            (None, ChecksRollup::Failing) => (&pr.head_commit, DemoState::Failing),
            _ => return Err(Error::new("demo_failed", "Missing Metro check result.")),
        };
        Ok(DemoChange {
            title: pr.title,
            number: Some(pr.number),
            state,
            diff: ws.backend.change_diff(ws.path(), commit)?,
        })
    };
    Ok([capture(1)?, capture(2)?])
}

fn split(ws: &Workspace) -> Result<(DemoReport, String, String)> {
    let b = &ws.backend;
    let root = ws.path();
    let store = ReviewStore::new(ws.demo.data_dir());
    let doc = b
        .review_reader(root, "@")?
        .review_document(&AtomicBool::new(false))?
        .expect("an uncancelled read");
    let status = store.status(&doc)?;
    let mut report = DemoReport {
        original: b.change_diff(root, &status.commit_id)?,
        steps: Vec::new(),
        checkpoints: Vec::new(),
        commits: Vec::new(),
        operations: Vec::new(),
    };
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
        b.split_change(root, &status.commit_id, &selection, HOURS)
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
    b.describe(root, &upper, FORMAT)?;
    b.new_change(root, &upper)?;
    report.add(
        "Split a mixed change",
        "Two edits shared schedule.js. Jiji split the reviewed hours and README into the \
         lower change. The formatting fix stayed on top.",
        vec![format!("{lower}   {HOURS}"), format!("{upper}   {FORMAT}")],
        [local(ws, &lower, HOURS)?, local(ws, &upper, FORMAT)?],
    );
    Ok((report, lower, upper))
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
    let ws = Workspace::new().map_err(context("Setting up Metro"))?;
    let origin = &ws.origin;
    let start = origin.head("main")?;
    let (mut report, lower, upper) = split(&ws).map_err(context("Splitting the change"))?;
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
    report.add(
        "Publish a stack",
        "With one request per change, Jiji creates both bookmarks at once and pushes the \
         branches. Request #2 targets #1, so its diff shows only the formatting change.",
        [&one, &two]
            .map(|p| {
                format!(
                    "#{}   {} → {}    {}",
                    p.number,
                    p.head_branch,
                    p.base_branch,
                    short(&p.head_commit)
                )
            })
            .into(),
        published(&ws)?,
    );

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
    let tests = origin.read(&one.head_commit, "schedule.test.js")?;
    let assertion = tests
        .lines()
        .find(|line| line.contains("nextDeparture(1440)"))
        .ok_or_else(|| Error::new("demo_failed", "Missing the midnight check."))?;
    report.checkpoints.push("blocked".into());
    report.add(
        "Catch a failing check",
        "Auto-land starts at the bottom. The old test still expects no tram at midnight. The \
         watcher saves its progress and leaves main alone.",
        vec![
            format!("{}    schedule.test.js    {assertion}", why[0]),
            format!("main   {}   unchanged", short(&start)),
        ],
        published(&ws)?,
    );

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
    report.add(
        "Fix the lower change",
        "Fix the test in #1 and jj rebases #2. Publishing again updates both requests. \
         Their numbers stay the same and their commit IDs change.",
        [&first, &second]
            .map(|p| {
                format!(
                    "#{}   {}   {}   checks passing",
                    p.number,
                    p.head_branch,
                    short(&p.head_commit)
                )
            })
            .into(),
        published(&ws)?,
    );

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
    report.add(
        "Land the first request",
        "Jiji resumes, verifies the first squash on main and rebases #2 onto it. The watcher \
         checks the new head after Jiji pushes it and changes the base.",
        vec![
            format!("#1   landed on main    {}", short(&middle)),
            format!(
                "#2   {} → main    {}",
                rebased.head_branch,
                short(&rebased.head_commit)
            ),
        ],
        published(&ws)?,
    );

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
    report.add(
        "Verify the result",
        "The new checks passed. Jiji resumed, landed #2 and verified both commits on main. The \
         temporary repositories are gone. These are the two final diffs.",
        vec![
            format!(
                "main   {} → {} → {}",
                short(&start),
                short(&middle),
                short(&finish)
            ),
            format!(
                "{} verified merges   ·   {} rounds   ·   0 open requests",
                done.merged.len(),
                done.rounds
            ),
        ],
        published(&ws)?,
    );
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
