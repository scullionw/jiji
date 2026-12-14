use super::*;
use crate::bisect::{Mark, Range, Step};
use std::fs;
#[cfg(unix)]
use std::{sync::atomic::AtomicBool, time::Duration};

fn history(n: usize) -> (tempfile::TempDir, JjBackend) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    pollster::block_on(Workspace::init_simple(&test_settings(), p, DEFAULT)).unwrap();
    let b = test_backend();
    for i in 0..=n {
        fs::write(p.join("version"), format!("{i}\n")).unwrap();
        let rev = b.refresh(p).unwrap().working_copy;
        b.describe(p, &rev, &format!("Version {i}")).unwrap();
        if i == 0 {
            b.create_bookmark(p, "stable", &rev).unwrap();
        }
        if i != n {
            b.new_change(p, &rev).unwrap();
        }
    }
    (dir, b)
}

#[cfg(unix)]
fn range() -> Range {
    Range::Between {
        good: "stable".into(),
        bad: "@".into(),
    }
}

#[cfg(unix)]
#[test]
fn automated_search_preserves_work_and_can_resume_from_a_previous_operation() {
    let (dir, b) = history(12);
    let p = dir.path();
    let old = b.open(p).unwrap();
    let mut session = b.bisect(p, &range(), None).unwrap();
    assert_eq!(session.total(), 12);
    let cancel = AtomicBool::new(false);
    let mut count = 0;
    while let Some(candidate) = session.current() {
        let checkout = session.checkout().unwrap();
        let folder = checkout.directory().to_owned();
        assert_eq!(checkout.id(), candidate.commit);
        assert_ne!(folder, p);
        assert!(!folder.join(".jj").exists());
        assert!(!folder.join("build").exists());
        let test = checkout
            .run(
                "touch build; echo $JIJI_BISECT_COMMIT; test $(cat version) -lt 7",
                Duration::from_secs(4),
                &cancel,
            )
            .unwrap();
        assert_eq!(test.output.trim(), candidate.commit);
        assert!(session.mark("wrong", Mark::Bad).is_err());
        session = session.mark(checkout.id(), test.mark.unwrap()).unwrap();
        drop(checkout);
        assert!(!folder.exists());
        count += 1;
        if count == 1 {
            assert_eq!(b.open(p).unwrap().operations[0].id, old.operations[0].id);
            assert_eq!(fs::read_to_string(p.join("version")).unwrap(), "12\n");
            fs::write(p.join("version"), "working copy changed\n").unwrap();
            b.refresh(p).unwrap();
            let saved = serde_json::to_string(session.checkpoint()).unwrap();
            let checkpoint = serde_json::from_str(&saved).unwrap();
            let restored = b.bisect(p, &range(), Some(&checkpoint)).unwrap();
            assert_eq!(restored.step(), session.step());
            session = restored;
        }
    }
    assert!(count <= 4, "{count} steps");
    let Step::Done { bad, uncertain } = session.step() else {
        panic!()
    };
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].title, "Version 7");
    assert!(uncertain.is_empty());
    assert_eq!(
        fs::read_to_string(p.join("version")).unwrap(),
        "working copy changed\n"
    );
    assert!(!p.join("build").exists());
    assert!(session.checkout().is_err());
}

#[test]
fn skip_back_and_refusal_to_reinterpret_bad_checkpoints_or_endpoints() {
    let (dir, b) = history(4);
    let p = dir.path();
    let input = Range::Revset("stable..@".into());
    for bad in [
        Range::Between {
            good: "@".into(),
            bad: "stable".into(),
        },
        Range::Between {
            good: "@".into(),
            bad: "@".into(),
        },
        Range::Between {
            good: "all()".into(),
            bad: "@".into(),
        },
        Range::Revset("none()".into()),
        Range::Revset("what???".into()),
    ] {
        assert!(b.bisect(p, &bad, None).is_err());
    }
    let mut s = b.bisect(p, &input, None).unwrap();
    let first = s.step().clone();
    assert!(s.back().is_err());
    s = s.mark(&s.current().unwrap().commit, Mark::Skip).unwrap();
    assert_eq!(s.back().unwrap().step(), &first);
    let mut forged = s.checkpoint().clone();
    forged.answers[0].0 = "00".repeat(20);
    assert!(b.bisect(p, &input, Some(&forged)).is_err());
    forged = s.checkpoint().clone();
    forged.fingerprint.clear();
    assert!(b.bisect(p, &input, Some(&forged)).is_err());
    while let Some(current) = s.current() {
        s = s.mark(&current.commit, Mark::Skip).unwrap();
    }
    let Step::Done { bad, uncertain } = s.step() else {
        panic!()
    };
    assert_eq!(bad[0].title, "Version 4");
    assert_eq!(uncertain.len(), 3);
}

#[cfg(unix)]
#[test]
fn abort_timeout_and_skip_never_silently_mark_a_revision_bad() {
    let (dir, b) = history(2);
    let p = dir.path();
    let s = b.bisect(p, &range(), None).unwrap();
    let checkout = s.checkout().unwrap();
    for (script, expected) in [
        ("exit 125", Some(Mark::Skip)),
        ("exit 126", None),
        ("exit 127", None),
        ("exit 128", None),
        ("exit 255", None),
        ("sh -c 'kill -TERM $$'; exit $?", None),
        ("exit 1", Some(Mark::Bad)),
        ("exit 124", Some(Mark::Bad)),
        ("sleep 20", None),
    ] {
        let result = checkout
            .run(script, Duration::from_millis(500), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(result.mark, expected);
    }
    assert!(checkout
        .run(
            "touch unexpected",
            Duration::from_millis(500),
            &AtomicBool::new(true)
        )
        .is_err());
    assert!(!checkout.directory().join("unexpected").exists());
}
