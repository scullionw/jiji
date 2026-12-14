use super::*;
use crate::test_support::{bookmark, forge_repo, node, pr_state, snapshot};
use crate::pr::StackSeat;
use crate::reconcile::{extract_managed_body, fingerprint, stored_body_fp, wrap_managed_body};
use jiji_core::snapshot::{ConflictItem, NodeKind};
use std::cell::RefCell;
use std::collections::HashMap;

/// Planning against a forge with no stack comments anywhere.
struct NoComments;

impl StackCommentSource for NoComments {
    fn stack_comment(&self, _number: u64) -> Result<Option<ExistingComment>, ForgeError> {
        Ok(None)
    }
}

/// Planning against known existing comments, keyed by PR number.
struct StubComments(HashMap<u64, ExistingComment>);

impl StackCommentSource for StubComments {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>, ForgeError> {
        Ok(self.0.get(&number).cloned())
    }
}

fn open_pr(number: u64, head: &str, base: &str) -> PrSummary {
    PrSummary {
        head_commit: "feedface".into(),
        ..crate::test_support::open_pr(number, head, base)
    }
}

/// A PR whose title and body already read exactly as Jiji would write
/// them for the given commit text — the in-sync state.
fn text_pr(number: u64, head: &str, base: &str, title: &str, commit_body: &str) -> PrSummary {
    PrSummary {
        title: title.into(),
        body: Some(wrap_managed_body(commit_body, title)),
        ..open_pr(number, head, base)
    }
}

/// The classic head form; most tests publish through a bookmark.
fn by_bookmark(name: &str) -> SubmitHead {
    SubmitHead::Bookmark { name: name.into() }
}

/// The derived-name head form: publish the stack under a change.
fn by_change(change: &str) -> SubmitHead {
    SubmitHead::Change { change: change.into() }
}

/// trunk ── a1(auth) ── a2 ── b1(profile): two segments, the upper one
/// two changes deep.
fn stack_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars\n\nWith uploads.", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &[]),
            node(
                "a1",
                "auth: login flow\n\nThe form.\n\nCo-authored-by: X <x@e.c>",
                NodeKind::Mutable,
                &["m"],
                &["auth"],
            ),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::LocalOnly, false),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    )
}

