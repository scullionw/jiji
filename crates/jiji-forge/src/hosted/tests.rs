//! Real HTTP on loopback, with fake credentials and repositories. No API
//! endpoint override or unencrypted transport is available in the app.
use super::*;
use crate::test_support::{bookmark, node, snapshot};
use crate::MergeMethod;
use crate::{
    StackCommentSource, StackLink, SubmitAction, SubmitForge, SubmitHead, SubmitOptions, SubmitVcs,
};
use jiji_core::{
    snapshot::{GitRemote, NodeKind, SyncState},
    BackendError,
};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};

fn remote(service: ForgeProvider) -> &'static str {
    match service {
        GitLab => "git@gitlab.com:team/sub/project.git",
        CursorOrigin => "git@origin.cursor.com:team/project.git",
        Codeberg => "https://codeberg.org/team/project.git",
        GitHub => unreachable!(),
    }
}

const HEAD: &str = "cacacacacacacacacacacacacacacacacacacaca";
const TOP: &str = "cbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcb";

fn with_server(
    service: ForgeProvider,
    mut respond: impl FnMut(&str, &str, Value) -> (u16, &'static str, Value) + Send,
    check: impl FnOnce(&Hosted, &ForgeRepo),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let repo = crate::parse_forge_url("origin", remote(service)).unwrap();
    let mut client = Hosted::new(&repo, "dummy-test-token").unwrap();
    client.base = format!("http://{address}/");
    let complete = AtomicBool::new(false);
    std::thread::scope(|scope| {
        struct Stop<'a>(&'a AtomicBool, std::net::SocketAddr);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                let _ = TcpStream::connect(self.1);
            }
        }
        let _stop = Stop(&complete, address);
        let complete = &complete;
        scope.spawn(move || {
            for stream in listener.incoming() {
                if complete.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut args = request.split_whitespace();
                let method = args.next().unwrap();
                let path = args.next().unwrap();
                let mut authorization = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                    let (k, v) = line.split_once(':').unwrap();
                    if k.eq_ignore_ascii_case("authorization") {
                        authorization = v.trim().to_owned();
                    }
                    if k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse::<usize>().unwrap();
                    }
                }
                let expected = if service == Codeberg {
                    "token dummy-test-token"
                } else {
                    "Bearer dummy-test-token"
                };
                assert_eq!(authorization, expected);
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                let body = if length > 0 {
                    serde_json::from_slice(&payload).unwrap()
                } else {
                    Value::Null
                };
                let (status, headers, response) = respond(method, path, body);
                let raw = serde_json::to_string(&response).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} Response\r\nConnection: close\r\n\
                     Content-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{raw}",
                    raw.len()
                )
                .unwrap();
            }
        });
        check(&client, &repo);
    });
}

fn request(service: ForgeProvider, n: u64) -> Value {
    let (head, base, sha) = if n == 1 {
        ("auth", "main", HEAD)
    } else {
        ("profile", "auth", TOP)
    };
    if service == GitLab {
        json!({"state":"opened","iid":n,"title":head,"description":"contents","source_branch":head,"target_branch":base,
        "sha":sha,"source_project_id":1,"target_project_id":1,"author":{"username":"reader"},"detailed_merge_status":"mergeable",
        "head_pipeline":{"id":42,"status":"success","web_url":"https://gitlab.com/team/sub/project/-/pipelines/42"}})
    } else {
        json!({"number":if service==CursorOrigin{json!(n.to_string())}else{json!(n)},"state":"open","title":head,"body":"contents",
        "head":{"ref":head,"sha":sha,"repo_id":8},"base":{"ref":base,"repo_id":8},"mergeable":true,"user":{"login":"reader"}})
    }
}

fn ok(value: Value) -> (u16, &'static str, Value) {
    (200, "", value)
}