#[test]
fn publishing_on_their_branch_never_resubmits_it() {
    let mut snap = stack_snapshot();
    crate::test_support::on_their_branch(&mut snap);
    let publish = |snap: &RepoSnapshot, prs| {
        plan_submit(
            snap,
            &pr_state(prs, false),
            &forge_repo(),
            &by_bookmark("profile"),
            &NoComments,
            None,
            &SubmitOptions::default(),
        )
    };
    let mut theirs = open_pr(2, "kim/doc", "main");
    let plan = publish(&snap, vec![theirs.clone()]).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(plan.base_branch, "kim/doc");
    assert_eq!(
        plan.segments
            .iter()
            .map(|s| s.base.as_str())
            .collect::<Vec<_>>(),
        ["kim/doc", "auth"]
    );
    assert!(plan.actions.iter().any(|a| matches!(a, SubmitAction::CreatePr { bookmark, base, .. } if bookmark == "auth" && base == "kim/doc")));
    assert_eq!(
        plan.actions
            .iter()
            .filter_map(|a| match a {
                SubmitAction::Push { bookmark, .. } => Some(bookmark.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["auth", "profile"]
    );
    theirs.head_commit = "ba5e".into();
    assert!(publish(&snap, vec![theirs]).unwrap().blockers[0].contains("moved"));

    let mut other = snap.bookmarks.last().unwrap().clone();
    other.name = "alias".into();
    snap.nodes
        .last_mut()
        .unwrap()
        .remote_bookmarks
        .push("alias@origin".into());
    snap.bookmarks.push(other);
    assert!(publish(&snap, vec![])
        .unwrap_err()
        .to_string()
        .contains("Several branches"));
    let plan = publish(&snap, vec![open_pr(3, "auth", "kim/doc")]).unwrap();
    assert_eq!(plan.base_branch, "kim/doc");
    assert!(!plan
        .actions
        .iter()
        .any(|a| matches!(a, SubmitAction::RetargetPr { number: 3, .. })));
    for b in snap.bookmarks.iter_mut().filter(|b| !b.is_local) {
        b.is_merged = true;
    }
    assert_eq!(publish(&snap, vec![]).unwrap().base_branch, "main");
}

#[test]
fn plans_pushes_creations_retargets_text_and_comments_in_order() {
    let mut snap = stack_snapshot();
    // `auth` segments at a2 (its bookmark target), profile above it.
    snap.bookmarks[1].target = "a2".into();
    snap.nodes[1].bookmarks = vec!["auth".into()];
    snap.nodes[2].bookmarks = vec![];
    // profile already has a PR, parked on the wrong base, with a title
    // Jiji never wrote and an empty body.
    let prs = pr_state(vec![open_pr(7, "profile", "main")], false);

    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(plan.base_branch, "main");
    assert_eq!(plan.remote, "origin");
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);

    let segs: Vec<(&str, &str, usize)> = plan
        .segments
        .iter()
        .map(|s| (s.bookmark.as_str(), s.base.as_str(), s.change_ids.len()))
        .collect();
    assert_eq!(segs, vec![("auth", "main", 2), ("profile", "auth", 1)]);
    assert_eq!(plan.segments[0].change_ids, vec!["a1", "a2"], "bottom-first");
    assert_eq!(plan.segments[0].title, "auth: login flow");
    assert_eq!(plan.segments[1].pr.as_ref().unwrap().number, 7);

    assert_eq!(plan.actions.len(), 7, "{:?}", plan.actions);
    assert_eq!(
        plan.actions[..4].to_vec(),
        vec![
            SubmitAction::Push { bookmark: "auth".into(), create: true },
            SubmitAction::Push { bookmark: "profile".into(), create: false },
            SubmitAction::CreatePr {
                bookmark: "auth".into(),
                base: "main".into(),
                title: "auth: login flow".into(),
                // The prose survives, the trailer block drops, and the
                // body is born sentinel-wrapped and fingerprinted.
                body: wrap_managed_body("The form.", "auth: login flow"),
                draft: false,
            },
            SubmitAction::RetargetPr {
                number: 7,
                bookmark: "profile".into(),
                from_base: "main".into(),
                to_base: "auth".into(),
            },
        ]
    );
    // #7's empty body fills in from the commit; the hand-written title
    // is not claimed (no title fingerprint), only warned about.
    let SubmitAction::UpdatePrText { number, title, body, seed, .. } = &plan.actions[4]
    else {
        panic!("expected UpdatePrText, got {:?}", plan.actions[4]);
    };
    assert_eq!(*number, 7);
    assert_eq!(*title, None);
    assert!(!seed);
    assert_eq!(extract_managed_body(body), Some("With uploads."));
    assert_eq!(stored_body_fp(body), Some(fingerprint("With uploads.").as_str()));
    assert!(
        plan.warnings.iter().any(|w| w.contains("PR 7") && w.contains("title")),
        "{:?}",
        plan.warnings
    );
    // A creation is pending, so every live PR syncs its stack comment;
    // the created PR's number is unknowable until execution.
    assert_eq!(
        plan.actions[5..].to_vec(),
        vec![
            SubmitAction::SyncStackComment {
                bookmark: "auth".into(),
                number: None,
                create: true,
            },
            SubmitAction::SyncStackComment {
                bookmark: "profile".into(),
                number: Some(7),
                create: true,
            },
        ]
    );
    let preview = plan.stack_comment_preview.as_deref().expect("preview renders");
    assert!(preview.contains("1. `auth`"), "created PRs render plain: {preview}");
    assert!(preview.contains("[`profile`]"), "existing PRs link: {preview}");
}

#[test]
fn new_pr_bodies_fold_in_the_repo_template() {
    let snap = stack_snapshot();
    let prs = pr_state(vec![], false);
    let template = PrTemplate {
        path: ".github/PULL_REQUEST_TEMPLATE.md".into(),
        text: "## Checklist\n- [ ] tests\n".into(),
    };

    let plan = plan_submit(
        &snap,
        &prs,
        &forge_repo(),
        &by_bookmark("profile"),
        &NoComments,
        Some(&template),
        &SubmitOptions::default(),
    )
    .unwrap();
    assert_eq!(
        plan.pr_template_path.as_deref(),
        Some(".github/PULL_REQUEST_TEMPLATE.md")
    );
    let bodies: Vec<&str> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            SubmitAction::CreatePr { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies.len(), 2);
    for body in bodies {
        // Managed description first, template below as user-space text.
        assert!(body.starts_with(crate::reconcile::DESCRIPTION_START), "{body}");
        assert!(body.ends_with("## Checklist\n- [ ] tests"), "{body}");
    }
}

#[test]
fn update_only_plans_leave_the_template_out() {
    // Both PRs exist with the right bases: the plan only pushes, so
    // existing descriptions are never templated and the panel note
    // would be noise.
    let mut snap = stack_snapshot();
    snap.bookmarks[1].target = "a2".into();
    snap.nodes[1].bookmarks = vec!["auth".into()];
    snap.nodes[2].bookmarks = vec![];
    let prs = pr_state(
        vec![
            text_pr(6, "auth", "main", "auth: login flow", "The form."),
            text_pr(7, "profile", "auth", "profile: avatars", "With uploads."),
        ],
        false,
    );
    let template = PrTemplate { path: "PULL_REQUEST_TEMPLATE.md".into(), text: "T".into() };
    let plan = plan_submit(
        &snap,
        &prs,
        &forge_repo(),
        &by_bookmark("profile"),
        &NoComments,
        Some(&template),
        &SubmitOptions::default(),
    )
    .unwrap();
    assert!(
        plan.actions.iter().all(|a| !matches!(a, SubmitAction::CreatePr { .. })),
        "{:?}",
        plan.actions
    );
    assert_eq!(plan.pr_template_path, None);
}

/// The fully-synced fixture: bookmarks synced, PR bases right, PR text
/// exactly as Jiji writes it, and both stack comments current.
fn consistent_stack() -> (RepoSnapshot, RepoPrState, StubComments) {
    let mut snap = stack_snapshot();
    snap.bookmarks[1].sync = SyncState::Synced;
    snap.bookmarks[1].remote = Some("origin".into());
    snap.bookmarks[2].sync = SyncState::Synced;
    let prs = pr_state(
        vec![
            text_pr(6, "auth", "main", "auth: login flow", "The form."),
            // The upper PR's commit has no body: an empty body with no
            // markers is also in-sync (nothing to manage yet).
            PrSummary {
                title: "auth: sessions".into(),
                ..open_pr(7, "profile", "auth")
            },
        ],
        false,
    );
    let entries = vec![
        crate::comment::StackEntry {
            bookmark: "auth".into(),
            number: Some(6),
            url: Some("https://github.com/o/r/pull/6".into()),
        },
        crate::comment::StackEntry {
            bookmark: "profile".into(),
            number: Some(7),
            url: Some("https://github.com/o/r/pull/7".into()),
        },
    ];
    let comments = StubComments(HashMap::from([
        (
            6,
            ExistingComment {
                id: 60,
                body: render_stack_comment(&entries, &[], Some("auth")),
            },
        ),
        (
            7,
            ExistingComment {
                id: 70,
                body: render_stack_comment(&entries, &[], Some("profile")),
            },
        ),
    ]));
    (snap, prs, comments)
}

#[test]
fn consistent_stacks_plan_nothing() {
    let (snap, prs, comments) = consistent_stack();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(plan.blockers.is_empty());
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert_eq!(plan.stack_comment_preview, None);
    assert_eq!(plan.segments.len(), 2);
}

#[test]
fn stale_pr_text_updates_and_hand_edits_are_respected() {
    // The auth commit's body moved since Jiji wrote #6.
    let (mut snap, prs, comments) = consistent_stack();
    snap.nodes[2].description =
        "auth: login flow\n\nThe form, now with validation.".into();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    let updates: Vec<_> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            SubmitAction::UpdatePrText { number, body, seed, title, .. } => {
                Some((*number, body.clone(), *seed, title.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 1, "{:?}", plan.actions);
    let (number, body, seed, title) = &updates[0];
    assert_eq!(*number, 6);
    assert!(!seed);
    assert_eq!(*title, None, "the title did not move");
    assert_eq!(
        extract_managed_body(body),
        Some("The form, now with validation.")
    );

    // The same drift on GitHub's side instead: the user rewrote the
    // managed section, the commit is unchanged — nothing plans.
    let (snap, mut prs, _) = consistent_stack();
    let hand_edited = wrap_managed_body("The form.", "auth: login flow")
        .replace("The form.", "My hand-written description.");
    prs.report.prs[0].body = Some(hand_edited.clone());
    prs.by_branch.get_mut("auth").unwrap().body = Some(hand_edited);
    let (_, _, comments) = consistent_stack();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

    // Both sides moved: no action, a warning that names the conflict.
    let (mut snap, mut prs, _) = consistent_stack();
    snap.nodes[2].description = "auth: login flow\n\nRewritten in the commit.".into();
    let hand_edited = wrap_managed_body("The form.", "auth: login flow")
        .replace("The form.", "Rewritten on GitHub.");
    prs.report.prs[0].body = Some(hand_edited.clone());
    prs.by_branch.get_mut("auth").unwrap().body = Some(hand_edited);
    let (_, _, comments) = consistent_stack();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    assert!(
        !plan.actions.iter().any(|a| matches!(a, SubmitAction::UpdatePrText { .. })),
        "{:?}",
        plan.actions
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("#6") && w.contains("both changed")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn titles_update_through_their_fingerprint() {
    // Jiji wrote #6's title; the commit's first line moved.
    let (mut snap, prs, comments) = consistent_stack();
    snap.nodes[2].description = "auth: login and signup flow\n\nThe form.".into();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    let update = plan
        .actions
        .iter()
        .find_map(|a| match a {
            SubmitAction::UpdatePrText { number: 6, title, body, seed, .. } => {
                Some((title.clone(), body.clone(), *seed))
            }
            _ => None,
        })
        .expect("the title update plans");
    assert_eq!(update.0.as_deref(), Some("auth: login and signup flow"));
    assert!(!update.2);
    // The managed body text is untouched by a title-only update.
    assert_eq!(extract_managed_body(&update.1), Some("The form."));
}

#[test]
fn identical_markerless_bodies_adopt_quietly() {
    // A PR created before fingerprinting: right text, no markers.
    let (snap, mut prs, comments) = consistent_stack();
    prs.report.prs[0].body = Some("The form.".into());
    prs.by_branch.get_mut("auth").unwrap().body = Some("The form.".into());
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    let seed = plan
        .actions
        .iter()
        .find_map(|a| match a {
            SubmitAction::UpdatePrText { number: 6, seed, body, .. } => {
                Some((*seed, body.clone()))
            }
            _ => None,
        })
        .expect("adoption plans a seed write");
    assert!(seed.0, "nothing visible changes");
    assert_eq!(extract_managed_body(&seed.1), Some("The form."));

    // A markerless body that reads differently is the user's: silence.
    let (snap, mut prs, comments) = consistent_stack();
    prs.report.prs[0].body = Some("A description someone wrote by hand.".into());
    prs.by_branch.get_mut("auth").unwrap().body =
        Some("A description someone wrote by hand.".into());
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn stack_comments_sync_only_when_stale() {
    // One comment drifted (say the user edited it): exactly one
    // update plans, aimed at that comment.
    let (snap, prs, mut comments) = consistent_stack();
    comments.0.get_mut(&7).unwrap().body = "someone touched this".into();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(
        plan.actions,
        vec![SubmitAction::SyncStackComment {
            bookmark: "profile".into(),
            number: Some(7),
            create: false,
        }]
    );
    assert!(plan.stack_comment_preview.is_some());

    // No comments exist yet on a two-PR stack: both get one.
    let (snap, prs, _) = consistent_stack();
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    let syncs: Vec<_> = plan
        .actions
        .iter()
        .filter(|a| matches!(a, SubmitAction::SyncStackComment { .. }))
        .collect();
    assert_eq!(syncs.len(), 2, "{:?}", plan.actions);
    assert!(matches!(
        *syncs[0],
        SubmitAction::SyncStackComment { number: Some(6), create: true, .. }
    ));

    // A single-PR stack never gets a first comment…
    let (mut snap, mut prs, _) = consistent_stack();
    snap.bookmarks.remove(1); // drop `auth`
    snap.nodes[2].bookmarks = vec![];
    prs.report.prs.remove(0);
    prs.by_branch.remove("auth");
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert!(
        !plan.actions.iter().any(|a| matches!(a, SubmitAction::SyncStackComment { .. })),
        "{:?}",
        plan.actions
    );

    // …but an existing one keeps updating as the stack shrinks: the
    // now-gone `auth` entry is inherited as a fossil.
    let entries = [crate::comment::StackEntry {
        bookmark: "profile".into(),
        number: Some(7),
        url: Some("https://github.com/o/r/pull/7".into()),
    }];
    let previous = render_stack_comment(
        &[
            crate::comment::StackEntry {
                bookmark: "auth".into(),
                number: Some(6),
                url: Some("https://github.com/o/r/pull/6".into()),
            },
            entries[0].clone(),
        ],
        &[],
        Some("profile"),
    );
    let comments = StubComments(HashMap::from([(
        7,
        ExistingComment { id: 70, body: previous },
    )]));
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();
    let syncs: Vec<_> = plan
        .actions
        .iter()
        .filter(|a| matches!(a, SubmitAction::SyncStackComment { .. }))
        .collect();
    assert_eq!(
        syncs,
        vec![&SubmitAction::SyncStackComment {
            bookmark: "profile".into(),
            number: Some(7),
            create: false,
        }]
    );
}

#[test]
fn unpresentable_changes_block_only_pushing_segments() {
    let mut snap = stack_snapshot();
    snap.nodes[1].description = String::new(); // a2, in auth's segment
    snap.nodes[0].has_conflict = true; // b1, profile's segment
    let prs = pr_state(vec![], false);
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(plan.blockers.len(), 2, "{:?}", plan.blockers);
    assert!(plan.blockers[0].contains("no description"), "{:?}", plan.blockers);
    assert!(plan.blockers[1].contains("has conflicts"), "{:?}", plan.blockers);

    // The same problems under an already-synced bookmark are already
    // on the remote — nothing new pushes, so nothing blocks.
    let mut synced = stack_snapshot();
    synced.nodes[2].description = String::new(); // a1 under synced auth
    synced.bookmarks[1].sync = SyncState::Synced;
    synced.bookmarks[1].remote = Some("origin".into());
    synced.bookmarks[2].sync = SyncState::Synced;
    let plan = plan_submit(&synced, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
}

/// Someone else's open pull request: `head` into `base`, by
/// `author`, with `commit` as its head on GitHub.
fn their_pr(number: u64, head: &str, base: &str, author: &str, commit: &str) -> PrSummary {
    PrSummary {
        author: Some(author.into()),
        head_commit: commit.into(),
        ..open_pr(number, head, base)
    }
}

fn plan_through(snap: &RepoSnapshot, prs: &RepoPrState, head: &str, stack: StackLink) -> SubmitPlan {
    plan_submit(
        snap,
        prs,
        &forge_repo(),
        &by_bookmark(head),
        &NoComments,
        None,
        &SubmitOptions {
            stack,
            draft: false,
            ..Default::default()
        },
    )
    .unwrap()
}

/// main(m) ── a1 (auth) ── b1 (profile, @), with #9 by someone else
/// on profile and #10, theirs too, on top of #9. `profile` reads
/// `sync` against its remote.
fn pair_with_others(sync: SyncState) -> (RepoSnapshot, RepoPrState) {
    let snap = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", sync, false),
        ],
    );
    // Each of the stack's own pull requests has, on GitHub, the
    // commit its bookmark was last pushed at.
    let pushed_at = |pr: PrSummary, commit: &str| PrSummary {
        head_commit: commit.into(),
        ..pr
    };
    let prs = pr_state(
        vec![
            pushed_at(text_pr(1, "auth", "main", "auth: login", ""), "ca1"),
            pushed_at(
                text_pr(7, "profile", "auth", "profile: avatars", ""),
                if sync == SyncState::Synced { "cb1" } else { "0ldb1" },
            ),
            their_pr(9, "their-top", "profile", "kim", "c0ffee09"),
            their_pr(10, "their-next", "their-top", "kim", "c0ffee10"),
        ],
        false,
    );
    (snap, prs)
}

/// A publish never pushes someone else's branch. When its push
/// replaces commits under their pull request, the plan says so by
/// number and author before anything runs; a push that only adds
/// commits on top of the branch disturbs nothing and says nothing.
#[test]
fn replacing_commits_under_someone_elses_pull_request_is_said_before_it_runs() {
    let about = |plan: &SubmitPlan| -> Vec<String> {
        plan.warnings.iter().filter(|w| w.contains("someone else's")).cloned().collect()
    };
    let (snap, prs) = pair_with_others(SyncState::Diverged);
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        about(&plan),
        [
            "#9 by @kim (\u{201c}their-top\u{201d}) is someone else's pull request on \
             \u{201c}profile\u{201d}, and this push replaces commits under it: it shows the \
             replaced commits as its own until its branch is rebased. Nothing here \
             pushes to \u{201c}their-top\u{201d}: rebasing it is its author's to do",
            // The one on top of theirs rests on the same branch.
            "#10 by @kim (\u{201c}their-next\u{201d}) is someone else's pull request on \
             \u{201c}profile\u{201d}, and this push replaces commits under it: it shows the \
             replaced commits as its own until its branch is rebased. Nothing here \
             pushes to \u{201c}their-next\u{201d}: rebasing it is its author's to do",
        ]
    );
    // Theirs are never pushed, retargeted, described or commented on.
    for action in &plan.actions {
        let touched = match action {
            SubmitAction::Push { bookmark, .. } | SubmitAction::CreateBookmark { bookmark, .. } => {
                bookmark.starts_with("their")
            }
            SubmitAction::RetargetPr { number, .. } | SubmitAction::UpdatePrText { number, .. } => {
                *number >= 9
            }
            SubmitAction::SyncStackComment { number, .. } => number.is_some_and(|n| n >= 9),
            _ => false,
        };
        assert!(!touched, "{action:?}");
    }

    // Commits added on top of `profile`: their pull request still
    // shows what it showed.
    let (snap, prs) = pair_with_others(SyncState::Ahead);
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert!(plan.actions.iter().any(|a| matches!(a, SubmitAction::Push { .. })));
    assert!(about(&plan).is_empty(), "{:?}", plan.warnings);

    // The branch under them is not pushed at all: nothing to say.
    let (snap, prs) = pair_with_others(SyncState::Synced);
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert!(about(&plan).is_empty(), "{:?}", plan.warnings);
}

/// Once a fetch has brought their branch, jj calls the stack under it
/// immutable. It is still the stack: a new segment on top of it is
/// published against the branch below it, not against trunk with the
/// whole stack inside its pull request.
#[test]
fn a_new_segment_on_a_held_stack_is_based_on_the_stack_not_on_trunk() {
    let (mut snap, prs) = pair_with_others(SyncState::Synced);
    for node in snap.nodes.iter_mut().take(2) {
        node.kind = NodeKind::Immutable;
        node.held = true;
    }
    snap.nodes.insert(
        0,
        node("c1", "search: index", NodeKind::WorkingCopy, &["b1"], &["search"]),
    );
    snap.bookmarks.push(bookmark("search", "c1", SyncState::LocalOnly, false));
    let plan = plan_through(&snap, &prs, "search", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments.iter().map(|s| (s.bookmark.as_str(), s.base.as_str())).collect::<Vec<_>>(),
        [("auth", "main"), ("profile", "auth"), ("search", "profile")]
    );
    assert_eq!(retargets_and_pushes(&plan), ["push search", "open search->profile"]);

    // Without the mark the two lower segments would read as landed
    // history, and the new pull request would target trunk.
    for node in snap.nodes.iter_mut() {
        node.held = false;
    }
    let plan = plan_through(&snap, &prs, "search", StackLink::Follow);
    assert_eq!(retargets_and_pushes(&plan), ["push search", "open search->main"]);
}

/// A bookmark of the stack moved onto their commits: pushed, their
/// pull request's head would be inside its own base, and GitHub
/// would close it as merged. Refused, with a way out that exists:
/// their branch is no bookmark here, so "publish through it" is not
/// one.
#[test]
fn a_bookmark_moved_onto_someone_elses_commits_is_refused_and_says_whose() {
    let (mut snap, prs) = pair_with_others(SyncState::Ahead);
    // Their commit, fetched, with `profile` moved up onto it. It is
    // under a local bookmark now, so it draws as part of the chain.
    let mut theirs = node("t1", "theirs: on top", NodeKind::Immutable, &["b1"], &["profile"]);
    theirs.held = true;
    theirs.commit_id = "c0ffee09".into();
    snap.nodes.insert(0, theirs);
    snap.nodes[1].bookmarks.clear();
    snap.bookmarks[2].target = "t1".into();
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert_eq!(
        plan.blockers,
        ["publishing through \u{201c}profile\u{201d} would push \u{201c}profile\u{201d} onto \
          the commits of #9 by @kim (\u{201c}their-top\u{201d}), which is based on it, and \
          GitHub would close #9 by @kim as merged into \u{201c}profile\u{201d}. That pull \
          request is someone else's: its branch is not a bookmark here, and no publish \
          from here can move it out of the way. Move \u{201c}profile\u{201d} back off those \
          commits, or take that pull request over first (take-over 9) and publish through \
          it"]
    );
}

/// The same pull request from a fork whose branch has the name of a
/// bookmark here. A fork's branch names nothing in this repository:
/// the pull request is not the segment's own, and the push that
/// would close it is refused all the same. (Found in review: it was
/// skipped as the segment "auth"'s pull request.)
#[test]
fn a_pull_request_from_a_fork_is_never_taken_for_a_segments_by_its_branch_name() {
    let (mut snap, prs) = pair_with_others(SyncState::Ahead);
    let mut theirs = node("t1", "theirs: on top", NodeKind::Immutable, &["b1"], &["profile"]);
    theirs.held = true;
    theirs.commit_id = "c0ffee19".into();
    snap.nodes.insert(0, theirs);
    snap.nodes[1].bookmarks.clear();
    snap.bookmarks[2].target = "t1".into();
    let mut all = prs.report.prs.clone();
    all.retain(|pr| pr.number != 9 && pr.number != 10);
    all.push(PrSummary {
        head_owner: Some("a-fork".into()),
        ..their_pr(19, "auth", "profile", "kim", "c0ffee19")
    });
    let prs = pr_state(all, false);
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(
        plan.blockers[0].starts_with(
            "publishing through \u{201c}profile\u{201d} would push \u{201c}profile\u{201d} \
             onto the commits of #19 by @kim (\u{201c}auth\u{201d}), which is based on it, \
             and GitHub would close #19 by @kim as merged into \u{201c}profile\u{201d}."
        ),
        "{:?}",
        plan.blockers
    );
    // A fork's pull request cannot be taken over, so that way out is
    // not offered: the bookmark has to come back off its commits.
    assert!(
        plan.blockers[0].ends_with("Move \u{201c}profile\u{201d} back off those commits"),
        "{:?}",
        plan.blockers
    );

    // A fork can also call its branch what its base is called here.
    // Following bases through pull requests must not go round on
    // that (it did, and a publish that had nothing to do hung).
    let (snap, prs) = pair_with_others(SyncState::Diverged);
    let mut all = prs.report.prs.clone();
    all.push(PrSummary {
        head_owner: Some("a-fork".into()),
        ..their_pr(20, "profile", "profile", "sam", "c0ffee20")
    });
    let plan = plan_through(&snap, &pr_state(all, false), "profile", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.warnings.iter().any(|w| w.starts_with("#20 by @sam (\u{201c}profile\u{201d}) is someone else's")),
        "{:?}",
        plan.warnings
    );

    // Nor is a base followed through a fork's branch. #11 rests on
    // "auth", which this publish leaves alone. A fork's branch called
    // "auth", based on "profile", does not put #11 on "profile".
    let (snap, prs) = pair_with_others(SyncState::Diverged);
    let mut all = prs.report.prs.clone();
    all.retain(|pr| pr.number != 9 && pr.number != 10);
    all.push(their_pr(11, "their-mid", "auth", "lee", "c0ffee11"));
    all.push(PrSummary {
        head_owner: Some("a-fork".into()),
        ..their_pr(21, "auth", "profile", "sam", "c0ffee21")
    });
    let plan = plan_through(&snap, &pr_state(all, false), "profile", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let about: Vec<&String> =
        plan.warnings.iter().filter(|w| w.contains("someone else's")).collect();
    assert_eq!(about.len(), 1, "{:?}", plan.warnings);
    assert!(
        about[0].starts_with(
            "#21 by @sam (\u{201c}auth\u{201d}) is someone else's pull request on \
             \u{201c}profile\u{201d}"
        ),
        "{:?}",
        plan.warnings
    );

    // And a fork's branch is not pushed from here, whatever it is
    // called. "auth" has no pull request and is pushed; a pull
    // request from a fork's "profile", based on it, is not at risk
    // because the "profile" of this repository is pushed too.
    let (mut snap, prs) = pair_with_others(SyncState::Diverged);
    snap.bookmarks[1].sync = SyncState::Ahead;
    let mut all = prs.report.prs.clone();
    all.retain(|pr| pr.number == 7);
    all.push(PrSummary {
        head_owner: Some("a-fork".into()),
        ..their_pr(22, "profile", "auth", "sam", "c0ffee22")
    });
    let plan = plan_through(&snap, &pr_state(all, false), "profile", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
}

/// The user rewrote a change someone else had built on, and a fetch
/// brought the old commit back with their branch: the change has two
/// commits, and the other one is theirs to keep. That must not stop
/// the publish of the new one. A divergence between two commits of
/// the user's own still does.
#[test]
fn an_old_copy_on_someone_elses_branch_does_not_block_the_publish() {
    let (mut snap, prs) = pair_with_others(SyncState::Diverged);
    snap.nodes[0].is_divergent = true;
    snap.nodes[0].old_copies_held = true;
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(plan.actions.iter().any(
        |a| matches!(a, SubmitAction::Push { bookmark, .. } if bookmark == "profile")
    ));

    snap.nodes[0].old_copies_held = false;
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert_eq!(plan.blockers, ["b1 is divergent; resolve the divergence first"]);
}

/// Their pull request was added to the GitHub stack above this chain.
/// Dissolving the stack takes it out too, and the plan says so by
/// number and author before it runs.
#[test]
fn dissolving_a_github_stack_names_someone_elses_pull_request_in_it() {
    let (snap, mut prs) = pair_with_others(SyncState::Synced);
    let seat = |position: u32| {
        Some(StackSeat {
            number: 90,
            position,
            size: 3,
            base: "main".into(),
        })
    };
    let mut report = prs.report.clone();
    report.prs.truncate(3);
    for (pr, position) in report.prs.iter_mut().zip(1..) {
        pr.stack = seat(position);
    }
    prs = RepoPrState::new(report, "o");
    let plan = plan_through(&snap, &prs, "profile", StackLink::Unlink);
    assert_eq!(retargets_and_pushes(&plan), ["unstack 90"]);
    assert!(
        plan.warnings.contains(
            &"dissolving GitHub stack 90 takes #9 by @kim out of it too: it stays open, \
              as a plain pull request on the base it has now"
                .to_owned()
        ),
        "{:?}",
        plan.warnings
    );
    // The step itself carries everyone it takes out, bottom first.
    let members = |plan: &SubmitPlan| -> Vec<u64> {
        plan.actions
            .iter()
            .find_map(|action| match action {
                SubmitAction::Unstack { members, .. } => Some(members.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(members(&plan), [1, 7, 9]);
    // So a plan confirmed while the stack had two members is not the
    // plan for the stack once someone has joined it: a host that
    // compares the two (the app does, before it runs one) refuses.
    // (Found in review: the two plans had the same steps, and only a
    // note told them apart.)
    let mut before = prs.report.clone();
    before.prs.truncate(2);
    for pr in &mut before.prs {
        pr.stack.as_mut().unwrap().size = 2;
    }
    let earlier = plan_through(&snap, &RepoPrState::new(before, "o"), "profile", StackLink::Unlink);
    assert_eq!(members(&earlier), [1, 7]);
    assert_ne!(earlier.actions, plan.actions);
    // A member from a fork is someone else's whatever its branch is
    // called. Called "auth", like the segment here, it is still said
    // to leave the stack: members are told apart by pull request.
    let mut forked = prs.report.clone();
    forked.prs[2].head_branch = "auth".into();
    forked.prs[2].head_owner = Some("a-fork".into());
    let from_a_fork =
        plan_through(&snap, &RepoPrState::new(forked, "o"), "profile", StackLink::Unlink);
    assert!(
        from_a_fork
            .warnings
            .iter()
            .any(|w| w.starts_with("dissolving GitHub stack 90 takes #9 by @kim out of it too")),
        "{:?}",
        from_a_fork.warnings
    );
    // Left as GitHub has it, nothing is planned and nothing said.
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    assert!(!plan.warnings.iter().any(|w| w.contains("#9")), "{:?}", plan.warnings);
}

#[test]
fn empty_segments_skip_but_still_base_the_stack() {
    let mut snap = stack_snapshot();
    snap.nodes[1].is_empty = true; // a2
    snap.nodes[2].is_empty = true; // a1 — auth's whole segment empty
    let prs = pr_state(vec![], false);
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();

    // auth neither pushes nor gets a PR, but profile still bases on it.
    assert!(plan
        .actions
        .iter()
        .all(|a| !matches!(a, SubmitAction::Push { bookmark, .. } if bookmark == "auth")));
    assert_eq!(
        plan.actions
            .iter()
            .find_map(|a| match a {
                SubmitAction::CreatePr { bookmark, base, .. } if bookmark == "profile" =>
                    Some(base.clone()),
                _ => None,
            })
            .unwrap(),
        "auth"
    );
    assert!(plan.warnings.iter().any(|w| w.contains("empty")), "{:?}", plan.warnings);
}

/// A merge that went cleanly is empty too, and Publish skips it by the
/// same rule. What it says of it is another matter: the merge is how
/// trunk came into the branch, it is not pushed here, and Push in
/// Bookmarks is how it gets there. The plan is the one it was.
#[test]
fn a_merge_alone_under_a_bookmark_is_skipped_and_told_how_it_is_pushed() {
    // The commits under the merge are settled (pushed, and immutable
    // by the user's `immutable_heads()`), so the merge is all there
    // is under the branch's bookmark.
    let mut merge = node(
        "mg",
        "Merge branch 'main' into feature-x",
        NodeKind::Mutable,
        &["a2", "rel"],
        &["feature-x"],
    );
    merge.is_empty = true;
    let snap = snapshot(
        vec![
            merge,
            node("a2", "Parse dates in the importer", NodeKind::Immutable, &["a1"], &[]),
            node("a1", "Add the importer", NodeKind::Immutable, &["m"], &[]),
            node("rel", "release: cut 1.4", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "base", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "rel", SyncState::Synced, true),
            bookmark("feature-x", "mg", SyncState::Ahead, false),
        ],
    );
    let prs = pr_state(vec![open_pr(7, "feature-x", "main")], false);
    let plan_of = |snap: &RepoSnapshot, head: &SubmitHead| {
        let options = SubmitOptions::default();
        plan_submit(snap, &prs, &forge_repo(), head, &NoComments, None, &options).unwrap()
    };
    let plan = plan_of(&snap, &by_bookmark("feature-x"));
    assert_eq!(
        plan.warnings,
        ["the merge under \u{201c}feature-x\u{201d} changes nothing itself, and Publish \
          does not push it; push \u{201c}feature-x\u{201d} from Bookmarks (jj git push -b \
          feature-x) to put it on the branch"]
    );
    // What is planned is what was planned before: nothing.
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(plan.segments.len(), 1);
    assert_eq!(plan.segments[0].change_ids, ["mg"]);

    // The remote's branch holds a teammate's commit the bookmark
    // lacks: a push would drop it, so no push is advised.
    let mut beside = snap.clone();
    beside.bookmarks[1].sync = SyncState::Diverged;
    beside.bookmarks[1].remote_has_unmerged = true;
    assert_eq!(
        plan_of(&beside, &by_bookmark("feature-x")).warnings,
        ["the merge under \u{201c}feature-x\u{201d} changes nothing itself, and Publish \
          does not push it; feature-x@origin has commits \u{201c}feature-x\u{201d} lacks, \
          which a push would drop from the branch, so merge feature-x@origin in before \
          pushing \u{201c}feature-x\u{201d} from Bookmarks"]
    );

    // The merge with no bookmark on it, on a branch that kept its
    // own: the bookmark Publish would have made for the merge is not
    // made either.
    let mut unnamed = snap.clone();
    unnamed.nodes[0].bookmarks.clear();
    for under in &mut unnamed.nodes[1..3] {
        under.kind = NodeKind::Mutable;
    }
    unnamed.nodes[1].bookmarks = vec!["feature-x".into()];
    unnamed.bookmarks[1] = bookmark("feature-x", "a2", SyncState::Synced, false);
    let head = by_change("mg");
    let plan = plan_of(&unnamed, &head);
    assert!(
        plan.warnings.contains(
            &"the merge on top changes nothing itself, and Publish makes no bookmark, \
              push or PR for it; to put it on a branch, move that branch's bookmark onto \
              it and push it from Bookmarks"
                .to_owned()
        ),
        "{:?}",
        plan.warnings
    );
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, SubmitAction::CreateBookmark { .. })),
        "{:?}",
        plan.actions
    );

    // An empty change that is no merge is told as it always was.
    let mut emptied = snap.clone();
    emptied.nodes[0].parents.truncate(1);
    emptied.nodes[0].parent_count = 1;
    assert_eq!(
        plan_of(&emptied, &by_bookmark("feature-x")).warnings,
        ["every change under \u{201c}feature-x\u{201d} is empty; skipping its push and PR"]
    );
    let mut unnamed_empty = unnamed.clone();
    unnamed_empty.nodes[0].parents.truncate(1);
    unnamed_empty.nodes[0].parent_count = 1;
    let plan = plan_of(&unnamed_empty, &head);
    assert!(
        plan.warnings.iter().any(|w| {
            w.starts_with("every change under \u{201c}")
                && w.ends_with("is empty; skipping its bookmark, push, and PR")
        }),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn conflicted_bookmarks_block_and_bad_targets_refuse() {
    let mut snap = stack_snapshot();
    snap.bookmarks
        .iter_mut()
        .find(|b| b.name == "profile")
        .unwrap()
        .sync = SyncState::Synced;
    snap.conflicts
        .push(ConflictItem::bookmark("profile", vec![]));
    let prs = pr_state(vec![], false);
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert!(
        plan.blockers.iter().any(|b| b.contains("is conflicted")),
        "{:?}",
        plan.blockers
    );

    let snap = stack_snapshot();
    let err = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("nope"), &NoComments, None, &SubmitOptions::default()).unwrap_err();
    assert_eq!(err.code(), "plan_failed");
    let err = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("main"), &NoComments, None, &SubmitOptions::default()).unwrap_err();
    assert!(err.to_string().contains("trunk"), "{err}");
    // A bookmark parked on immutable history has nothing to publish.
    let mut on_trunk = stack_snapshot();
    on_trunk.bookmarks.push(bookmark("old", "m", SyncState::LocalOnly, false));
    on_trunk.nodes[3].bookmarks.push("old".into());
    let err = plan_submit(&on_trunk, &prs, &forge_repo(), &by_bookmark("old"), &NoComments, None, &SubmitOptions::default()).unwrap_err();
    assert!(err.to_string().contains("immutable"), "{err}");
}

#[test]
fn shared_change_bookmarks_collapse_into_one_segment() {
    let mut snap = stack_snapshot();
    // A second name on auth's change; the one GitHub knows wins.
    snap.bookmarks.push(bookmark("auth-alias", "a2", SyncState::LocalOnly, false));
    snap.bookmarks[1].target = "a2".into();
    snap.nodes[1].bookmarks = vec!["auth".into(), "auth-alias".into()];
    snap.nodes[2].bookmarks = vec![];
    let prs = pr_state(vec![open_pr(9, "auth-alias", "main")], false);

    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(plan.segments.len(), 2);
    assert_eq!(plan.segments[0].bookmark, "auth-alias");
    assert!(
        plan.warnings.iter().any(|w| w.contains("same change")),
        "{:?}",
        plan.warnings
    );
    // The upper segment bases on the published name.
    assert_eq!(plan.segments[1].base, "auth-alias");
}

/// trunk m ── c1 ── c2(@): an unbookmarked two-change stack — the
/// derived-name flow's home turf.
fn unbookmarked_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("c2", "Wire parser into loader", NodeKind::WorkingCopy, &["c1"], &[]),
            node("c1", "Add config parser\n\nReads TOML.", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![bookmark("main", "m", SyncState::Synced, true)],
    )
}

fn series(snap: &RepoSnapshot, choices: &[(&str, &str)]) -> Result<SubmitPlan, ForgeError> {
    let options = SubmitOptions {
        per_change: true,
        branch_names: choices
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect(),
        ..Default::default()
    };
    plan_submit(
        snap,
        &pr_state(vec![], false),
        &forge_repo(),
        &by_change("c2"),
        &NoComments,
        None,
        &options,
    )
}

#[test]
fn per_change_naming_reserves_manual_names_first_and_keeps_existing_bookmarks() {
    let mut snap = unbookmarked_snapshot();
    snap.nodes[0].description = "Add config parser".into();
    let plan = series(&snap, &[]).unwrap();
    assert_eq!(plan.segments[0].bookmark, "add-config-parser");
    assert_eq!(plan.segments[1].bookmark, "add-config-parser-2");
    assert_eq!(plan.segments[1].base, "add-config-parser");
    assert_eq!(plan.segments[1].change_ids, ["c2"]);
    let manual = [("c2", "add-config-parser/bridge")];
    let plan = series(&snap, &manual).unwrap();
    assert_eq!(plan.segments[0].bookmark, "add-config-parser-2");
    assert_eq!(plan.segments[1].bookmark, "add-config-parser/bridge");
    assert_eq!(plan.segments[1].base, "add-config-parser-2");
    snap.nodes[0].bookmarks.push("top".into());
    snap.bookmarks
        .push(bookmark("top", "c2", SyncState::LocalOnly, false));
    assert!(series(&snap, &manual).is_err());
    let replay = series(&snap, &[("c2", "top")]).unwrap();
    assert_eq!(replay.head_bookmark, "top");
    assert_eq!(
        replay
            .actions
            .iter()
            .filter(|a| matches!(a, SubmitAction::CreateBookmark { .. }))
            .count(),
        1
    );
}

#[test]
fn per_change_names_and_topology_must_still_fit_the_preview() {
    let mut snap = unbookmarked_snapshot();
    for name in [
        "mAin",
        "main/topic",
        "name..oops",
        "-v",
        "bad@name",
        "refs/a.lock",
        "",
    ] {
        assert!(series(&snap, &[("c1", name)]).is_err(), "{name}");
    }
    assert!(series(&snap, &[("c1", "draft/a"), ("c2", "draft")]).is_err());
    assert!(series(&snap, &[("missing", "draft")]).is_err());
    snap.nodes[1].is_empty = true;
    let only = series(&snap, &[]).unwrap();
    assert_eq!(only.segments.len(), 1);
    assert_eq!(only.segments[0].base, "main");
    assert!(series(&snap, &[("c1", "unused")]).is_err());
    snap.nodes[1].is_empty = false;
    snap.nodes[0].parent_count = 2;
    assert!(series(&snap, &[]).is_err());
    snap.nodes[0].parent_count = 1;
    snap.nodes.pop();
    assert!(series(&snap, &[]).is_err());
}

#[test]
fn unbookmarked_head_derives_a_name_and_creates_the_bookmark() {
    let snap = unbookmarked_snapshot();
    let prs = pr_state(vec![], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("c2"), &NoComments, None, &SubmitOptions::default()).unwrap();

    assert_eq!(plan.head_bookmark, "add-config-parser");
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let segs: Vec<(&str, &str, usize)> = plan
        .segments
        .iter()
        .map(|s| (s.bookmark.as_str(), s.base.as_str(), s.change_ids.len()))
        .collect();
    assert_eq!(segs, vec![("add-config-parser", "main", 2)]);
    // The name comes from the segment's bottom change — the same
    // change that titles the PR.
    assert_eq!(plan.segments[0].title, "Add config parser");
    assert_eq!(
        plan.actions[..2].to_vec(),
        vec![
            SubmitAction::CreateBookmark {
                bookmark: "add-config-parser".into(),
                change: "c2".into(),
            },
            SubmitAction::Push { bookmark: "add-config-parser".into(), create: true },
        ]
    );
    assert!(
        matches!(
            &plan.actions[2],
            SubmitAction::CreatePr { bookmark, base, .. }
                if bookmark == "add-config-parser" && base == "main"
        ),
        "{:?}",
        plan.actions
    );
}

#[test]
fn derived_names_step_around_taken_names() {
    let mut snap = unbookmarked_snapshot();
    // The bare name is a local bookmark elsewhere; the first suffix is
    // an open PR's head branch.
    snap.bookmarks
        .push(bookmark("add-config-parser", "m", SyncState::Synced, false));
    let prs = pr_state(vec![open_pr(9, "add-config-parser-2", "main")], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("c2"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(plan.head_bookmark, "add-config-parser-3");
}

#[test]
fn change_head_with_a_bookmark_is_the_classic_plan() {
    let snap = stack_snapshot();
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let by_name =
        plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &NoComments, None, &SubmitOptions::default())
            .unwrap();
    let by_head =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("b1"), &NoComments, None, &SubmitOptions::default()).unwrap();
    assert_eq!(by_name, by_head);
    assert!(
        by_head
            .actions
            .iter()
            .all(|a| !matches!(a, SubmitAction::CreateBookmark { .. })),
        "{:?}",
        by_head.actions
    );
}

#[test]
fn unbookmarked_head_above_bookmarks_stacks_on_them() {
    let mut snap = stack_snapshot();
    // New work above the bookmarked head: publishing it derives a name
    // for just the top run and stacks its PR on “profile”.
    snap.nodes.insert(
        0,
        node("t1", "polish: avatar cropping", NodeKind::Mutable, &["b1"], &[]),
    );
    let prs = pr_state(vec![], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("t1"), &NoComments, None, &SubmitOptions::default()).unwrap();
    let segs: Vec<(&str, &str)> = plan
        .segments
        .iter()
        .map(|s| (s.bookmark.as_str(), s.base.as_str()))
        .collect();
    assert_eq!(
        segs,
        vec![
            ("auth", "main"),
            ("profile", "auth"),
            ("polish-avatar-cropping", "profile"),
        ]
    );
    assert!(
        plan.actions.contains(&SubmitAction::CreateBookmark {
            bookmark: "polish-avatar-cropping".into(),
            change: "t1".into(),
        }),
        "{:?}",
        plan.actions
    );
}

#[test]
fn unknown_and_immutable_change_heads_refuse() {
    let snap = unbookmarked_snapshot();
    let prs = pr_state(vec![], false);
    let err = plan_submit(&snap, &prs, &forge_repo(), &by_change("zz"), &NoComments, None, &SubmitOptions::default())
        .unwrap_err();
    assert!(err.to_string().contains("no change zz"), "{err}");
    let err = plan_submit(&snap, &prs, &forge_repo(), &by_change("m"), &NoComments, None, &SubmitOptions::default())
        .unwrap_err();
    assert!(err.to_string().contains("immutable"), "{err}");
}

#[test]
fn undescribed_derived_head_blocks_and_names_by_change_id() {
    let mut snap = unbookmarked_snapshot();
    snap.nodes[1].description = String::new();
    let prs = pr_state(vec![], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("c2"), &NoComments, None, &SubmitOptions::default()).unwrap();
    // Nothing slugs from an empty description: jj's own push-<change
    // id> convention names the branch, and the undescribed change is
    // already a blocker so nothing runs until it is described.
    assert_eq!(plan.head_bookmark, "push-c1");
    assert!(
        plan.blockers.iter().any(|b| b.contains("no description")),
        "{:?}",
        plan.blockers
    );
}

#[derive(Default)]
struct StubVcs {
    calls: RefCell<Vec<(Vec<String>, String)>>,
    created: RefCell<Vec<(String, String)>>,
    fail: bool,
    stale_push: bool,
    fail_create_bookmark: bool,
}

impl SubmitVcs for StubVcs {
    fn push_bookmarks(
        &self,
        bookmarks: &[String],
        remote: &str,
    ) -> Result<String, BackendError> {
        self.calls
            .borrow_mut()
            .push((bookmarks.to_vec(), remote.to_owned()));
        if self.stale_push {
            Err(BackendError::StalePreview)
        } else if self.fail {
            Err(BackendError::MutationFailed("remote moved".into()))
        } else {
            Ok(format!("Pushed {} bookmarks to {remote}", bookmarks.len()))
        }
    }

    fn create_bookmark(&self, name: &str, change: &str) -> Result<String, BackendError> {
        if self.fail_create_bookmark {
            return Err(BackendError::MutationFailed("name taken".into()));
        }
        self.created
            .borrow_mut()
            .push((name.to_owned(), change.to_owned()));
        Ok(format!("Created bookmark {name} at {change}"))
    }
}

#[derive(Default)]
struct StubForge {
    log: RefCell<Vec<String>>,
    fail_create: Option<String>,
    comments: RefCell<HashMap<u64, ExistingComment>>,
}

impl StackCommentSource for StubForge {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>, ForgeError> {
        Ok(self.comments.borrow().get(&number).cloned())
    }
}

impl SubmitForge for StubForge {
    fn create_pr(
        &self,
        title: &str,
        _body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PrSummary, ForgeError> {
        if self.fail_create.as_deref() == Some(head) {
            return Err(ForgeError::Api("boom".into()));
        }
        let kind = if draft { "draft " } else { "" };
        self.log.borrow_mut().push(format!("create {kind}{head}->{base}: {title}"));
        Ok(PrSummary { is_draft: draft, ..open_pr(42, head, base) })
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
        self.log.borrow_mut().push(format!("retarget #{number}->{base}"));
        Ok(())
    }

    fn update_pr_text(
        &self,
        number: u64,
        title: Option<&str>,
        _body: &str,
    ) -> Result<(), ForgeError> {
        self.log.borrow_mut().push(format!(
            "text #{number} title:{}",
            title.unwrap_or("unchanged")
        ));
        Ok(())
    }

    fn create_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        self.log.borrow_mut().push(format!("comment-create #{number}"));
        self.comments.borrow_mut().insert(
            number,
            ExistingComment { id: number * 10, body: body.to_owned() },
        );
        Ok(())
    }

    fn update_comment(&self, comment_id: u64, _body: &str) -> Result<(), ForgeError> {
        self.log
            .borrow_mut()
            .push(format!("comment-update id:{comment_id}"));
        Ok(())
    }

    fn create_stack(&self, pull_requests: &[u64]) -> Result<u64, ForgeError> {
        self.log.borrow_mut().push(format!("stack {pull_requests:?}"));
        Ok(90)
    }

    fn add_to_stack(&self, stack: u64, pull_requests: &[u64]) -> Result<(), ForgeError> {
        self.log
            .borrow_mut()
            .push(format!("stack {stack} += {pull_requests:?}"));
        Ok(())
    }

    fn unstack(&self, stack: u64) -> Result<Vec<u64>, ForgeError> {
        self.log.borrow_mut().push(format!("unstack {stack}"));
        Ok(Vec::new())
    }
}

fn plan_with_all_action_kinds(draft: bool) -> SubmitPlan {
    let mut snap = stack_snapshot();
    snap.bookmarks[1].target = "a2".into();
    snap.nodes[1].bookmarks = vec!["auth".into()];
    snap.nodes[2].bookmarks = vec![];
    let prs = pr_state(vec![open_pr(7, "profile", "main")], false);
    plan_submit(
        &snap,
        &prs,
        &forge_repo(),
        &by_bookmark("profile"),
        &NoComments,
        None,
        &SubmitOptions {
            draft,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn execute_batches_pushes_then_walks_pr_actions() {
    let plan = plan_with_all_action_kinds(false);
    let vcs = StubVcs::default();
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();

    assert!(!outcome.failed);
    assert!(outcome.steps.iter().all(|s| s.status == SubmitStepStatus::Done));
    // One batched push for both bookmarks, to the plan's remote.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        &[(vec!["auth".to_owned(), "profile".to_owned()], "origin".to_owned())]
    );
    // The comment on `auth` resolves the number from the PR the create
    // step just opened (#42).
    assert_eq!(
        forge.log.borrow().as_slice(),
        &[
            "create auth->main: auth: login flow".to_owned(),
            "retarget #7->auth".to_owned(),
            "text #7 title:unchanged".to_owned(),
            "comment-create #42".to_owned(),
            "comment-create #7".to_owned(),
        ]
    );
    let created = outcome
        .steps
        .iter()
        .find(|s| matches!(s.action, SubmitAction::CreatePr { .. }))
        .unwrap();
    assert_eq!(created.pr.as_ref().unwrap().number, 42);
    // Both comments list the whole stack, with their own PR bolded and
    // the created PR's real link filled in.
    let comments = forge.comments.borrow();
    let on_created = &comments[&42].body;
    assert!(on_created.contains("**`auth` ← this PR**"), "{on_created}");
    assert!(on_created.contains("[`profile`](https://github.com/o/r/pull/7)"));
    let on_existing = &comments[&7].body;
    assert!(on_existing.contains("[`auth`](https://github.com/o/r/pull/42)"));
    assert!(on_existing.contains("**`profile` ← this PR**"));
}

#[test]
fn draft_plans_open_new_prs_as_drafts_and_leave_existing_ones_alone() {
    let plan = plan_with_all_action_kinds(true);
    assert!(plan.options.draft);
    // #7 already exists and is open for review; it is noted, not converted.
    assert!(
        plan.warnings.iter().any(|w| w.starts_with("#7 (profile)")),
        "{:?}",
        plan.warnings
    );
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &StubVcs::default(), &forge).unwrap();
    assert_eq!(forge.log.borrow()[0], "create draft auth->main: auth: login flow");
    let created = outcome
        .steps
        .iter()
        .find(|s| matches!(s.action, SubmitAction::CreatePr { .. }))
        .unwrap();
    assert_eq!(created.detail.as_deref(), Some("Opened draft #42 for auth"));
    assert!(created.pr.as_ref().unwrap().is_draft);
}

#[test]
fn comment_steps_merge_fossils_and_skip_current_comments() {
    // The plan syncs one existing PR's comment (no creations pending).
    let (snap, prs, _) = consistent_stack();
    let previous_with_fossil = {
        let entries = vec![
            crate::comment::StackEntry {
                bookmark: "landed".into(),
                number: Some(4),
                url: Some("https://github.com/o/r/pull/4".into()),
            },
            crate::comment::StackEntry {
                bookmark: "auth".into(),
                number: Some(6),
                url: Some("https://github.com/o/r/pull/6".into()),
            },
        ];
        render_stack_comment(&entries, &[], Some("auth"))
    };
    let comments = StubComments(HashMap::from([(
        6,
        ExistingComment { id: 60, body: previous_with_fossil.clone() },
    )]));
    let plan = plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &comments, None, &SubmitOptions::default()).unwrap();

    let forge = StubForge::default();
    forge.comments.borrow_mut().insert(
        6,
        ExistingComment { id: 60, body: previous_with_fossil },
    );
    let vcs = StubVcs::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed);
    // `landed` left the local stack; it survives struck-through, and
    // #7's missing comment is posted alongside the #6 edit.
    let log = forge.log.borrow();
    assert!(log.iter().any(|l| l == "comment-update id:60"), "{log:?}");
    assert!(log.iter().any(|l| l == "comment-create #7"), "{log:?}");
    let update_step = outcome
        .steps
        .iter()
        .find(|s| {
            matches!(s.action, SubmitAction::SyncStackComment { number: Some(6), .. })
        })
        .unwrap();
    assert!(update_step.detail.as_deref().unwrap().contains("Updated"));

    // Re-running against the now-current comments plans nothing.
    let fresh = StubComments(forge.comments.borrow().clone());
    // The #6 update above logged but did not store; store it like the
    // real forge would so the replan sees the written body.
    let replan_comments = {
        let mut map = fresh.0;
        let entries = vec![
            crate::comment::StackEntry {
                bookmark: "auth".into(),
                number: Some(6),
                url: Some("https://github.com/o/r/pull/6".into()),
            },
            crate::comment::StackEntry {
                bookmark: "profile".into(),
                number: Some(7),
                url: Some("https://github.com/o/r/pull/7".into()),
            },
        ];
        let fossils = vec![crate::comment::StackDataItem {
            bookmark: "landed".into(),
            number: 4,
            url: "https://github.com/o/r/pull/4".into(),
        }];
        map.insert(
            6,
            ExistingComment {
                id: 60,
                body: render_stack_comment(&entries, &fossils, Some("auth")),
            },
        );
        StubComments(map)
    };
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_bookmark("profile"), &replan_comments, None, &SubmitOptions::default()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
}

#[test]
fn execute_stops_at_the_first_failure() {
    let plan = plan_with_all_action_kinds(false);
    // The push fails: nothing else runs.
    let vcs = StubVcs { fail: true, ..Default::default() };
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    for step in &outcome.steps {
        match step.action {
            SubmitAction::Push { .. } => {
                assert_eq!(step.status, SubmitStepStatus::Failed);
                assert!(step.detail.as_deref().unwrap().contains("remote moved"));
            }
            _ => assert_eq!(step.status, SubmitStepStatus::Skipped),
        }
    }
    assert!(forge.log.borrow().is_empty());

    // A PR creation fails: the pushes stay done, everything after —
    // retarget, text update, both comments — skips.
    let vcs = StubVcs::default();
    let forge = StubForge { fail_create: Some("auth".into()), ..Default::default() };
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    let statuses: Vec<SubmitStepStatus> =
        outcome.steps.iter().map(|s| s.status).collect();
    assert_eq!(
        statuses,
        vec![
            SubmitStepStatus::Done,
            SubmitStepStatus::Done,
            SubmitStepStatus::Failed,
            SubmitStepStatus::Skipped,
            SubmitStepStatus::Skipped,
            SubmitStepStatus::Skipped,
            SubmitStepStatus::Skipped,
        ]
    );

    // A plan with blockers refuses outright.
    let mut blocked = plan_with_all_action_kinds(false);
    blocked.blockers.push("something is wrong".into());
    let err = execute_submit(&blocked, &vcs, &forge).unwrap_err();
    assert_eq!(err.code(), "plan_failed");
}

#[test]
fn publish_destination_is_private_and_a_serialized_plan_cannot_be_replayed() {
    let snap = unbookmarked_snapshot();
    let mut plan = plan_submit(
        &snap,
        &pr_state(vec![], false),
        &forge_repo(),
        &by_change("c2"),
        &NoComments,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    plan.guard.as_mut().unwrap().destination.push_url = Some("secret-destination".into());
    let json = serde_json::to_string(&plan).unwrap();
    assert!(!json.contains("secret-destination"));
    assert!(!format!("{plan:?}").contains("secret-destination"));
    let loaded = serde_json::from_str(&json).unwrap();
    let vcs = StubVcs::default();
    let forge = StubForge::default();
    assert!(execute_submit(&loaded, &vcs, &forge).is_err());
    assert!(vcs.created.borrow().is_empty());
    assert!(vcs.calls.borrow().is_empty());
    assert!(forge.log.borrow().is_empty());
}

#[test]
fn execute_creates_the_derived_bookmark_before_the_push() {
    let snap = unbookmarked_snapshot();
    let prs = pr_state(vec![], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("c2"), &NoComments, None, &SubmitOptions::default()).unwrap();
    let vcs = StubVcs::default();
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed);
    assert_eq!(
        *vcs.created.borrow(),
        vec![("add-config-parser".to_owned(), "c2".to_owned())]
    );
    assert_eq!(vcs.calls.borrow().len(), 1, "one batched push");
    assert!(
        outcome.steps.iter().all(|s| s.status == SubmitStepStatus::Done),
        "{:?}",
        outcome.steps
    );
}

#[test]
fn a_stale_push_reports_the_completed_bookmark_and_leaves_requests_alone() {
    let plan = plan_submit(
        &unbookmarked_snapshot(),
        &pr_state(vec![], false),
        &forge_repo(),
        &by_change("c2"),
        &NoComments,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    let vcs = StubVcs {
        stale_push: true,
        ..Default::default()
    };
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(vcs.created.borrow().len(), 1);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Done);
    let push = &outcome.steps[1];
    assert_eq!(push.status, SubmitStepStatus::Failed);
    let error = push.detail.as_deref().unwrap();
    assert!(error.contains("Completed steps still apply. Refresh and review"));
    assert!(outcome.steps[2..]
        .iter()
        .all(|step| step.status == SubmitStepStatus::Skipped));
    assert!(forge.log.borrow().is_empty());
}

#[test]
fn a_failed_bookmark_creation_skips_everything_after() {
    let snap = unbookmarked_snapshot();
    let prs = pr_state(vec![], false);
    let plan =
        plan_submit(&snap, &prs, &forge_repo(), &by_change("c2"), &NoComments, None, &SubmitOptions::default()).unwrap();
    let vcs = StubVcs { fail_create_bookmark: true, ..Default::default() };
    let forge = StubForge::default();
    let outcome = execute_submit(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Failed);
    assert!(outcome.steps[0].detail.as_deref().unwrap().contains("name taken"));
    for step in &outcome.steps[1..] {
        assert_eq!(step.status, SubmitStepStatus::Skipped, "{:?}", step.action);
    }
    assert!(vcs.calls.borrow().is_empty(), "the push never ran");
    assert!(forge.log.borrow().is_empty(), "no forge writes ran");
}

#[test]
fn titles_and_bodies_derive_from_the_bottom_change() {
    let (title, body) = derive_title_body(
        "feat: thing\n\nBody line.\n\nCo-authored-by: A <a@e.c>\nSigned-off-by: B <b@e.c>",
        "fallback",
    );
    assert_eq!(title, "feat: thing");
    assert_eq!(body, "Body line.");
    // A trailer mid-body survives; only the trailing block drops.
    let (_, body) = derive_title_body(
        "t\n\nReviewed-by: A <a@e.c>\n\nMore prose.",
        "fallback",
    );
    assert_eq!(body, "Reviewed-by: A <a@e.c>\n\nMore prose.");
    let (title, body) = derive_title_body("", "fallback");
    assert_eq!(title, "fallback");
    assert_eq!(body, "");
}
// ---- The order of a publish, against GitHub's own rules ----

#[derive(Clone)]
struct ModelPr {
    number: u64,
    head: String,
    base: String,
    open: bool,
    merged: bool,
    stack: Option<u64>,
}

/// GitHub and the branches on it, as far as a publish can tell, with
/// the rules seen on the real thing: a pull request whose head is
/// reachable from its base branch is closed as merged the moment a
/// push makes it so; a pull request in a stack cannot be retargeted; a
/// stack takes two or more open pull requests whose bases chain, and
/// grows at the top only. It is the remote of `local` too: a push
/// moves branches to where the local bookmarks are.
struct ModelGitHub<'a> {
    local: &'a RepoSnapshot,
    branches: RefCell<HashMap<String, String>>,
    prs: RefCell<Vec<ModelPr>>,
    stacks: RefCell<u64>,
    log: RefCell<Vec<String>>,
    /// Pull requests GitHub will not take out of a stack (its
    /// documentation names one queued to merge). Not seen on the
    /// sandbox, which has no merge queue.
    queued: RefCell<Vec<u64>>,
    /// Branches the remote refuses to update. A push of several
    /// branches is not atomic: the others still move.
    refused: RefCell<Vec<String>>,
    /// A repository, or a host, without GitHub's stacked pull
    /// requests: the stacks endpoints answer a bare 404 there.
    no_stacks: std::cell::Cell<bool>,
}

impl<'a> ModelGitHub<'a> {
    /// `branches` are where the remote's branches stand before the
    /// publish (ids outside the local graph are commits that have
    /// since been rewritten); `prs` are `(number, head, base)`.
    fn new(local: &'a RepoSnapshot, branches: &[(&str, &str)], prs: &[(u64, &str, &str)]) -> Self {
        Self {
            local,
            branches: RefCell::new(
                branches.iter().map(|(b, at)| (b.to_string(), at.to_string())).collect(),
            ),
            prs: RefCell::new(
                prs.iter()
                    .map(|(number, head, base)| ModelPr {
                        number: *number,
                        head: head.to_string(),
                        base: base.to_string(),
                        open: true,
                        merged: false,
                        stack: None,
                    })
                    .collect(),
            ),
            stacks: RefCell::new(89),
            log: RefCell::new(vec![]),
            queued: RefCell::new(vec![]),
            refused: RefCell::new(vec![]),
            no_stacks: std::cell::Cell::new(false),
        }
    }

    /// What the real client makes of the stacks endpoints' 404.
    fn stacks_offered(&self) -> Result<(), ForgeError> {
        if self.no_stacks.get() {
            return Err(ForgeError::NoStacks(
                "acme/widgets on github.example does not offer GitHub's stacked pull requests"
                    .into(),
            ));
        }
        Ok(())
    }

    fn stacked(self, numbers: &[u64]) -> Self {
        *self.stacks.borrow_mut() += 1;
        let stack = *self.stacks.borrow();
        for pr in self.prs.borrow_mut().iter_mut() {
            if numbers.contains(&pr.number) {
                pr.stack = Some(stack);
            }
        }
        self
    }

    /// Whether commit `ancestor` is `descendant` or one of its
    /// ancestors, in the local graph.
    fn reachable(&self, ancestor: &str, descendant: &str) -> bool {
        let mut queue = vec![descendant.to_owned()];
        while let Some(id) = queue.pop() {
            if id == ancestor {
                return true;
            }
            if let Some(node) = self.local.nodes.iter().find(|n| n.id == id) {
                queue.extend(node.parents.iter().cloned());
            }
        }
        false
    }

    /// GitHub's rule, applied after every push.
    fn close_what_is_inside_its_base(&self) {
        let branches = self.branches.borrow();
        for pr in self.prs.borrow_mut().iter_mut().filter(|pr| pr.open) {
            let (Some(head), Some(base)) = (branches.get(&pr.head), branches.get(&pr.base))
            else {
                continue;
            };
            if self.reachable(head, base) {
                pr.open = false;
                pr.merged = true;
                self.log
                    .borrow_mut()
                    .push(format!("#{} closed as merged into {}", pr.number, pr.base));
            }
        }
    }

    fn pr(&self, number: u64) -> ModelPr {
        self.prs
            .borrow()
            .iter()
            .find(|pr| pr.number == number)
            .cloned()
            .expect("the model has this pull request")
    }

    fn stack_of(&self, stack: u64) -> Vec<u64> {
        self.prs
            .borrow()
            .iter()
            .filter(|pr| pr.stack == Some(stack))
            .map(|pr| pr.number)
            .collect()
    }

    fn refuse(message: &str) -> ForgeError {
        ForgeError::Api(format!("HTTP 422: {message}"))
    }
}

impl SubmitVcs for ModelGitHub<'_> {
    fn push_bookmarks(&self, bookmarks: &[String], _remote: &str) -> Result<String, BackendError> {
        let refused = self.refused.borrow();
        let moved: Vec<&str> = bookmarks
            .iter()
            .map(String::as_str)
            .filter(|name| !refused.iter().any(|r| r == name))
            .collect();
        for name in &moved {
            let target = self
                .local
                .bookmarks
                .iter()
                .find(|b| b.name == *name)
                .map(|b| b.target.clone())
                .expect("pushed bookmarks exist locally");
            self.branches.borrow_mut().insert((*name).to_owned(), target);
        }
        self.log.borrow_mut().push(format!("push {}", moved.join(",")));
        self.close_what_is_inside_its_base();
        if moved.len() < bookmarks.len() {
            return Err(BackendError::MutationFailed(format!(
                "the remote refused {}",
                refused.join(", ")
            )));
        }
        Ok("Pushed".into())
    }

    fn create_bookmark(&self, name: &str, _change: &str) -> Result<String, BackendError> {
        Ok(format!("Created bookmark {name}"))
    }
}

impl StackCommentSource for ModelGitHub<'_> {
    fn stack_comment(&self, _number: u64) -> Result<Option<ExistingComment>, ForgeError> {
        Ok(None)
    }
}

impl SubmitForge for ModelGitHub<'_> {
    fn create_pr(
        &self,
        _title: &str,
        _body: &str,
        head: &str,
        base: &str,
        _draft: bool,
    ) -> Result<PrSummary, ForgeError> {
        let mut prs = self.prs.borrow_mut();
        let number = prs.iter().map(|pr| pr.number).max().unwrap_or(0) + 1;
        prs.push(ModelPr {
            number,
            head: head.into(),
            base: base.into(),
            open: true,
            merged: false,
            stack: None,
        });
        self.log.borrow_mut().push(format!("open #{number} {head}->{base}"));
        Ok(open_pr(number, head, base))
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
        let mut prs = self.prs.borrow_mut();
        let pr = prs.iter_mut().find(|pr| pr.number == number).expect("a known PR");
        if !pr.open {
            return Err(Self::refuse("Cannot change the base branch of a closed pull request."));
        }
        if pr.stack.is_some() {
            return Err(Self::refuse(
                "Cannot change the base branch because the pull request is part of a stack.",
            ));
        }
        pr.base = base.into();
        self.log.borrow_mut().push(format!("retarget #{number}->{base}"));
        Ok(())
    }

    fn update_pr_text(&self, _: u64, _: Option<&str>, _: &str) -> Result<(), ForgeError> {
        Ok(())
    }

    fn create_comment(&self, _: u64, _: &str) -> Result<(), ForgeError> {
        Ok(())
    }

    fn update_comment(&self, _: u64, _: &str) -> Result<(), ForgeError> {
        Ok(())
    }

    fn create_stack(&self, pull_requests: &[u64]) -> Result<u64, ForgeError> {
        self.stacks_offered()?;
        if pull_requests.len() < 2 {
            return Err(Self::refuse("2 items required"));
        }
        let members: Vec<ModelPr> = pull_requests.iter().map(|n| self.pr(*n)).collect();
        if members.iter().any(|pr| pr.stack.is_some()) {
            return Err(Self::refuse("Pull requests are already part of a stack"));
        }
        if members.iter().any(|pr| !pr.open)
            || members.windows(2).any(|pair| pair[1].base != pair[0].head)
        {
            return Err(Self::refuse(
                "Pull requests must form a stack, where each PR's base ref is the previous PR's head ref",
            ));
        }
        *self.stacks.borrow_mut() += 1;
        let stack = *self.stacks.borrow();
        for pr in self.prs.borrow_mut().iter_mut() {
            if pull_requests.contains(&pr.number) {
                pr.stack = Some(stack);
            }
        }
        self.log.borrow_mut().push(format!("stack {stack} = {pull_requests:?}"));
        Ok(stack)
    }

    fn add_to_stack(&self, stack: u64, pull_requests: &[u64]) -> Result<(), ForgeError> {
        let top = self
            .prs
            .borrow()
            .iter()
            .rfind(|pr| pr.stack == Some(stack))
            .cloned()
            .ok_or_else(|| ForgeError::NotFound("Not Found".into()))?;
        let mut below = top.head;
        for number in pull_requests {
            let pr = self.pr(*number);
            if pr.stack.is_some() || !pr.open || pr.base != below {
                return Err(Self::refuse("the pull requests can't be appended to the stack"));
            }
            below = pr.head;
        }
        for pr in self.prs.borrow_mut().iter_mut() {
            if pull_requests.contains(&pr.number) {
                pr.stack = Some(stack);
            }
        }
        self.log.borrow_mut().push(format!("stack {stack} += {pull_requests:?}"));
        Ok(())
    }

    fn unstack(&self, stack: u64) -> Result<Vec<u64>, ForgeError> {
        let queued = self.queued.borrow();
        let mut kept = Vec::new();
        for pr in self.prs.borrow_mut().iter_mut() {
            if pr.stack == Some(stack) && pr.open {
                if queued.contains(&pr.number) {
                    kept.push(pr.number);
                } else {
                    pr.stack = None;
                }
            }
        }
        self.log.borrow_mut().push(format!("unstack {stack}"));
        Ok(kept)
    }
}

/// The model's pull requests as the open-PR query would answer them.
fn model_prs(model: &ModelGitHub<'_>) -> RepoPrState {
    let prs = model.prs.borrow();
    let seats: Vec<Option<StackSeat>> = prs
        .iter()
        .map(|pr| {
            let stack = pr.stack?;
            let members: Vec<&ModelPr> =
                prs.iter().filter(|other| other.stack == Some(stack)).collect();
            Some(StackSeat {
                number: stack,
                position: members.iter().position(|m| m.number == pr.number)? as u32 + 1,
                size: members.len() as u32,
                base: "main".into(),
            })
        })
        .collect();
    // Each pull request's head is the commit its branch stands on.
    let branches = model.branches.borrow();
    pr_state(
        prs.iter()
            .zip(seats)
            .filter(|(pr, _)| pr.open)
            .map(|(pr, stack)| PrSummary {
                stack,
                head_commit: branches
                    .get(&pr.head)
                    .map_or_else(|| "feedface".to_owned(), |at| format!("c{at}")),
                ..open_pr(pr.number, &pr.head, &pr.base)
            })
            .collect(),
        false,
    )
}

/// main(m) ── b1 (profile) ── a1 (auth, @): the two-PR stack after
/// its changes swapped places. Both branches have to be pushed.
fn swapped_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("a1", "auth: login", NodeKind::WorkingCopy, &["b1"], &["auth"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["m"], &["profile"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Diverged, false),
            bookmark("profile", "b1", SyncState::Diverged, false),
        ],
    )
}

fn retargets_and_pushes(plan: &SubmitPlan) -> Vec<String> {
    plan.actions
        .iter()
        .filter_map(|action| match action {
            SubmitAction::RetargetPr { number, to_base, .. } => {
                Some(format!("retarget #{number}->{to_base}"))
            }
            SubmitAction::Push { bookmark, .. } => Some(format!("push {bookmark}")),
            SubmitAction::Unstack { stack, .. } => Some(format!("unstack {stack}")),
            SubmitAction::LinkStack {
                bookmarks,
                onto,
                above,
            } if above.is_empty() => Some(format!("link {bookmarks:?} onto {onto:?}")),
            SubmitAction::LinkStack {
                bookmarks,
                onto,
                above,
            } => Some(format!("link {bookmarks:?} onto {onto:?} with {above:?} above")),
            SubmitAction::CreatePr { bookmark, base, .. } => {
                Some(format!("open {bookmark}->{base}"))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_reorder_never_leaves_a_pull_request_inside_its_base() {
    // Reproduced on GitHub: #1 auth -> main and #7 profile -> auth,
    // then profile moved below auth. Pushed with #7 still based on
    // auth, GitHub closed #7 as merged within two seconds: auth's new
    // commit contains profile's.
    let local = swapped_snapshot();
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "old-a"), ("profile", "old-b")],
        &[(1, "auth", "main"), (7, "profile", "auth")],
    );
    let plan = plan_submit(
        &local,
        &model_prs(&github),
        &forge_repo(),
        &by_bookmark("auth"),
        &github,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    // #7 moves to trunk before anything is pushed (and stays there:
    // trunk is its new base); #1 moves onto profile afterwards.
    assert_eq!(
        retargets_and_pushes(&plan),
        ["retarget #7->main", "push profile", "push auth", "retarget #1->profile"]
    );

    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(github.pr(7).open && github.pr(1).open, "{:?}", github.log);
    assert_eq!(github.pr(7).base, "main");
    assert_eq!(github.pr(1).base, "profile");

    // The order this replaced, on the same GitHub: push, then retarget.
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "old-a"), ("profile", "old-b")],
        &[(1, "auth", "main"), (7, "profile", "auth")],
    );
    github
        .push_bookmarks(&["profile".to_owned(), "auth".to_owned()], "origin")
        .unwrap();
    assert!(github.pr(7).merged, "the model closes it, as GitHub did");
    assert!(github.update_pr_base(7, "main").is_err());
}

#[test]
fn a_base_that_moves_between_branches_parks_on_trunk_in_between() {
    // main ── a (#1) ── b (#2) ── c (#3) became main ── a ── c ── b.
    let local = snapshot(
        vec![
            node("b1", "b", NodeKind::WorkingCopy, &["c1"], &["b"]),
            node("c1", "c", NodeKind::Mutable, &["a1"], &["c"]),
            node("a1", "a", NodeKind::Mutable, &["m"], &["a"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("a", "a1", SyncState::Synced, false),
            bookmark("b", "b1", SyncState::Diverged, false),
            bookmark("c", "c1", SyncState::Diverged, false),
        ],
    );
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("a", "a1"), ("b", "old-b"), ("c", "old-c")],
        &[(1, "a", "main"), (2, "b", "a"), (3, "c", "b")],
    );
    let plan = plan_submit(
        &local,
        &model_prs(&github),
        &forge_repo(),
        &by_bookmark("b"),
        &github,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    assert_eq!(
        retargets_and_pushes(&plan),
        [
            "retarget #3->main",
            "retarget #2->main",
            "push c",
            "push b",
            "retarget #3->a",
            "retarget #2->c",
        ]
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("while the branches are pushed")),
        "{:?}",
        plan.warnings
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!((1..=3).all(|n| github.pr(n).open), "{:?}", github.log);
    assert_eq!(
        (github.pr(2).base, github.pr(3).base),
        ("c".to_owned(), "a".to_owned())
    );
}

#[test]
fn a_retarget_with_nothing_to_push_goes_straight_to_its_base() {
    // Same shape on both sides, one base wrong on GitHub: no branch
    // moves, so nothing can end up inside anything.
    let local = synced_pair();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "stale")],
        false,
    );
    let plan = plan_submit(
        &local,
        &prs,
        &forge_repo(),
        &by_bookmark("profile"),
        &NoComments,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    assert_eq!(retargets_and_pushes(&plan), ["retarget #7->auth"]);
}