#[test]
fn gitlab_pagination_uses_project_local_numbers_and_excludes_forks() {
    with_server(
        GitLab,
        |method, path, _| {
            assert_eq!(method, "GET");
            if path == "/user" {
                return ok(json!({"username":"person"}));
            }
            assert!(path.starts_with("/projects/team%2Fsub%2Fproject/merge_requests"));
            if path.ends_with("&page=1") {
                let mut fork = request(GitLab, 2);
                fork["source_project_id"] = json!(3);
                return (200, "X-Next-Page: 2\r\n", json!([fork]));
            }
            if path.ends_with("&page=2") {
                return ok(json!([request(GitLab, 1)]));
            }
            if path.ends_with("/1/approvals") {
                return ok(
                    json!({"iid":1,"sha":HEAD,"approved":true,"approvals_left":0,
                    "approved_by":[{"user":{"id":8}}]}),
                );
            }
            assert!(path.ends_with("/1"));
            ok(request(GitLab, 1))
        },
        |client, repo| {
            assert_eq!(client.viewer().unwrap(), "person");
            let report = client.open_prs(repo).unwrap();
            assert_eq!(report.report.prs.len(), 2);
            assert_eq!(report.by_branch.len(), 1);
            assert_eq!(report.by_branch["auth"].checks, ChecksRollup::Passing);
            assert_eq!(report.by_branch["auth"].review, ReviewDecision::Approved);
            let detail = client.feedback(repo, 1).unwrap();
            assert_eq!(detail.checks[0].state, "SUCCESS");
            assert_eq!(
                detail.url,
                "https://gitlab.com/team/sub/project/-/merge_requests/1"
            );
        },
    );
}

#[test]
fn cursor_cursors_all_runs_and_mirror_guard() {
    with_server(
        CursorOrigin,
        |_, path, _| {
            if path.ends_with("/pulls/1") {
                return ok(json!({"pullRequest":request(CursorOrigin,1)}));
            }
            if path.contains("/check-runs?") {
                if path.contains("pageToken=next%2B1") {
                    return ok(json!({"checkRuns":[{"status":"in_progress","name":"build"}]}));
                }
                return ok(
                    json!({"checkRuns":[{"status":"completed","conclusion":"failure","name":"unit"}],"nextPageToken":"next+1"}),
                );
            }
            assert_eq!(path, "/repos/team/project");
            ok(json!({"mirror":{"status":"inbound"}}))
        },
        |client, repo| {
            let pr = client.pr(repo, 1).unwrap();
            assert_eq!(pr.checks, ChecksRollup::Pending);
            assert_eq!(client.feedback(repo, 1).unwrap().checks.len(), 2);
            assert!(client
                .open_prs(repo)
                .unwrap_err()
                .to_string()
                .contains("mirrors"));
        },
    );
}

#[test]
fn gitlab_requires_a_real_vote_and_respects_pending_reviews() {
    for (approvals, expected) in [
        (
            json!({"iid":1,"approved":true,"approved_by":[]}),
            ReviewDecision::None,
        ),
        (
            json!({"iid":1,"approved":false,"approvals_left":1,"approved_by":[{"user":{"id":7}}]}),
            ReviewDecision::ReviewRequired,
        ),
        (
            json!({"iid":1,"sha":TOP,"approved_by":[{"user":{"id":7}}]}),
            ReviewDecision::None,
        ),
        (
            json!({"iid":2,"approved_by":[{"user":{"id":7}}]}),
            ReviewDecision::None,
        ),
        (Value::Null, ReviewDecision::None),
    ] {
        with_server(
            GitLab,
            |_, path, _| {
                if path.ends_with("/1/approvals") {
                    return if approvals.is_null() {
                        (403, "", json!({}))
                    } else {
                        ok(approvals.clone())
                    };
                }
                assert!(path.ends_with("/merge_requests/1"));
                ok(request(GitLab, 1))
            },
            |client, repo| assert_eq!(client.pr(repo, 1).unwrap().review, expected),
        );
    }
}