// ---- GitHub's own stacks ----

/// main(m) ── a1 (auth) ── b1 (profile, @), both pushed and in sync.
fn synced_pair() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    )
}

fn plan_on(
    local: &RepoSnapshot,
    github: &ModelGitHub<'_>,
    head: &str,
    stack: StackLink,
) -> SubmitPlan {
    plan_submit(
        local,
        &model_prs(github),
        &forge_repo(),
        &by_bookmark(head),
        github,
        None,
        &SubmitOptions {
            stack,
            draft: false,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn a_chain_becomes_a_github_stack_only_when_asked() {
    let local = synced_pair();
    let branches = [("main", "m"), ("auth", "a1"), ("profile", "b1")];
    let chain = [(1, "auth", "main"), (7, "profile", "auth")];

    // Left alone, a plain chain stays one.
    let github = ModelGitHub::new(&local, &branches, &chain);
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);

    // Asked: linked, as the last step, bottom first.
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    assert_eq!(
        plan.actions.last(),
        Some(&SubmitAction::LinkStack {
            bookmarks: vec!["auth".into(), "profile".into()],
            onto: None,
            above: vec![],
        })
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 7]);
    assert_eq!(
        outcome.steps.last().unwrap().detail.as_deref(),
        Some("Linked #1 and #7 as GitHub stack 90")
    );

    // From then on nothing needs asking, and nothing needs doing.
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);

    // Asked to let go: the stack is dissolved, the chain stays.
    let plan = plan_on(&local, &github, "profile", StackLink::Unlink);
    assert_eq!(retargets_and_pushes(&plan), ["unstack 90"]);
    execute_submit(&plan, &github, &github).unwrap();
    assert!(github.stack_of(90).is_empty());
    assert_eq!(github.pr(7).base, "auth");
}

/// main(m) ── a1 (auth) ── b1 (profile, @), neither pushed yet.
fn unpublished_pair() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::LocalOnly, false),
            bookmark("profile", "b1", SyncState::LocalOnly, false),
        ],
    )
}

fn link_steps(plan: &SubmitPlan) -> Vec<String> {
    retargets_and_pushes(plan)
        .into_iter()
        .filter(|step| step.starts_with("link") || step.starts_with("unstack"))
        .collect()
}

#[test]
fn the_setting_stands_in_only_for_a_publish_that_was_not_told() {
    let told = |stack| SubmitOptions {
        stack,
        draft: false,
        ..Default::default()
    };
    // Off, nothing changes.
    assert_eq!(told(StackLink::Follow).under_setting(false).stack, StackLink::Follow);
    // On, a publish that was told nothing links new stacks.
    assert_eq!(told(StackLink::Follow).under_setting(true).stack, StackLink::LinkNew);
    // What this publish was told wins, both ways.
    for (stack, on) in [
        (StackLink::Link, false),
        (StackLink::Link, true),
        (StackLink::Unlink, false),
        (StackLink::Unlink, true),
    ] {
        assert_eq!(told(stack).under_setting(on).stack, stack);
    }
}

#[test]
fn under_the_setting_the_publish_that_opens_a_pull_request_links_the_chain() {
    // Nothing published yet. Not told and with no setting, the two
    // pull requests are opened as a plain chain.
    let local = unpublished_pair();
    let github = ModelGitHub::new(&local, &[("main", "m")], &[]);
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);

    // Under the setting the same publish links them, as its last step.
    let plan = plan_on(&local, &github, "profile", StackLink::LinkNew);
    assert_eq!(
        plan.actions.last(),
        Some(&SubmitAction::LinkStack {
            bookmarks: vec!["auth".into(), "profile".into()],
            onto: None,
            above: vec![],
        })
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 2]);

    // It is a GitHub stack from then on, and follows the chain as one
    // does: a third segment joins from the top.
    let local = snapshot(
        vec![
            node("c1", "search: index", NodeKind::WorkingCopy, &["b1"], &["search"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
            bookmark("search", "c1", SyncState::LocalOnly, false),
        ],
    );
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "a1"), ("profile", "b1")],
        &[(1, "auth", "main"), (2, "profile", "auth")],
    )
    .stacked(&[1, 2]);
    let plan = plan_on(&local, &github, "search", StackLink::LinkNew);
    assert_eq!(link_steps(&plan), ["link [\"search\"] onto Some(90)"]);
}