#[test]
fn forgejo_reviews_follow_the_latest_live_vote_on_the_displayed_head() {
    for (last, expected) in [
        (json!([]), ReviewDecision::Approved),
        (
            json!([{"id":11,"user":{"id":1},"state":"APPROVED","commit_id":HEAD,"dismissed":true}]),
            ReviewDecision::None,
        ),
        (
            json!([{"id":12,"user":{"id":7},"state":"REQUEST_CHANGES"}]),
            ReviewDecision::ChangesRequested,
        ),
        (Value::Null, ReviewDecision::None),
    ] {
        with_server(
            Codeberg,
            |_, path, _| {
                if path.contains("/pulls?") {
                    return ok(json!([request(Codeberg, 1)]));
                }
                if path.ends_with("/pulls/1") {
                    return ok(request(Codeberg, 1));
                }
                if path.ends_with("/status") {
                    return ok(json!({"sha":"","total_count":0}));
                }
                if path.contains("/pulls/1/reviews?") {
                    if path.ends_with("page=1") {
                        return (
                            200,
                            "Link: </reviews?page=2>; rel=\"next\"\r\n",
                            json!([
                                {"id":5,"user":{"id":1},"state":"APPROVED","commit_id":HEAD},
                                {"id":3,"user":{"id":1},"state":"REQUEST_CHANGES"},
                                {"id":6,"user":{"id":2},"state":"APPROVED","commit_id":TOP},
                                {"id":7,"user":{"id":3},"state":"APPROVED","commit_id":HEAD,"stale":true},
                                {"id":8,"user":{"id":4},"state":"REQUEST_CHANGES","dismissed":true}
                            ]),
                        );
                    }
                    assert!(path.ends_with("page=2"));
                    return if last.is_null() {
                        (403, "", json!({}))
                    } else {
                        ok(last.clone())
                    };
                }
                ok(json!({}))
            },
            |client, repo| {
                assert_eq!(
                    client.open_prs(repo).unwrap().by_branch["auth"].review,
                    expected
                );
                assert_eq!(client.pr(repo, 1).unwrap().review, expected);
                let landing = client.bind(repo).pr_land_state(1, "main");
                if last.is_null() {
                    assert!(landing.is_err());
                } else {
                    let pr = landing.unwrap();
                    assert_eq!(pr.review, expected);
                    assert_eq!(
                        pr.merge_state == crate::MergeStateStatus::Blocked,
                        expected == ReviewDecision::ChangesRequested
                    );
                }
            },
        );
    }
}

#[test]
fn forgejo_drafts_are_not_conflicts_and_warnings_need_attention() {
    use crate::land::{classify_candidate, Mergeable, Readiness};
    let mut draft = true;
    with_server(
        Codeberg,
        |_, path, _| {
            if path.ends_with("/pulls/1") {
                let mut data = request(Codeberg, 1);
                data["mergeable"] = false.into();
                if draft {
                    data["title"] = "[WIP] auth".into();
                    draft = false;
                }
                return ok(data);
            }
            if path.contains("/reviews?") {
                return ok(json!([]));
            }
            if path.ends_with("/status") {
                return ok(json!({"sha":HEAD,"state":"warning","total_count":1,
                    "statuses":[{"context":"lint","status":"warning"}]}));
            }
            ok(json!({}))
        },
        |client, repo| {
            let project = client.bind(repo);
            let pr = project.pr_land_state(1, "main").unwrap();
            assert!(pr.is_draft);
            assert_eq!(pr.merge_state, crate::MergeStateStatus::Draft);
            assert_ne!(pr.mergeable, Mergeable::Conflicting);
            assert_eq!(pr.checks, ChecksRollup::Warning);
            let mut ready = pr;
            ready.is_draft = false;
            let Readiness::Blocked(reasons) =
                classify_candidate(1, &ready, "main", "main", &Default::default())
            else {
                panic!("a warning must stop auto-land");
            };
            assert!(reasons
                .iter()
                .any(|b| !b.wait && b.message.contains("warning")));
            let after = project.pr_land_state(1, "main").unwrap();
            assert_eq!(after.mergeable, Mergeable::Conflicting);
            assert_eq!(client.feedback(repo, 1).unwrap().checks[0].state, "WARNING");
        },
    );
}