#[test]
fn under_the_setting_a_plain_chain_that_only_changes_stays_plain() {
    // Both pull requests exist and were never linked: a chain from
    // before the setting, or one that was dissolved on purpose.
    let local = synced_pair();
    let branches = [("main", "m"), ("auth", "a1"), ("profile", "b1")];
    let github =
        ModelGitHub::new(&local, &branches, &[(1, "auth", "main"), (7, "profile", "auth")]);
    let plan = plan_on(&local, &github, "profile", StackLink::LinkNew);
    assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);

    // The same chain gains a segment: the publish that opens its pull
    // request links all three.
    let local = snapshot(
        vec![
            node("c1", "search: index", NodeKind::WorkingCopy, &["b1"], &["search"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
            bookmark("search", "c1", SyncState::LocalOnly, false),
        ],
    );
    let github =
        ModelGitHub::new(&local, &branches, &[(1, "auth", "main"), (7, "profile", "auth")]);
    let plan = plan_on(&local, &github, "search", StackLink::LinkNew);
    assert_eq!(
        link_steps(&plan),
        ["link [\"auth\", \"profile\", \"search\"] onto None"]
    );
    // A publish told not to still wins over the setting.
    let plan = plan_on(&local, &github, "search", StackLink::Unlink);
    assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);

    // One pull request is not a stack, and the setting does not say
    // so each time one is opened.
    let local = snapshot(
        vec![
            node("a1", "auth: login", NodeKind::WorkingCopy, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::LocalOnly, false),
        ],
    );
    let github = ModelGitHub::new(&local, &[("main", "m")], &[]);
    let plan = plan_on(&local, &github, "auth", StackLink::LinkNew);
    assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn a_repository_without_github_stacks_keeps_a_plain_chain_under_the_setting() {
    let local = unpublished_pair();

    // The setting is on, and this repository has no stacks. The
    // publish goes through; its last step says what was left out.
    let github = ModelGitHub::new(&local, &[("main", "m")], &[]);
    github.no_stacks.set(true);
    let plan = plan_on(&local, &github, "profile", StackLink::LinkNew);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let last = outcome.steps.last().unwrap();
    assert_eq!(last.status, SubmitStepStatus::Done);
    assert_eq!(
        last.detail.as_deref(),
        Some(
            "acme/widgets on github.example does not offer GitHub's stacked pull \
             requests; the pull requests stay a plain chain"
        )
    );
    assert!(github.pr(1).open && github.pr(2).open);
    assert_eq!(github.pr(2).base, "auth");

    // Asked for on this publish, the same answer is a failure to do
    // what was asked.
    let github = ModelGitHub::new(&local, &[("main", "m")], &[]);
    github.no_stacks.set(true);
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    assert_eq!(outcome.steps.last().unwrap().status, SubmitStepStatus::Failed);
}

#[test]
fn new_pull_requests_join_the_stack_from_the_top() {
    // auth and profile are stack 90; a third segment is new.
    let local = snapshot(
        vec![
            node("c1", "search: index", NodeKind::WorkingCopy, &["b1"], &["search"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
            bookmark("search", "c1", SyncState::LocalOnly, false),
        ],
    );
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "a1"), ("profile", "b1")],
        &[(1, "auth", "main"), (7, "profile", "auth")],
    )
    .stacked(&[1, 7]);

    let plan = plan_on(&local, &github, "search", StackLink::Follow);
    assert_eq!(
        retargets_and_pushes(&plan),
        ["push search", "open search->profile", "link [\"search\"] onto Some(90)"]
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 7, 8]);
}

#[test]
fn a_stack_that_changes_shape_is_dissolved_and_linked_again() {
    // Stack 90 is #1 auth, #7 profile; the two swapped places here.
    let local = swapped_snapshot();
    let before = || {
        ModelGitHub::new(
            &local,
            &[("main", "m"), ("auth", "old-a"), ("profile", "old-b")],
            &[(1, "auth", "main"), (7, "profile", "auth")],
        )
        .stacked(&[1, 7])
    };
    let github = before();
    let plan = plan_on(&local, &github, "auth", StackLink::Follow);
    assert_eq!(
        retargets_and_pushes(&plan),
        [
            // GitHub refuses a retarget inside a stack, and has no
            // reorder: out of the stack first.
            "unstack 90",
            "retarget #7->main",
            "push profile",
            "push auth",
            "retarget #1->profile",
            // And back in, in the new order, as the last step.
            "link [\"profile\", \"auth\"] onto None",
        ]
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(github.pr(1).open && github.pr(7).open, "{:?}", github.log);
    assert_eq!(github.stack_of(91), [1, 7]);
    assert_eq!((github.pr(7).base, github.pr(1).base), ("main".into(), "profile".into()));

    // Without leaving the stack first, GitHub refuses the first
    // retarget and nothing is pushed.
    let github = before();
    let mut stuck = plan.clone();
    stuck.actions.retain(|a| !matches!(a, SubmitAction::Unstack { .. }));
    let outcome = execute_submit(&stuck, &github, &github).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("part of a stack"));
    assert!(!github.log.borrow().iter().any(|l| l.starts_with("push")));
}

/// The same change of shape with someone else's pull request on top
/// of the chain. Asked for a GitHub stack, the link that follows the
/// dissolve takes it in, like a first link does; kept in step only,
/// the stack is linked again as it was, without it.
#[test]
fn a_stack_that_is_linked_again_takes_theirs_in_only_when_asked() {
    let local = swapped_snapshot();
    let before = || {
        ModelGitHub::new(
            &local,
            &[("main", "m"), ("auth", "old-a"), ("profile", "old-b"), ("their-top", "t9")],
            &[(1, "auth", "main"), (7, "profile", "auth"), (9, "their-top", "auth")],
        )
        .stacked(&[1, 7])
    };
    let github = before();
    let plan = plan_on(&local, &github, "auth", StackLink::Follow);
    assert_eq!(
        link_steps(&plan),
        ["unstack 90", "link [\"profile\", \"auth\"] onto None"]
    );

    let plan = plan_on(&local, &github, "auth", StackLink::Link);
    assert_eq!(
        link_steps(&plan),
        ["unstack 90", "link [\"profile\", \"auth\"] onto None with [9] above"]
    );
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.starts_with("#9 sits on top of this chain and is someone else's")),
        "{:?}",
        plan.warnings
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(91), [1, 7, 9]);
    assert!(github.pr(9).open, "{:?}", github.log);
}

#[test]
fn linking_needs_two_pull_requests_and_says_so() {
    let local = snapshot(
        vec![
            node("a1", "auth: login", NodeKind::WorkingCopy, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
        ],
    );
    let github = ModelGitHub::new(&local, &[("main", "m"), ("auth", "a1")], &[(1, "auth", "main")]);
    let plan = plan_on(&local, &github, "auth", StackLink::Link);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    assert!(
        plan.warnings.iter().any(|w| w.contains("at least two pull requests")),
        "{:?}",
        plan.warnings
    );
}

/// main(m) ── a1 (auth) ── x1 (extra, new) ── b1 (profile, @): a
/// segment wedged in below profile.
fn wedged_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["x1"], &["profile"]),
            node("x1", "extra: wedge", NodeKind::Mutable, &["a1"], &["extra"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("extra", "x1", SyncState::LocalOnly, false),
            bookmark("profile", "b1", SyncState::Diverged, false),
        ],
    )
}

#[test]
fn a_stack_that_goes_on_above_the_published_head_keeps_what_is_above() {
    // Stack 90 is auth, profile, search on GitHub. Publishing through
    // "profile" with a new base for it has to rebuild the stack, and
    // search, which this publish does not reach, still sits on
    // profile: it goes back in on top.
    let local = wedged_snapshot();
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "a1"), ("profile", "old-b"), ("search", "old-c")],
        &[(1, "auth", "main"), (7, "profile", "auth"), (9, "search", "profile")],
    )
    .stacked(&[1, 7, 9]);
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert_eq!(
        retargets_and_pushes(&plan),
        [
            "unstack 90",
            "retarget #7->main",
            "push extra",
            "push profile",
            "open extra->auth",
            "retarget #7->extra",
            "link [\"auth\", \"extra\", \"profile\"] onto None with [9] above",
        ]
    );
    // "search" is no bookmark here: #9 is someone else's, and the plan
    // says, by number, what this publish does around it. (The model's
    // pull requests have no author; with one the plan names it too.)
    let about_9: Vec<&String> = plan.warnings.iter().filter(|w| w.contains("#9")).collect();
    assert_eq!(
        about_9,
        [
            "#9 (\u{201c}search\u{201d}) is someone else's pull request on \u{201c}profile\u{201d}, \
             and this push replaces commits under it: it shows the replaced commits as \
             its own until its branch is rebased. Nothing here pushes to \
             \u{201c}search\u{201d}: rebasing it is its author's to do",
            "#9 sits above this chain in GitHub stack 90: the stack is dissolved to \
             change shape and linked again with it back on top",
        ]
    );
    assert!(!plan.warnings.iter().any(|w| w.contains("leaves the stack")));
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(91), [1, 7, 9, 10]);
    assert_eq!(
        outcome.steps.last().unwrap().detail.as_deref(),
        Some("Linked #1, #10, #7 and #9 as GitHub stack 91")
    );
}

#[test]
fn a_stack_member_the_new_stack_cannot_hold_is_named_before_it_leaves() {
    // Stack 90 is auth, profile, search, and search sits on a branch
    // this chain no longer has under that name: GitHub's stack cannot
    // take it back, and the plan says so before anything runs.
    let local = wedged_snapshot();
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "a1"), ("profile", "old-b"), ("search", "old-c")],
        &[(1, "auth", "main"), (7, "profile", "auth"), (9, "search", "elsewhere")],
    )
    .stacked(&[1, 7, 9]);
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert_eq!(
        retargets_and_pushes(&plan).last().map(String::as_str),
        Some("link [\"auth\", \"extra\", \"profile\"] onto None")
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("#9 is in GitHub stack 90")
            && w.contains("leaves the stack")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn an_unstack_that_leaves_a_pull_request_behind_stops_the_publish() {
    // GitHub documents that a pull request queued to merge cannot
    // leave its stack: the answer then still lists it, open.
    let local = swapped_snapshot();
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "old-a"), ("profile", "old-b")],
        &[(1, "auth", "main"), (7, "profile", "auth")],
    )
    .stacked(&[1, 7]);
    github.queued.borrow_mut().push(1);
    let plan = plan_on(&local, &github, "auth", StackLink::Follow);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    let story = outcome.steps[0].detail.as_deref().unwrap();
    assert!(story.contains("GitHub kept #1 in stack 90"), "{story}");
    // Nothing was retargeted or pushed on the strength of a stack
    // that is only half dissolved.
    assert_eq!(github.log.borrow().as_slice(), ["unstack 90"]);
}

/// main(m) ── p1 ── q1 (lower) ── r1 (upper, @): a published chain
/// whose two bookmarks each moved up one commit. On the remote,
/// lower is still p1 and upper still q1.
fn slid_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("r1", "r", NodeKind::WorkingCopy, &["q1"], &["upper"]),
            node("q1", "q", NodeKind::Mutable, &["p1"], &["lower"]),
            node("p1", "p", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("lower", "q1", SyncState::Ahead, false),
            bookmark("upper", "r1", SyncState::Ahead, false),
        ],
    )
}

fn slid_github(local: &RepoSnapshot) -> ModelGitHub<'_> {
    ModelGitHub::new(
        local,
        &[("main", "m"), ("lower", "p1"), ("upper", "q1")],
        &[(1, "lower", "main"), (7, "upper", "lower")],
    )
}

#[test]
fn publishing_part_of_a_chain_never_swallows_the_pull_request_above() {
    // Reproduced on GitHub (R7a): with only "lower" pushed, its branch
    // lands on the commit #7 still has as its head, and GitHub closes
    // #7 as merged into "lower".
    let local = slid_snapshot();
    let github = slid_github(&local);
    let plan = plan_on(&local, &github, "lower", StackLink::Follow);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(
        plan.blockers[0].contains("GitHub would close #7 as merged")
            && plan.blockers[0].contains("publish through \u{201c}upper\u{201d}"),
        "{:?}",
        plan.blockers
    );
    assert!(execute_submit(&plan, &github, &github).is_err());
    assert!(github.log.borrow().is_empty());

    // What the refused push would have done, on the same GitHub.
    github.push_bookmarks(&["lower".to_owned()], "origin").unwrap();
    assert!(github.pr(7).merged, "{:?}", github.log);
}

#[test]
fn a_slide_parks_the_pull_request_its_push_would_swallow() {
    // The whole chain is published, so #7's own branch moves too. On
    // GitHub that was enough when both branches arrived (R7b). It is
    // not when only one does, and a push of several branches is not
    // atomic. So #7 points at trunk while the branches move.
    let local = slid_snapshot();
    let github = slid_github(&local);
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        retargets_and_pushes(&plan),
        ["retarget #7->main", "push lower", "push upper", "retarget #7->lower"]
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(github.pr(1).open && github.pr(7).open, "{:?}", github.log);
    assert_eq!(github.pr(7).base, "lower");

    // A push that goes through for "lower" and is refused for
    // "upper": #7 survives, and the failure says where it was left.
    let github = slid_github(&local);
    github.refused.borrow_mut().push("upper".to_owned());
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    assert!(github.pr(7).open, "{:?}", github.log);
    assert_eq!(github.pr(7).base, "main");
    let story = outcome
        .steps
        .iter()
        .find(|step| step.status == SubmitStepStatus::Failed)
        .and_then(|step| step.detail.as_deref())
        .unwrap();
    assert!(
        story.contains("#7 is left pointing at \u{201c}main\u{201d}")
            && story.contains("publish again to finish"),
        "{story}"
    );
    // Without the parking, the same partial push closes it.
    let github = slid_github(&local);
    github.refused.borrow_mut().push("upper".to_owned());
    let _ = github.push_bookmarks(&["lower".to_owned(), "upper".to_owned()], "origin");
    assert!(github.pr(7).merged, "{:?}", github.log);

    // Publishing again after the failure finishes the job: #7 goes
    // back onto "lower" once its branch has moved.
    let github = slid_github(&local);
    github.update_pr_base(7, "main").unwrap();
    github.branches.borrow_mut().insert("lower".into(), "q1".into());
    github.log.borrow_mut().clear();
    let mut after = local.clone();
    after.bookmarks[1].sync = SyncState::Synced;
    let plan = plan_on(&after, &github, "upper", StackLink::Follow);
    assert_eq!(retargets_and_pushes(&plan), ["push upper", "retarget #7->lower"]);
}

#[test]
fn a_slide_inside_a_github_stack_leaves_the_stack_to_be_parked() {
    // GitHub refuses a retarget inside a stack, so the parking needs
    // the stack dissolved first and linked again afterwards.
    let local = slid_snapshot();
    let github = slid_github(&local).stacked(&[1, 7]);
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert_eq!(
        retargets_and_pushes(&plan),
        [
            "unstack 90",
            "retarget #7->main",
            "push lower",
            "push upper",
            "retarget #7->lower",
            "link [\"lower\", \"upper\"] onto None",
        ]
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(91), [1, 7]);
}

#[test]
fn a_publish_that_stops_after_dissolving_a_stack_says_it_is_not_linked_again() {
    let local = swapped_snapshot();
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("auth", "old-a"), ("profile", "old-b")],
        &[(1, "auth", "main"), (7, "profile", "auth")],
    )
    .stacked(&[1, 7]);
    github.refused.borrow_mut().push("auth".to_owned());
    let plan = plan_on(&local, &github, "auth", StackLink::Follow);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    let story = outcome
        .steps
        .iter()
        .find(|step| step.status == SubmitStepStatus::Failed)
        .and_then(|step| step.detail.as_deref())
        .unwrap();
    assert!(
        story.contains("GitHub stack 90 was dissolved for this publish and is not linked again")
            && story.contains("--stack"),
        "{story}"
    );
    // #7's new base is trunk, where the parking left it: nothing to
    // point back, and nothing said about it.
    assert!(!story.contains("left pointing at"), "{story}");
    assert!(github.stack_of(90).is_empty());
}