#[test]
fn codeberg_only_accepts_a_blank_status_sha_for_an_explicitly_empty_result() {
    for (response, empty) in [
        (
            json!({"sha":"","state":"pending","total_count":0,"statuses":[]}),
            true,
        ),
        (json!({"sha":"","total_count":0,"statuses":null}), true),
        (json!({"sha":TOP,"total_count":0,"statuses":[]}), false),
        (json!({"sha":"","state":"success","statuses":[]}), false),
        (json!({"sha":"","total_count":1,"statuses":[]}), false),
        (
            json!({"sha":"","total_count":0,"statuses":[{"status":"success"}]}),
            false,
        ),
    ] {
        with_server(
            Codeberg,
            |_, path, _| {
                if path.ends_with("/pulls/1") {
                    return ok(request(Codeberg, 1));
                }
                if path.contains("/reviews?") {
                    return ok(json!([]));
                }
                if path.ends_with("/status") {
                    return ok(response.clone());
                }
                ok(json!({}))
            },
            |client, repo| {
                let state = client.bind(repo).pr_land_state(1, "main");
                if empty {
                    let pr = state.unwrap();
                    assert_eq!(pr.checks, ChecksRollup::None);
                    assert_eq!(pr.merge_state, crate::MergeStateStatus::Clean);
                } else {
                    assert!(state
                        .unwrap_err()
                        .to_string()
                        .contains("different revision"));
                }
            },
        );
    }
}

#[test]
fn codeberg_reads_real_status_shapes_and_rejects_cross_project_credentials_and_redirects() {
    with_server(
        Codeberg,
        |_, path, _| {
            if path.contains("/status") {
                return ok(
                    json!({"sha":HEAD,"state":"failure","statuses":[{"status":"failure","context":"test","target_url":"custom:fail"}]}),
                );
            }
            if path.ends_with("/pulls/1") {
                return ok(request(Codeberg, 1));
            }
            assert_eq!(path, "/user");
            (
                302,
                "Location: /unexpected\r\n",
                json!({"message":"secret goes here"}),
            )
        },
        |client, repo| {
            let feedback = client.feedback(repo, 1).unwrap();
            assert_eq!(feedback.checks[0].state, "FAILURE");
            assert!(feedback.checks[0].url.is_none());
            let err = client.viewer().unwrap_err().to_string();
            assert!(err.contains("302") && !err.contains("secret"));
            let other = crate::parse_forge_url("origin", remote(GitLab)).unwrap();
            assert!(client.open_prs(&other).is_err());
        },
    );
}

struct Git;
impl SubmitVcs for Git {
    fn create_batch(
        &self,
        targets: &[(String, String)],
        _expected: Option<&str>,
    ) -> std::result::Result<(String, Option<String>), BackendError> {
        assert_eq!(
            targets,
            &[
                ("auth".to_owned(), "a".to_owned()),
                ("profile".to_owned(), "b".to_owned())
            ]
        );
        Ok(("two created".into(), Some("created".into())))
    }
    fn push_confirmed(
        &self,
        names: &[String],
        remote: &GitRemote,
        expected: Option<&str>,
    ) -> std::result::Result<String, BackendError> {
        assert_eq!(expected, Some("created"));
        self.push_bookmarks(names, &remote.name)
    }

    fn push_bookmarks(
        &self,
        names: &[String],
        remote: &str,
    ) -> std::result::Result<String, BackendError> {
        assert_eq!(remote, "origin");
        assert_eq!(names, ["auth", "profile"]);
        Ok("pushed".into())
    }
    fn create_bookmark(&self, _: &str, _: &str) -> std::result::Result<String, BackendError> {
        unreachable!()
    }
}

#[test]
fn the_same_two_layer_plan_publishes_once_then_is_a_noop_on_each_host() {
    for service in [GitLab, Codeberg, CursorOrigin] {
        let mut created = Vec::new();
        let mut notes = std::collections::HashMap::new();
        let gl = service == GitLab;
        let route = if gl { "/merge_requests" } else { "/pulls" };
        let note_field = if gl { "description" } else { "body" };
        with_server(
            service,
            |method, path, body| {
                let path = path.split('?').next().unwrap();
                if path == "/user" {
                    return ok(json!({"id":9,"username":"me","login":"me"}));
                }
                if path == "/repos/team/project" {
                    return ok(json!({"defaultBranch":"main"}));
                }
                if path.ends_with(route) && method == "POST" {
                    let number = created.len() as u64 + 1;
                    let (head, base) = if number == 1 {
                        ("auth", "main")
                    } else {
                        ("profile", "auth")
                    };
                    assert_eq!(body[if gl { "source_branch" } else { "head" }], head);
                    assert_eq!(body[if gl { "target_branch" } else { "base" }], base);
                    let mut pr = request(service, number);
                    pr["title"] = body["title"].clone();
                    pr[note_field] = body[note_field].clone();
                    created.push(pr.clone());
                    return ok(pr);
                }
                if path.ends_with(route) {
                    assert_eq!(method, "GET");
                    return ok(if service == CursorOrigin {
                        json!({"pullRequests":created})
                    } else {
                        json!(created)
                    });
                }
                assert!(
                    path.ends_with("/notes") || path.ends_with("/comments"),
                    "{path}"
                );
                if method == "POST" {
                    let text = body["body"].as_str().unwrap();
                    assert!(text.contains("auth") && text.contains("profile"));
                    assert!(notes.insert(path.to_owned(), text.to_owned()).is_none());
                    return ok(json!({"id":"1"}));
                }
                let entries = notes
                    .get(path)
                    .map(|body| {
                        vec![json!({"id":"test-id","body":body,"author":{"id":9},"user":{"id":9}})]
                    })
                    .unwrap_or_default();
                ok(if service == CursorOrigin {
                    json!({"comments":entries})
                } else {
                    json!(entries)
                })
            },
            |client, repo| {
                let mut snap = snapshot(
                    vec![
                        node("b", "profile", NodeKind::WorkingCopy, &["a"], &["profile"]),
                        node("a", "auth", NodeKind::Mutable, &["m"], &["auth"]),
                        node("m", "release", NodeKind::Immutable, &[], &["main"]),
                    ],
                    vec![
                        bookmark("main", "m", SyncState::Synced, true),
                        bookmark("auth", "a", SyncState::LocalOnly, false),
                        bookmark("profile", "b", SyncState::LocalOnly, false),
                    ],
                );
                snap.git_remotes = vec![GitRemote::new("origin", remote(service))];
                let project = client.bind(repo);
                let head = SubmitHead::Change { change: "b".into() };
                let plan = |snap: &jiji_core::RepoSnapshot, stack| {
                    let prs = RepoPrState::new(project.open_list(false).unwrap(), &repo.owner);
                    crate::plan_submit(
                        snap,
                        &prs,
                        repo,
                        &head,
                        &project,
                        None,
                        &SubmitOptions {
                            per_change: true,
                            stack,
                            ..Default::default()
                        },
                    )
                };
                assert!(plan(&snap, StackLink::Link).is_err());
                let mut unbookmarked = snap.clone();
                unbookmarked.bookmarks.truncate(1);
                unbookmarked.nodes[0].bookmarks.clear();
                unbookmarked.nodes[1].bookmarks.clear();
                let first = plan(&unbookmarked, StackLink::LinkNew).unwrap();
                assert!(first.blockers.is_empty(), "{:?}", first.blockers);
                assert_eq!(
                    first
                        .actions
                        .iter()
                        .filter(|a| matches!(a, SubmitAction::CreatePr { .. }))
                        .count(),
                    2
                );
                let result = crate::execute_submit(&first, &Git, &project).unwrap();
                assert!(!result.failed, "{service:?} {:?}", result.steps);
                snap.bookmarks[1] = bookmark("auth", "a", SyncState::Synced, false);
                snap.bookmarks[2] = bookmark("profile", "b", SyncState::Synced, false);
                let second = plan(&snap, StackLink::Follow).unwrap();
                assert!(second.blockers.is_empty(), "{:?}", second.blockers);
                assert!(
                    second.actions.is_empty(),
                    "{service:?} {:?}",
                    second.actions
                );
            },
        );
        assert_eq!(created.len(), 2);
        assert_eq!(notes.len(), 2);
    }
}