/// A base this publish does not push is, here, where the last fetch
/// left it. GitHub can have it somewhere else by now, at commits that
/// are not here: whether the branch pushed against it ends up inside
/// it cannot be told from this repository. (Seen with the real
/// backend: "lower" had gained a commit holding the very commit
/// "upper" was moved back to, and the push closed #7 as merged.)
#[test]
fn a_base_that_moved_on_github_since_the_fetch_stops_the_push_against_it() {
    // main(m) ── p1 (lower, in sync here) ── q1 (upper, moved back) ── r1.
    let local = snapshot(
        vec![
            node("r1", "r", NodeKind::WorkingCopy, &["q1"], &[]),
            node("q1", "q", NodeKind::Mutable, &["p1"], &["upper"]),
            node("p1", "p", NodeKind::Mutable, &["m"], &["lower"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("lower", "p1", SyncState::Synced, false),
            bookmark("upper", "q1", SyncState::Behind, false),
        ],
    );
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("lower", "p1"), ("upper", "r1")],
        &[(1, "lower", "main"), (7, "upper", "lower")],
    );
    // As far as the last fetch knows: fine, and "upper" is pushed.
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(retargets_and_pushes(&plan).contains(&"push upper".to_owned()));

    // GitHub has "lower" at a commit that is not here.
    let mut prs = model_prs(&github);
    for pr in prs.report.prs.iter_mut().filter(|pr| pr.number == 1) {
        pr.head_commit = "0ddba11feedface".into();
    }
    let moved = RepoPrState::new(prs.report, "o");
    let plan = plan_submit(
        &local,
        &moved,
        &forge_repo(),
        &by_bookmark("upper"),
        &github,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    assert!(
        plan.blockers.iter().any(|b| b.contains("\u{201c}lower\u{201d} is at 0ddba11f on GitHub and at cp1 here")
            && b.contains("GitHub would close #7 as merged")
            && b.contains("fetch")),
        "{:?}",
        plan.blockers
    );

    // "Not pushed" alone does not mean "where the fetch left it". A
    // base whose change came out empty (a rebase made it a no-op) is
    // not pushed either, and it has moved here: GitHub having it at
    // another commit says nothing then. (Seen on the sandbox, where
    // this stopped the publish that the rebase had been made for.)
    let mut emptied = local.clone();
    emptied.nodes[2].is_empty = true;
    emptied.bookmarks[1].sync = SyncState::Ahead;
    let plan = plan_submit(
        &emptied,
        &moved,
        &forge_repo(),
        &by_bookmark("upper"),
        &github,
        None,
        &SubmitOptions::default(),
    )
    .unwrap();
    assert!(
        !plan.blockers.iter().any(|b| b.contains("since the last fetch")),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn a_pull_request_head_brought_in_by_a_merge_is_seen_too() {
    // main(m) ── p1 ── l1 (lower, @), and l1 merges q1 in: the commit
    // #7 (upper, based on lower) has as its head. The stack walk goes
    // p1, l1 along first parents and never visits q1.
    let local = snapshot(
        vec![
            node("l1", "lower: merge q in", NodeKind::WorkingCopy, &["p1", "q1"], &["lower"]),
            node("q1", "q", NodeKind::Mutable, &["p1"], &["upper"]),
            node("p1", "p", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("lower", "l1", SyncState::Ahead, false),
            bookmark("upper", "q1", SyncState::Synced, false),
        ],
    );
    let github = ModelGitHub::new(
        &local,
        &[("main", "m"), ("lower", "p1"), ("upper", "q1")],
        &[(1, "lower", "main"), (7, "upper", "lower")],
    );
    let plan = plan_on(&local, &github, "lower", StackLink::Follow);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(plan.blockers[0].contains("GitHub would close #7 as merged"));
    // What the refused push would have done.
    github.push_bookmarks(&["lower".to_owned()], "origin").unwrap();
    assert!(github.pr(7).merged, "{:?}", github.log);

    // The same when that head is immutable here, as a tagged commit
    // is: it is still the commit GitHub would find inside "lower".
    let mut tagged = local.clone();
    tagged.nodes[1].kind = NodeKind::Immutable;
    tagged.nodes[1].tags = vec!["v1".to_owned()];
    let github = ModelGitHub::new(
        &tagged,
        &[("main", "m"), ("lower", "p1"), ("upper", "q1")],
        &[(1, "lower", "main"), (7, "upper", "lower")],
    );
    let plan = plan_on(&tagged, &github, "lower", StackLink::Follow);
    assert!(
        plan.blockers.iter().any(|b| b.contains("GitHub would close #7 as merged")),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn bookmarks_that_slid_down_are_parked_against_a_push_that_goes_half_through() {
    // main(m) ── p1 ── q1 ── r1. On GitHub lower is q1 and upper is
    // r1; here both moved down one commit. Pushed whole, nothing ends
    // up inside anything. But if the remote takes "upper" and refuses
    // "lower", upper's branch is the very commit lower's still is.
    let local = snapshot(
        vec![
            node("r1", "r", NodeKind::WorkingCopy, &["q1"], &[]),
            node("q1", "q", NodeKind::Mutable, &["p1"], &["upper"]),
            node("p1", "p", NodeKind::Mutable, &["m"], &["lower"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("lower", "p1", SyncState::Behind, false),
            bookmark("upper", "q1", SyncState::Behind, false),
        ],
    );
    let on_github = || {
        ModelGitHub::new(
            &local,
            &[("main", "m"), ("lower", "q1"), ("upper", "r1")],
            &[(1, "lower", "main"), (7, "upper", "lower")],
        )
    };
    let github = on_github();
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        retargets_and_pushes(&plan),
        ["retarget #7->main", "push lower", "push upper", "retarget #7->lower"]
    );
    github.refused.borrow_mut().push("lower".to_owned());
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    assert!(github.pr(7).open, "{:?}", github.log);
    assert_eq!(github.pr(7).base, "main");

    // Unparked, that push closes it.
    let github = on_github();
    github.refused.borrow_mut().push("lower".to_owned());
    let _ = github.push_bookmarks(&["lower".to_owned(), "upper".to_owned()], "origin");
    assert!(github.pr(7).merged, "{:?}", github.log);
    // And pushed whole it is fine either way.
    let github = on_github();
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(github.pr(1).open && github.pr(7).open);
    assert_eq!(github.pr(7).base, "lower");

    // Where "lower" stands on GitHub is known here through its pull
    // request. Without one there is nothing to compare with, and #7 is
    // parked because its base moves at all.
    let bare_base = || {
        ModelGitHub::new(
            &local,
            &[("main", "m"), ("lower", "q1"), ("upper", "r1")],
            &[(7, "upper", "lower")],
        )
    };
    let github = bare_base();
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let steps = retargets_and_pushes(&plan);
    let at = |step: &str| steps.iter().position(|s| s == step).unwrap_or_else(|| panic!("{steps:?}"));
    assert!(at("retarget #7->main") < at("push lower"), "{steps:?}");
    assert!(at("push upper") < at("retarget #7->lower"), "{steps:?}");
    github.refused.borrow_mut().push("lower".to_owned());
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    assert!(github.pr(7).open, "{:?}", github.log);
    // Unparked, the same half-done push closes it.
    let github = bare_base();
    github.refused.borrow_mut().push("lower".to_owned());
    let _ = github.push_bookmarks(&["lower".to_owned(), "upper".to_owned()], "origin");
    assert!(github.pr(7).merged, "{:?}", github.log);
}

#[test]
fn a_partial_listing_never_plans_a_push_or_dissolves_a_stack() {
    let local = slid_snapshot();
    let github = slid_github(&local);
    let mut partial = model_prs(&github).report;
    partial.prs.retain(|pr| pr.number != 7);
    partial.truncated = true;
    let partial = RepoPrState::new(partial, "o");
    for stack in [StackLink::Follow, StackLink::Unlink] {
        let result = plan_submit(
            &local,
            &partial,
            &forge_repo(),
            &by_bookmark("lower"),
            &github,
            None,
            &SubmitOptions {
                stack,
                draft: false,
                ..Default::default()
            },
        );
        assert!(
            matches!(result, Err(ForgeError::Plan(reason)) if reason.contains("incomplete"))
        );
    }
    assert!(github.log.borrow().is_empty());

    // Once all pages are in, the dependent is known. Publishing up
    // through it parks it for the push and doesn't recreate it.
    let plan = plan_on(&local, &github, "upper", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(!plan
        .actions
        .iter()
        .any(|a| matches!(a, SubmitAction::CreatePr { .. })));
    assert_eq!(
        retargets_and_pushes(&plan),
        ["retarget #7->main", "push lower", "push upper", "retarget #7->lower"]
    );
    // With "upper" refused, the push that would have closed #7 leaves
    // it open.
    github.log.borrow_mut().clear();
    github.refused.borrow_mut().push("upper".to_owned());
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(outcome.failed);
    assert!(github.pr(7).open, "{:?}", github.log);
}

/// main(m) ── a1 (auth) ── b1 (profile) ── t1 (their-fix, @): the
/// pair with #9 by kim on top of it, taken over. `their-fix` reads
/// `sync` against its remote.
fn pair_with_taken_over(sync: SyncState) -> (RepoSnapshot, RepoPrState) {
    let mut snap = snapshot(
        vec![
            node("t1", "their fix", NodeKind::WorkingCopy, &["b1"], &["their-fix"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["a1"], &["profile"]),
            node("a1", "auth: login", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
            bookmark("their-fix", "t1", sync, false),
        ],
    );
    snap.taken_over = vec![TakenOver {
        bookmark: "their-fix".into(),
        remote: "origin".into(),
        number: 9,
        author: Some("kim".into()),
    }];
    let pushed_at = |pr: PrSummary, commit: &str| PrSummary {
        head_commit: commit.into(),
        ..pr
    };
    let prs = pr_state(
        vec![
            pushed_at(text_pr(1, "auth", "main", "auth: login", ""), "ca1"),
            pushed_at(text_pr(7, "profile", "auth", "profile: avatars", ""), "cb1"),
            // Theirs, with a title and a body of their own.
            PrSummary {
                title: "A fix, as its author called it".into(),
                body: Some("Their own words.".into()),
                ..their_pr(
                    9,
                    "their-fix",
                    "profile",
                    "kim",
                    if sync == SyncState::Synced { "ct1" } else { "0ldt1" },
                )
            },
        ],
        false,
    );
    (snap, prs)
}

fn about_taking_over(plan: &SubmitPlan) -> Vec<&str> {
    plan.warnings
        .iter()
        .map(String::as_str)
        .filter(|w| w.contains("taken over") || w.contains("someone else"))
        .collect()
}

/// Taken over, their pull request is a segment like any other, and
/// the plan carries whose it is. A publish that pushes its branch
/// names the pull request and its author before anything runs; one
/// that does not push it has nothing to say.
#[test]
fn a_publish_that_pushes_a_taken_over_branch_says_whose_it_is() {
    let kim = TakenOver {
        bookmark: "their-fix".into(),
        remote: "origin".into(),
        number: 9,
        author: Some("kim".into()),
    };
    // In step with its remote: a segment, marked, and nothing pushed.
    let (snap, prs) = pair_with_taken_over(SyncState::Synced);
    let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments
            .iter()
            .map(|s| (s.bookmark.as_str(), s.pr.as_ref().map(|pr| pr.number), s.taken_over.clone()))
            .collect::<Vec<_>>(),
        [
            ("auth", Some(1), None),
            ("profile", Some(7), None),
            ("their-fix", Some(9), Some(kim.clone())),
        ]
    );
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    assert!(about_taking_over(&plan).is_empty(), "{:?}", plan.warnings);
    // The pull request stays its author's: the title and the body
    // they wrote are not Jiji's to rewrite.
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, SubmitAction::UpdatePrText { number: 9, .. })),
        "{:?}",
        plan.actions
    );

    // Changed here: the push is named for what it is.
    for sync in [SyncState::Ahead, SyncState::Diverged] {
        let (snap, prs) = pair_with_taken_over(sync);
        let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
        assert_eq!(retargets_and_pushes(&plan), ["push their-fix"]);
        assert_eq!(
            about_taking_over(&plan),
            ["This pushes \u{201c}their-fix\u{201d} (#9 by @kim, taken over): a branch someone \
              else made. The push goes through only if the branch is where the last fetch \
              saw it, so nothing pushed there since is overwritten"]
        );
    }

    // A push of the user's own branches says nothing about theirs.
    let (mut snap, prs) = pair_with_taken_over(SyncState::Synced);
    snap.bookmarks[2] = bookmark("profile", "b1", SyncState::Ahead, false);
    let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
    assert_eq!(retargets_and_pushes(&plan), ["push profile"]);
    assert!(about_taking_over(&plan).is_empty(), "{:?}", plan.warnings);

    // A record for another pull request is a name used again: the
    // branch this bookmark has now is the user's own.
    let (mut snap, prs) = pair_with_taken_over(SyncState::Ahead);
    snap.taken_over[0].number = 12;
    let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
    assert_eq!(retargets_and_pushes(&plan), ["push their-fix"]);
    assert_eq!(plan.segments[2].taken_over, None);
    assert!(about_taking_over(&plan).is_empty(), "{:?}", plan.warnings);
}

/// A taken-over bookmark that reads as conflicted is what a fetch
/// leaves when its author pushed to it again after it was changed
/// here. The refusal says that, and what to do.
#[test]
fn a_conflicted_taken_over_bookmark_says_its_author_pushed_again() {
    let (mut snap, prs) = pair_with_taken_over(SyncState::Diverged);
    snap.conflicts
        .push(ConflictItem::bookmark("their-fix", vec![]));
    let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
    assert_eq!(
        plan.blockers,
        ["\u{201c}their-fix\u{201d} is conflicted: it is #9 by @kim's branch, taken over, and \
          it was pushed to again after it was changed here. Their new commits are on \
          their-fix@origin, built on the branch as it was before. Rebase them onto \
          \u{201c}their-fix\u{201d} as it is here, point \u{201c}their-fix\u{201d} at the \
          result, abandon the earlier copies their push brought back (they read as \
          divergent), and publish again"]
    );
}

/// The remote refuses a push of a branch that moved since the last
/// fetch. `refusal` is the backend's sentence for it.
struct Refusing(&'static str);

impl SubmitVcs for Refusing {
    fn push_bookmarks(&self, _: &[String], _: &str) -> Result<String, BackendError> {
        Err(BackendError::MutationFailed(self.0.into()))
    }
    fn create_bookmark(&self, name: &str, _: &str) -> Result<String, BackendError> {
        Ok(format!("Created bookmark {name}"))
    }
}

/// Every push carries a lease, so a commit its author pushed after
/// the last fetch is never overwritten. When that is why the push
/// was refused, the step says so: who pushed, that nothing of theirs
/// was lost, and what to do. Any other failure reads as it did.
#[test]
fn a_refused_push_of_a_taken_over_branch_says_who_pushed_and_what_to_do() {
    let (snap, prs) = pair_with_taken_over(SyncState::Diverged);
    let plan = plan_through(&snap, &prs, "their-fix", StackLink::Follow);
    let push_detail = |vcs: &Refusing| -> String {
        let outcome = execute_submit(&plan, vcs, &StubForge::default()).unwrap();
        assert!(outcome.failed);
        let step = outcome
            .steps
            .iter()
            .find(|step| matches!(step.action, SubmitAction::Push { .. }))
            .expect("the plan pushes");
        assert_eq!(step.status, SubmitStepStatus::Failed);
        step.detail.clone().unwrap_or_default()
    };
    let moved = "their-fix moved on the remote since the last fetch; fetch, reconcile, and \
                 push again";
    assert_eq!(
        push_detail(&Refusing(moved)),
        format!(
            "Could not apply the change: {moved}. \u{201c}their-fix\u{201d} is #9 by @kim's \
             branch, taken over: it was pushed to again since the last fetch, and nothing \
             there was overwritten. Fetch: the new commits arrive beside yours, and \
             \u{201c}their-fix\u{201d} reads as conflicted until you have rebased their new \
             commits onto \u{201c}their-fix\u{201d} as it is here and pointed it at the \
             result. Then publish again"
        )
    );
    assert_eq!(
        push_detail(&Refusing("the remote hung up")),
        "Could not apply the change: the remote hung up"
    );
}

/// Asked to link the chain as a GitHub stack, a publish takes someone
/// else's pull requests that sit on top of it into the stack, and
/// says so by number and author: in a stack GitHub rebases their
/// branches after each merge below. Unasked, it never reaches for
/// them.
#[test]
fn asked_for_a_github_stack_takes_in_someone_elses_pull_requests_on_top() {
    let (snap, prs) = pair_with_others(SyncState::Synced);
    let plan = plan_through(&snap, &prs, "profile", StackLink::Link);
    assert_eq!(
        link_steps(&plan),
        ["link [\"auth\", \"profile\"] onto None with [9, 10] above"]
    );
    assert_eq!(
        plan.warnings
            .iter()
            .filter(|w| w.contains("GitHub stack"))
            .collect::<Vec<_>>(),
        ["#9 by @kim and #10 by @kim sit on top of this chain and are someone else's: they \
          go into the GitHub stack with it. In a stack GitHub rebases their branches itself \
          after each merge below, so they go on showing only their own changes; and their \
          bases cannot be changed while they are in the stack"]
    );
    // Left alone, or under the setting for new stacks: nothing of
    // theirs is touched.
    for unasked in [StackLink::Follow, StackLink::LinkNew] {
        let plan = plan_through(&snap, &prs, "profile", unasked);
        assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);
        assert!(!plan.warnings.iter().any(|w| w.contains("GitHub stack")), "{:?}", plan.warnings);
    }

    // One on top, said in the singular.
    let only_nine = pr_state(
        prs.report.prs.iter().filter(|pr| pr.number != 10).cloned().collect(),
        false,
    );
    let plan = plan_through(&snap, &only_nine, "profile", StackLink::Link);
    assert_eq!(
        link_steps(&plan),
        ["link [\"auth\", \"profile\"] onto None with [9] above"]
    );
    assert!(
        plan.warnings.iter().any(|w| w
            == "#9 by @kim sits on top of this chain and is someone else's: it goes into the \
                GitHub stack with it. In a stack GitHub rebases its branch itself after each \
                merge below, so it goes on showing only its own changes; and its base cannot \
                be changed while it is in the stack"),
        "{:?}",
        plan.warnings
    );
}

/// The setting that links new stacks is about the user's own chain.
/// A publish that opens a pull request under it links the chain, and
/// what is someone else's on top stays as it is: only a link that is
/// asked for outright reaches for theirs.
#[test]
fn the_setting_for_new_stacks_links_the_chain_and_never_takes_theirs_in() {
    let (snap, prs) = pair_with_others(SyncState::Synced);
    // `profile` has no pull request yet: this publish opens it, and
    // under the setting that makes the chain a stack.
    let opening = pr_state(
        prs.report
            .prs
            .iter()
            .filter(|pr| pr.head_branch != "profile")
            .cloned()
            .collect(),
        false,
    );
    let plan = plan_through(&snap, &opening, "profile", StackLink::LinkNew);
    assert_eq!(link_steps(&plan), ["link [\"auth\", \"profile\"] onto None"]);
    assert!(
        !plan.warnings.iter().any(|w| w.contains("on top of this chain")),
        "{:?}",
        plan.warnings
    );
    // Asked for outright, the same publish takes them in.
    let plan = plan_through(&snap, &opening, "profile", StackLink::Link);
    assert_eq!(
        link_steps(&plan),
        ["link [\"auth\", \"profile\"] onto None with [9, 10] above"]
    );
}

/// One branch can be the head of two open pull requests. A branch
/// that was taken over for one of them keeps that one in the plan,
/// with whose it is, whatever was opened from the branch since: the
/// newer one is not retargeted, and the push still says whose branch
/// it moves.
#[test]
fn a_taken_over_branch_is_published_for_the_pull_request_it_was_taken_over_for() {
    let (snap, prs) = pair_with_taken_over(SyncState::Ahead);
    // Newest first, as GitHub answers: #12, from the same branch, on
    // another base.
    let mut all = vec![their_pr(12, "their-fix", "main", "kim", "0ldt1")];
    all.extend(prs.report.prs.iter().cloned());
    let with_another = pr_state(all, false);
    assert_eq!(with_another.by_branch["their-fix"].number, 12);

    let plan = plan_through(&snap, &with_another, "their-fix", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let segment = plan.segments.iter().find(|s| s.bookmark == "their-fix").unwrap();
    assert_eq!(segment.pr.as_ref().map(|pr| pr.number), Some(9));
    assert_eq!(segment.taken_over.as_ref().map(|t| t.by_author()), Some("#9 by @kim".into()));
    assert!(
        !plan.actions.iter().any(|action| format!("{action:?}").contains("number: 12")),
        "{:?}",
        plan.actions
    );
    assert_eq!(about_taking_over(&plan).len(), 1, "{:?}", plan.warnings);

    // The pinned PR may be on the last page, well behind other PRs on its head.
    let mut many = with_another.report.clone();
    many.prs
        .splice(1..1, (100..200).map(|n| open_pr(n, "other", "main")));
    let full = RepoPrState::new(many, "o");
    let completed = plan_through(&snap, &full, "their-fix", StackLink::Follow);
    assert_eq!(completed.segments, plan.segments);
    assert_eq!(completed.actions, plan.actions);

    // The record is of a branch on one remote. Where it was taken
    // over from another one (a second GitHub repository with a
    // branch and a pull request of the same name and number), it
    // says nothing about this remote's pull requests: the branch has
    // the newest here, and no plan calls it taken over.
    let mut elsewhere = snap.clone();
    elsewhere.taken_over[0].remote = "upstream".into();
    let plan = plan_through(&elsewhere, &with_another, "their-fix", StackLink::Follow);
    let segment = plan.segments.iter().find(|s| s.bookmark == "their-fix").unwrap();
    assert_eq!(segment.pr.as_ref().map(|pr| pr.number), Some(12));
    assert_eq!(segment.taken_over, None);
    assert!(about_taking_over(&plan).is_empty(), "{:?}", plan.warnings);
    // The same where this remote's only pull request of that branch
    // has the recorded number: it is still not the one on record.
    let plan = plan_through(&elsewhere, &prs, "their-fix", StackLink::Follow);
    let segment = plan.segments.iter().find(|s| s.bookmark == "their-fix").unwrap();
    assert_eq!(segment.pr.as_ref().map(|pr| pr.number), Some(9));
    assert_eq!(segment.taken_over, None);
    assert!(about_taking_over(&plan).is_empty(), "{:?}", plan.warnings);
}

/// A change that is refused as divergent, while a branch that was
/// taken over reads as conflicted: the refusal says where the other
/// copy most likely came from.
#[test]
fn a_divergent_change_beside_a_conflicted_taken_over_branch_says_where_the_copy_is_from() {
    let (mut snap, prs) = pair_with_taken_over(SyncState::Diverged);
    snap.bookmarks[2].sync = SyncState::Ahead;
    snap.nodes[1].is_divergent = true;
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert_eq!(plan.blockers, ["b1 is divergent; resolve the divergence first"]);
    snap.conflicts.push(ConflictItem::bookmark("their-fix", vec![]));
    let plan = plan_through(&snap, &prs, "profile", StackLink::Follow);
    assert_eq!(
        plan.blockers,
        ["b1 is divergent; resolve the divergence first. The other copy may be an earlier \
          one that came back when \u{201c}their-fix\u{201d} (#9 by @kim) was pushed to \
          again: once that branch is brought together, abandon what is left of it"]
    );
}

/// A stack is one line, in one repository. What cannot go into it is
/// left where it is, and the chain is linked without it.
#[test]
fn what_cannot_sit_in_a_stack_on_top_of_the_chain_is_not_taken_in() {
    let (snap, prs) = pair_with_others(SyncState::Synced);
    let with = |change: &dyn Fn(&mut Vec<PrSummary>)| {
        let mut all = prs.report.prs.clone();
        change(&mut all);
        pr_state(all, false)
    };
    let just_the_pair = ["link [\"auth\", \"profile\"] onto None"];

    // From a fork: its branch is in another repository.
    let fork = with(&|all| all[2].head_owner = Some("kim".into()));
    let plan = plan_through(&snap, &fork, "profile", StackLink::Link);
    assert_eq!(link_steps(&plan), just_the_pair);
    assert!(!plan.warnings.iter().any(|w| w.contains("on top of this chain")), "{:?}", plan.warnings);

    // In a GitHub stack of its author's already: GitHub takes a pull
    // request into one stack only.
    let stacked = with(&|all| {
        all.truncate(3);
        all[2].stack = Some(StackSeat {
            number: 91,
            position: 1,
            size: 2,
            base: "profile".into(),
        });
    });
    let plan = plan_through(&snap, &stacked, "profile", StackLink::Link);
    assert_eq!(link_steps(&plan), just_the_pair);

    // Two that rest on the same branch: neither is the one on top.
    let two = with(&|all| all.push(their_pr(11, "their-other", "profile", "sam", "c0ffee11")));
    let plan = plan_through(&snap, &two, "profile", StackLink::Link);
    assert_eq!(link_steps(&plan), just_the_pair);

    // The line is taken as far as it is one: #9, and not the two
    // that rest on it.
    let forked_above = with(&|all| all.push(their_pr(11, "their-other", "their-top", "sam", "c0ffee11")));
    let plan = plan_through(&snap, &forked_above, "profile", StackLink::Link);
    assert_eq!(
        link_steps(&plan),
        ["link [\"auth\", \"profile\"] onto None with [9] above"]
    );

    // A chain that goes on above the published head: theirs on the
    // head is beside the chain, not on top of it.
    let on_auth = with(&|all| {
        all.truncate(2);
        all.push(their_pr(8, "their-mid", "auth", "sam", "c0ffee08"));
    });
    let plan = plan_through(&snap, &on_auth, "auth", StackLink::Link);
    assert!(link_steps(&plan).is_empty(), "{:?}", plan.actions);
    assert!(
        plan.warnings.iter().any(|w| w.contains("at least two pull requests")),
        "{:?}",
        plan.warnings
    );
}

/// The same against GitHub's rules: the link goes through with
/// theirs on top, one pull request of the user's own is enough for a
/// stack with theirs, and a stack that exists gets theirs added.
#[test]
fn taking_someone_elses_pull_request_into_a_stack_is_what_github_accepts() {
    let local = synced_pair();
    let branches = [
        ("main", "m"),
        ("auth", "a1"),
        ("profile", "b1"),
        ("their-top", "t9"),
        ("their-next", "t10"),
    ];
    let chain = [
        (1, "auth", "main"),
        (7, "profile", "auth"),
        (9, "their-top", "profile"),
        (10, "their-next", "their-top"),
    ];

    // A plain chain: one stack of all four, bottom first.
    let github = ModelGitHub::new(&local, &branches, &chain);
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 7, 9, 10]);
    assert_eq!(
        outcome.steps.last().unwrap().detail.as_deref(),
        Some("Linked #1, #7, #9 and #10 as GitHub stack 90")
    );
    // Linked, there is nothing more to ask for.
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);

    // The chain is a stack already, and theirs came afterwards: it is
    // added on top. Unasked, the stack is left as it is.
    let github = ModelGitHub::new(&local, &branches, &chain[..3]).stacked(&[1, 7]);
    let plan = plan_on(&local, &github, "profile", StackLink::Follow);
    assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    let plan = plan_on(&local, &github, "profile", StackLink::Link);
    assert_eq!(link_steps(&plan), ["link [] onto Some(90) with [9] above"]);
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 7, 9]);
    assert_eq!(
        outcome.steps.last().unwrap().detail.as_deref(),
        Some("Added #9 to GitHub stack 90")
    );

    // One pull request of the user's own, with theirs on top: two,
    // which is a stack.
    let lone = snapshot(
        vec![
            node("a1", "auth: login", NodeKind::WorkingCopy, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
        ],
    );
    let github = ModelGitHub::new(
        &lone,
        &[("main", "m"), ("auth", "a1"), ("their-top", "t9")],
        &[(1, "auth", "main"), (9, "their-top", "auth")],
    );
    let plan = plan_on(&lone, &github, "auth", StackLink::Link);
    assert_eq!(link_steps(&plan), ["link [\"auth\"] onto None with [9] above"]);
    assert!(
        !plan.warnings.iter().any(|w| w.contains("at least two pull requests")),
        "{:?}",
        plan.warnings
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(90), [1, 9]);
}

/// A pull request that is in a GitHub stack when it is taken over.
/// Added to the user's own stack above their pull requests, it is a
/// member like the others once its branch is a bookmark here, and a
/// publish has nothing to do. As the bottom of a stack of its
/// author's, built on the user's chain, it is now a part of that
/// chain: the next publish dissolves their stack and links the whole
/// chain, with what is still theirs back on top, and says so first.
#[test]
fn a_taken_over_pull_request_keeps_or_changes_its_github_stack_in_the_open() {
    let (local, _) = pair_with_taken_over(SyncState::Synced);
    let branches = [
        ("main", "m"),
        ("auth", "a1"),
        ("profile", "b1"),
        ("their-fix", "t1"),
        ("their-next", "t2"),
    ];
    let chain = [
        (1, "auth", "main"),
        (7, "profile", "auth"),
        (9, "their-fix", "profile"),
        (10, "their-next", "their-fix"),
    ];

    // In the user's own stack, above their pull requests.
    let github = ModelGitHub::new(&local, &branches, &chain[..3]).stacked(&[1, 7, 9]);
    for wanted in [StackLink::Follow, StackLink::Link] {
        let plan = plan_on(&local, &github, "their-fix", wanted);
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        assert!(retargets_and_pushes(&plan).is_empty(), "{:?}", plan.actions);
    }

    // The bottom of a stack of its author's, on the user's plain chain.
    let github = ModelGitHub::new(&local, &branches, &chain).stacked(&[9, 10]);
    let plan = plan_on(&local, &github, "their-fix", StackLink::Follow);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        link_steps(&plan),
        [
            "unstack 90",
            "link [\"auth\", \"profile\", \"their-fix\"] onto None with [10] above",
        ]
    );
    assert!(
        plan.warnings.iter().any(|w| w
            == "#10 sits above this chain in GitHub stack 90: the stack is dissolved to \
                change shape and linked again with it back on top"),
        "{:?}",
        plan.warnings
    );
    let outcome = execute_submit(&plan, &github, &github).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(github.stack_of(91), [1, 7, 9, 10]);
    // Told not to keep a GitHub stack, the publish only dissolves it.
    let github = ModelGitHub::new(&local, &branches, &chain).stacked(&[9, 10]);
    let plan = plan_on(&local, &github, "their-fix", StackLink::Unlink);
    assert_eq!(link_steps(&plan), ["unstack 90"]);
}