#[test]
fn updates_follow_their_own_api_and_merges_include_the_reviewed_head() {
    for service in [GitLab, Codeberg, CursorOrigin] {
        let mut merged = 0;
        let mut retargeted = 0;
        let mut updated = 0;
        let stack = crate::comment::render_stack_comment(&[], &[], None);
        with_server(
            service,
            |method, path, body| {
                let gl = service == GitLab;
                if path == "/user" {
                    return ok(json!({"id":9,"username":"me","login":"me"}));
                }
                if path.ends_with("/merge") {
                    assert_eq!(method, if gl { "PUT" } else { "POST" });
                    let guard = match service {
                        GitLab => "sha",
                        Codeberg => "head_commit_id",
                        _ => "expectedHeadSha",
                    };
                    assert_eq!(body[guard], HEAD);
                    merged += 1;
                    return (409, "", json!({"message":"wrong head"}));
                }
                if path.ends_with("/1") && method == "GET" {
                    return ok(request(service, 1));
                }
                if path.contains("notes") || path.contains("comments") {
                    if method == "GET" {
                        let comment = json!({"id":"comment_456","body":stack,"author":{"id":9},"user":{"id":9}});
                        let teammate =
                            json!({"id":"theirs","body":stack,"author":{"id":1},"user":{"id":1}});
                        return ok(if service == CursorOrigin {
                            json!({"comments":[comment]})
                        } else {
                            json!([teammate, comment])
                        });
                    }
                    assert!(path.ends_with("/comment_456"));
                    assert_eq!(body["body"], "updated");
                    assert_eq!(method, if gl { "PUT" } else { "PATCH" });
                    updated += 1;
                    return ok(json!({}));
                }
                assert_eq!(method, if gl { "PUT" } else { "PATCH" });
                assert_eq!(body[if gl { "target_branch" } else { "base" }], "trunk");
                retargeted += 1;
                ok(json!({}))
            },
            |client, repo| {
                let project = client.bind(repo);
                assert!(
                    LandForge::merge_pr(&project, 1, MergeMethod::Squash, "abcd", None, None)
                        .is_err()
                );
                assert!(
                    LandForge::merge_pr(&project, 1, MergeMethod::Squash, HEAD, None, None)
                        .unwrap_err()
                        .to_string()
                        .contains("changed")
                );
                SubmitForge::update_pr_base(&project, 1, "trunk").unwrap();
                let previous = project.stack_comment(1).unwrap().unwrap();
                project.update_comment(previous.id, "updated").unwrap();
            },
        );
        assert_eq!((merged, retargeted, updated), (1, 1, 1));
    }
}

#[test]
fn checks_and_native_stack_boundaries_gate_landing_even_when_a_request_has_no_conflicts() {
    use crate::MergeStateStatus as State;
    for service in [GitLab, Codeberg, CursorOrigin] {
        with_server(
            service,
            |_, path, _| {
                if path.ends_with("/pulls/1") || path.ends_with("/merge_requests/1") {
                    let mut pull = request(service, 1);
                    pull["head_pipeline"]["status"] = json!("failed");
                    return ok(pull);
                }
                if path.ends_with("/pulls/2") {
                    let mut stack = request(service, 2);
                    stack["stack"] = json!({"id":"prefix"});
                    return ok(stack);
                }
                if path.contains("check-runs") {
                    return ok(json!({"checkRuns":[{"status":"in_progress"}]}));
                }
                if path.contains("/reviews?") {
                    return ok(json!([]));
                }
                if path.ends_with("/status") {
                    return ok(json!({"state":"failure","total_count":1}));
                }
                if path.ends_with("/mergeability") {
                    return ok(json!({"verdict":"mergeable"}));
                }
                ok(json!({"squash_option":"default_on","allow_merge_commits":true}))
            },
            |client, repo| {
                let p = client.bind(repo);
                let state = p.pr_land_state(1, "main").unwrap();
                assert_eq!(state.merge_state, State::Blocked);
                assert_eq!(state.head_commit, HEAD);
                assert!(!state.auto_merge_allowed);
                if service == CursorOrigin {
                    assert!(p
                        .pr_land_state(2, "auth")
                        .unwrap_err()
                        .to_string()
                        .contains("stack"));
                }
            },
        );
    }
}

#[test]
fn codeberg_reads_a_long_discussion_once_and_limits_history_to_the_requested_branch() {
    let mut calls = Vec::new();
    with_server(
        Codeberg,
        |method, path, _| {
            assert_eq!(method, "GET");
            calls.push(path.to_owned());
            if path.contains("/comments") {
                return ok(json!(vec![json!({"body":"ordinary comment"}); 72]));
            }
            let mut fork = request(Codeberg, 2);
            fork["head"]["ref"] = "new/auth".into();
            fork["head"]["repo_id"] = 99.into();
            fork["merged"] = true.into();
            fork["state"] = "closed".into();
            let mut ours = fork.clone();
            ours["head"]["repo_id"] = 8.into();
            ours["number"] = 3.into();
            ok(json!([fork, ours]))
        },
        |client, repo| {
            let project = client.bind(repo);
            assert!(project.stack_comment(1).unwrap().is_none());
            assert_eq!(
                project.find_merged_pr("new/auth").unwrap().unwrap().number,
                3
            );
        },
    );
    assert_eq!(calls.len(), 2);
    assert!(calls[0].ends_with("/issues/1/comments"));
    assert!(calls[1].contains("state=closed&sort=recentclose&head=new%2Fauth&"));
}

#[test]
fn gitlab_accepts_page_overlap_but_rejects_two_versions_of_the_same_request() {
    for moved in [false, true] {
        with_server(
            GitLab,
            |_, path, _| {
                assert!(path.contains("order_by=created_at&sort=asc"));
                if path.ends_with("&page=1") {
                    return (200, "X-Next-Page: 2\r\n", json!([request(GitLab, 1)]));
                }
                assert!(path.ends_with("&page=2"));
                let mut repeat = request(GitLab, 1);
                repeat["title"] = "Edited".into();
                if moved {
                    repeat["sha"] = TOP.into();
                }
                ok(json!([repeat, request(GitLab, 2)]))
            },
            |client, repo| {
                let listing = client.bind(repo).open_list(false);
                if moved {
                    assert!(listing.unwrap_err().to_string().contains("changed"));
                } else {
                    let prs = listing.unwrap().prs;
                    assert_eq!(prs.len(), 2);
                    assert_eq!((prs[0].number, prs[1].number), (2, 1));
                    assert_eq!(prs[1].title, "Edited");
                }
            },
        );
    }
}

#[test]
fn shared_heads_only_block_the_affected_branches() {
    for service in [GitLab, Codeberg, CursorOrigin] {
        with_server(
            service,
            |_, path, _| {
                if path.contains("/comments") || path.contains("/notes") {
                    return ok(if service == CursorOrigin {
                        json!({"comments":[]})
                    } else {
                        json!([])
                    });
                }
                let mut feature = request(service, 2);
                let mut backport = feature.clone();
                if service == GitLab {
                    backport["iid"] = 3.into();
                    feature["target_branch"] = "main".into();
                    backport["target_branch"] = "stable".into();
                } else {
                    backport["number"] = 3.into();
                    feature["base"]["ref"] = "main".into();
                    backport["base"]["ref"] = "stable".into();
                }
                let rows = json!([feature, backport, request(service, 1)]);
                ok(if service == CursorOrigin {
                    json!({"pullRequests":rows})
                } else {
                    rows
                })
            },
            |client, repo| {
                let project = client.bind(repo);
                let prs = RepoPrState::new(project.open_list(false).unwrap(), &repo.owner);
                assert_eq!(prs.report.prs.len(), 3);
                assert!(prs.require_unique_heads(repo, ["auth"]).is_ok());
                assert!(prs.require_unique_heads(repo, ["profile"]).is_err());
                let mut snap = snapshot(
                    vec![
                        node("b", "profile", NodeKind::WorkingCopy, &["m"], &["profile"]),
                        node("a", "auth", NodeKind::Mutable, &["m"], &["auth"]),
                        node("m", "base", NodeKind::Immutable, &[], &["main"]),
                    ],
                    vec![
                        bookmark("main", "m", SyncState::Synced, true),
                        bookmark("auth", "a", SyncState::Synced, false),
                        bookmark("profile", "b", SyncState::Synced, false),
                    ],
                );
                snap.git_remotes = vec![GitRemote::new("origin", remote(service))];
                let plan = |name: &str| {
                    crate::plan_submit(
                        &snap,
                        &prs,
                        repo,
                        &SubmitHead::Bookmark { name: name.into() },
                        &project,
                        None,
                        &SubmitOptions::default(),
                    )
                };
                assert!(plan("profile")
                    .unwrap_err()
                    .to_string()
                    .contains("More than one"));
                let auth = plan("auth").unwrap();
                assert_eq!(auth.segments[0].pr.as_ref().unwrap().number, 1);
                assert!(crate::plan_ship(&snap, Some(&prs), "origin", "b")
                    .unwrap_err()
                    .to_string()
                    .contains("More than one"));
            },
        );
    }
}
