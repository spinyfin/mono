use super::assert_plain_merge_message;

#[tokio::test]
async fn duplicate_merge_status_preserves_intent_without_warning_or_submission() {
    for stored_state in [
        "merged",
        "failed",
        "pending_failure",
        boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
        boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT,
    ] {
        let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
        let pr_url = "https://github.com/brianduff/flunge/pull/2143";
        let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "duplicate-status", pr_url);
        seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, Some(stored_state));
        let active = state
            .work_db
            .get_active_trunk_merge_intent(&work_item_id)
            .unwrap()
            .unwrap();
        let sink = make_session_sink();
        reply_duplicate_trunk_merge_click(&sink, "request", work_item_id.clone(), pr_url.to_owned(), active);
        let reply = sink.next().await.unwrap();
        let expected = if stored_state == "merged" {
            "already_merged"
        } else {
            "merge_request_recorded"
        };
        assert!(matches!(reply.payload, FrontendEvent::MergeWhenReadyAccepted { action, .. } if action == expected));
        let retained = state
            .work_db
            .get_active_trunk_merge_intent(&work_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(retained.last_trunk_state.as_deref(), Some(stored_state));
        assert_eq!(retained.submit_count, 1);
    }
}

#[tokio::test]
async fn duplicate_click_on_withdraw_intent_refuses_without_claiming_request_recorded() {
    let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
    let pr_url = "https://github.com/brianduff/flunge/pull/2143";
    let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "duplicate-withdraw", pr_url);
    seed_active_trunk_intent(
        &state.work_db,
        &work_item_id,
        pr_url,
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW),
    );
    let active = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    let sink = make_session_sink();
    reply_duplicate_trunk_merge_click(&sink, "request", work_item_id.clone(), pr_url.to_owned(), active);
    let reply = sink.next().await.unwrap();
    match reply.payload {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "This PR is still leaving the merge queue; try again shortly.");
            assert_plain_merge_message(&message);
        }
        other => panic!("expected a withdraw refusal, got {other:?}"),
    }
    let retained = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        retained.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
    );
    assert_eq!(retained.submit_count, 1);
}

#[tokio::test]
async fn merge_preflight_failures_are_plain_language() {
    for (status, pr_url, expected) in [
        (
            "blocked",
            "https://github.com/brianduff/flunge/pull/2143",
            "This PR is not ready for review; wait until it returns to Review before merging.",
        ),
        (
            "in_review",
            "",
            "This card has no PR to merge; wait for a PR to be created.",
        ),
        (
            "in_review",
            "not-a-pr-link",
            "This card has an invalid PR link; correct it before merging.",
        ),
    ] {
        let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
        let (_, id) = seed_trunk_queue_chore(&state.work_db, "preflight-text", pr_url);
        state
            .work_db
            .update_work_item(
                &id,
                WorkItemPatch {
                    status: Some(status.into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        let sink = make_session_sink();
        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            boss_protocol::rpc::MergeWhenReady {
                work_item_id: id,
                confirmed_revisions: vec![],
                design_plan_consent: None,
            },
        )
        .await;
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkError { message } => {
                assert_eq!(message, expected);
                assert_plain_merge_message(&message);
            }
            other => panic!("expected a preflight refusal, got {other:?}"),
        }
    }
}

mod auto_merge_disabled;
mod conflict_merge;
mod plain_refusals;
mod review_hold;

use std::time::Duration;

use boss_trunk_client::{CallConfig, StaticTokenProvider, TrunkClient};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_work_db::WorkItemPatch;

fn test_server_state(trunk_client: TrunkClient) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_direct_executor(trunk_client, None)
}

/// Like [`test_server_state`], but also lets the caller inject a fake
/// [`boss_engine_runtime::merge_when_ready::DirectMergeExecutor`] — used by the
/// Direct-branch routing tests so they never shell out to a real `gh`
/// process.
fn test_server_state_with_direct_executor(
    trunk_client: TrunkClient,
    direct_merge_executor: Option<Arc<dyn boss_engine_runtime::merge_when_ready::DirectMergeExecutor>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides {
            trunk_client: Some(trunk_client),
            direct_merge_executor,
            ..Default::default()
        },
    )
    .unwrap();
    (state, temp)
}

fn dispatch_ctx(server_state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(server_state.clone())
        .work_db(server_state.work_db.clone())
        .sink(sink.clone())
        .session_id("s1")
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(
        shutdown_tx,
        crate::app::frontend_metrics::test_registry(),
    ))
}

fn trunk_client_for(base_url: String) -> TrunkClient {
    TrunkClient::new(
        Arc::new(StaticTokenProvider::new("test-token")),
        CallConfig::new(Duration::from_secs(5)).with_base_url(base_url),
    )
}

/// Seed a `trunk_queue`-mechanism product and an `in_review` chore with
/// `pr_url` bound to it — the state `handle_merge_when_ready` requires
/// before it will route through the Trunk submission branch. Returns
/// `(product_id, work_item_id)`.
fn seed_trunk_queue_chore(db: &WorkDb, name: &str, pr_url: &str) -> (String, String) {
    let product = create_test_product_with_repo(db, name, Some("git@github.com:brianduff/flunge.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    (product.id, chore.id)
}

/// Insert an active trunk merge intent for `work_item_id` and optionally
/// stamp `last_trunk_state`. Used to drive the duplicate-click branches
/// without going through a first `submitPullRequest`.
fn seed_active_trunk_intent(db: &WorkDb, work_item_id: &str, pr_url: &str, last_trunk_state: Option<&str>) {
    let coords = boss_engine_merge_poller::trunk_merge::parse_trunk_pr_coordinates(pr_url).unwrap();
    let intent = db
        .insert_trunk_merge_intent(
            boss_work_db::TrunkMergeIntentInsertInput::builder()
                .work_item_id(work_item_id)
                .pr_url(pr_url)
                .pr_number(coords.number as i64)
                .repo(format!("{}/{}", coords.owner, coords.repo))
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("first insert for this work item is not a duplicate");
    if let Some(state) = last_trunk_state {
        db.record_trunk_merge_intent_state(&intent.id, state).unwrap();
    }
}

#[tokio::test]
async fn trunk_queue_merge_submits_and_marks_task_queued() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let (product_id, work_item_id) = seed_trunk_queue_chore(
        &state.work_db,
        "trunk-chore",
        "https://github.com/brianduff/flunge/pull/978",
    );
    let sink = make_session_sink();

    // Register + subscribe this session on the work item's product
    // topic so we can assert the optimistic `merge_queue_state="queued"`
    // write actually reaches the (push-only) app as a
    // `work_item_changed`/`WorkInvalidated` event, not just a DB row —
    // see the doc comment on the `publisher.publish_work_item_changed`
    // call in `handle_trunk_queue_merge`.
    state.topic_broker.register_session("s1", sink.clone()).await;
    state
        .topic_broker
        .subscribe("s1", &[boss_protocol::work_product_topic(&product_id)])
        .await;

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    // Durable acceptance reaches the caller before board invalidation.
    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, pr_url, .. } => {
            assert_eq!(action, "trunk_enqueued");
            assert_eq!(pr_url, "https://github.com/brianduff/flunge/pull/978");
        }
        other => panic!("expected MergeWhenReadyAccepted, got {other:?}"),
    }

    let invalidation = sink.next().await.expect("a work-item-changed push should be enqueued");
    match invalidation.payload {
        FrontendEvent::TopicEvent {
            event: boss_protocol::TopicEventPayload::WorkInvalidated { reason, item_ids, .. },
            ..
        } => {
            assert_eq!(reason, "trunk_merge_submitted");
            assert_eq!(item_ids, vec![work_item_id.clone()]);
        }
        other => panic!("expected a WorkInvalidated topic push naming the work item, got {other:?}"),
    }

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .expect("an active trunk merge intent should exist");
    assert_eq!(intent.repo, "brianduff/flunge");
    assert_eq!(intent.pr_number, 978);
    assert_eq!(intent.submit_count, 1);
    assert_eq!(intent.status, "active");

    let item = state.work_db.get_work_item(&work_item_id).unwrap();
    let WorkItem::Chore(task) = item else {
        panic!("expected a chore");
    };
    assert_eq!(task.merge_queue_state.as_deref(), Some("queued"));
    assert!(
        task.merge_intent.as_ref().is_some_and(|intent| intent.is_active()),
        "the person's merge request must be remembered beyond this submission"
    );
    assert!(
        task.merge_queue_detail.as_deref().unwrap_or("").contains("trunk"),
        "expected merge_queue_detail to carry source=trunk, got: {:?}",
        task.merge_queue_detail
    );

    let events = merge_audit_events(&state.work_db, &work_item_id);
    let kinds: Vec<_> = events.iter().map(|event| event["event"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "requested",
            "owner_override",
            "attempt_recorded",
            "merge_attempted",
            "enqueued",
            "accepted"
        ]
    );

    server.verify().await;
}

#[tokio::test]
async fn trunk_queue_merge_duplicate_click_is_a_no_op() {
    let server = MockServer::start().await;
    // `.expect(1)`: a second merge click must NOT re-submit — verified by
    // `server.verify()` failing if `submitPullRequest` is called twice.
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let (_product_id, work_item_id) = seed_trunk_queue_chore(
        &state.work_db,
        "trunk-chore-dup",
        "https://github.com/brianduff/flunge/pull/979",
    );
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let first = sink.next().await.expect("first response");
    assert!(matches!(first.payload, FrontendEvent::MergeWhenReadyAccepted { .. }));

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let second = sink.next().await.expect("second response");
    match second.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
            assert_eq!(action, "trunk_already_enqueued")
        }
        other => panic!("expected a no-op MergeWhenReadyAccepted, got {other:?}"),
    }

    // Still exactly one intent row, unincremented — the duplicate click
    // did not insert a second row or re-submit.
    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(intent.submit_count, 1);

    server.verify().await;
}

#[tokio::test]
async fn trunk_queue_merge_duplicate_click_while_testing_reports_already_enqueued() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/984";
    let (_product_id, work_item_id) = seed_trunk_queue_chore(&state.work_db, "trunk-chore-live", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, Some("testing"));
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
            assert_eq!(action, "trunk_already_enqueued")
        }
        other => panic!("expected already-enqueued MergeWhenReadyAccepted, got {other:?}"),
    }

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(intent.submit_count, 1);
    assert_eq!(intent.last_trunk_state.as_deref(), Some("testing"));
    server.verify().await;
}

/// A failed queue entry is owned by automatic remediation; a duplicate
/// click reports the standing request without claiming a fresh submission.
#[tokio::test]
async fn trunk_queue_merge_click_on_failed_intent_reports_standing_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/985";
    let (_product_id, work_item_id) = seed_trunk_queue_chore(&state.work_db, "trunk-chore-failed", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, Some("failed"));
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_request_recorded"),
        other => panic!("expected neutral standing-request status for a failed intent, got {other:?}"),
    }

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(intent.submit_count, 1);
    assert_eq!(intent.last_trunk_state.as_deref(), Some("failed"));
    server.verify().await;
}

/// An unrecognized Trunk wire state is non-terminal (same classifier
/// as the queue poller), so a duplicate click reports already-enqueued
/// rather than claiming the PR is out of the queue.
#[tokio::test]
async fn trunk_queue_merge_click_on_unknown_trunk_state_reports_already_enqueued() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/986";
    let (_product_id, work_item_id) = seed_trunk_queue_chore(&state.work_db, "trunk-chore-unknown-state", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, Some("some_future_trunk_state"));
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
            assert_eq!(action, "trunk_already_enqueued")
        }
        other => panic!("expected already-enqueued MergeWhenReadyAccepted, got {other:?}"),
    }
    server.verify().await;
}

/// A surviving intent stamped `boss:submit_failed` after a rollback
/// delete failed must not be reported as already in the queue.
#[tokio::test]
async fn trunk_queue_merge_click_on_submit_failed_intent_does_not_report_success() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/987";
    let (_product_id, work_item_id) = seed_trunk_queue_chore(&state.work_db, "trunk-chore-submit-failed", pr_url);
    seed_active_trunk_intent(
        &state.work_db,
        &work_item_id,
        pr_url,
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUBMIT_FAILED),
    );
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert_plain_merge_message(&message);
            assert_eq!(
                message,
                "This PR is no longer in the merge queue; check it on GitHub before trying again."
            );
        }
        other => panic!("expected WorkError for a submit-failed intent, got {other:?}"),
    }
    server.verify().await;
}

#[tokio::test]
async fn trunk_queue_merge_auth_failure_is_loud_with_no_fallback() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(401).set_body_string("bad token"))
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let (_product_id, work_item_id) = seed_trunk_queue_chore(
        &state.work_db,
        "trunk-chore-auth",
        "https://github.com/brianduff/flunge/pull/980",
    );
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert_plain_merge_message(&message);
            // Authentication refusals offer a specific recovery action.
            assert!(
                message.contains("reconnect Trunk"),
                "expected the 401 to map to TrunkError::Auth, got: {message}"
            );
        }
        other => panic!("expected WorkError, got {other:?}"),
    }

    // No intent row survives a failed submission — the loud-failure path
    // never falls back to `gh pr merge` and leaves no dangling state.
    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&work_item_id)
            .unwrap()
            .is_none()
    );
    let item = state.work_db.get_work_item(&work_item_id).unwrap();
    let WorkItem::Chore(task) = item else {
        panic!("expected a chore");
    };
    assert_eq!(task.merge_queue_state, None);
    let events = merge_audit_events(&state.work_db, &work_item_id);
    let kinds: Vec<_> = events.iter().map(|event| event["event"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "requested",
            "owner_override",
            "attempt_recorded",
            "merge_attempted",
            "attempt_failed"
        ]
    );
    let rows = state.work_db.list_task_field_audit(&work_item_id).unwrap();
    let failed = rows
        .iter()
        .find(|row| {
            row.property == "merge_intent" && row.new_value.as_deref().is_some_and(|v| v.contains("attempt_failed"))
        })
        .expect("the failed submission is in the history");
    assert_eq!(failed.reason_code.as_deref(), Some("trunk_submit_error"));
    assert!(
        failed
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("401") || detail.contains("auth")),
        "{failed:?}"
    );
}

/// A `TrunkTokenProvider` that always reports "no token configured" —
/// exercises the missing-token path (distinct from a rejected-token
/// 401 response from the server) through the same loud-no-fallback
/// contract as [`trunk_queue_merge_auth_failure_is_loud_with_no_fallback`].
#[derive(Clone)]
struct NoTokenProvider;

impl boss_trunk_client::TrunkTokenProvider for NoTokenProvider {
    fn token(&self) -> Result<boss_trunk_client::SecretString, boss_trunk_client::TrunkError> {
        Err(boss_trunk_client::TrunkError::Auth("no token configured".to_owned()))
    }
}

#[tokio::test]
async fn trunk_queue_merge_missing_token_is_loud_with_no_fallback() {
    let server = MockServer::start().await;
    // The client must fail before ever issuing the HTTP call.
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let trunk_client = TrunkClient::new(
        Arc::new(NoTokenProvider),
        CallConfig::new(Duration::from_secs(5)).with_base_url(server.uri()),
    );
    let (state, _temp) = test_server_state(trunk_client);
    let (_product_id, work_item_id) = seed_trunk_queue_chore(
        &state.work_db,
        "trunk-chore-no-token",
        "https://github.com/brianduff/flunge/pull/981",
    );
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert_plain_merge_message(&message);
            assert!(
                message.contains("reconnect Trunk"),
                "expected a missing-token auth error, got: {message}"
            );
        }
        other => panic!("expected WorkError, got {other:?}"),
    }

    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&work_item_id)
            .unwrap()
            .is_none()
    );
    server.verify().await;
}

/// [`boss_engine_runtime::merge_when_ready::DirectMergeExecutor`] fake for the
/// Direct-branch routing tests below — records the PR URLs it was
/// invoked with instead of shelling out to a real `gh` process, so
/// these tests can pin the routing decision without any risk of
/// issuing a live, mutating `gh pr merge` call. Returns a stable head SHA
/// so Direct-path tests can exercise durable intent recording without
/// a live `gh pr view` probe.
struct FakeDirectMergeExecutor {
    calls: std::sync::Mutex<Vec<String>>,
    head_sha: String,
    /// When set, GitHub refuses the merge request with this message.
    refusal: Option<String>,
    failure: Option<boss_engine_runtime::merge_when_ready::MergeFailure>,
    unread_head: bool,
}

impl FakeDirectMergeExecutor {
    fn returning(head_sha: &str) -> Self {
        Self {
            calls: std::sync::Mutex::new(Vec::new()),
            head_sha: head_sha.to_owned(),
            refusal: None,
            failure: None,
            unread_head: false,
        }
    }

    fn failing(failure: boss_engine_runtime::merge_when_ready::MergeFailure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::returning("unused-head")
        }
    }

    fn refusing(message: &str) -> Self {
        Self {
            refusal: Some(message.to_owned()),
            ..Self::returning("unused-head")
        }
    }
}

impl Default for FakeDirectMergeExecutor {
    fn default() -> Self {
        Self::returning("test-head")
    }
}

#[async_trait::async_trait]
impl boss_engine_runtime::merge_when_ready::DirectMergeExecutor for FakeDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<boss_engine_runtime::merge_when_ready::DirectMergeSuccess> {
        self.calls.lock().unwrap().push(pr_url.to_owned());
        if let Some(failure) = &self.failure {
            if let boss_engine_runtime::merge_when_ready::MergeFailure::NotAnswered(message) = failure {
                let mut error = boss_engine_runtime::merge_when_ready::MergeNotAnswered::new(message);
                if !self.unread_head {
                    error.head_sha = Some(self.head_sha.clone());
                }
                return Err(error.into());
            }
            return Err(failure.clone().into());
        }
        if let Some(message) = &self.refusal {
            anyhow::bail!("{message}");
        }
        Ok(boss_engine_runtime::merge_when_ready::DirectMergeSuccess {
            head_sha: self.head_sha.clone(),
        })
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A product with `merge_mechanism` `NULL` still routes through the
/// `gh pr merge` (Direct) path: no trunk merge intent is created and
/// the Trunk server is never contacted, even though the new
/// product/mechanism preflight runs ahead of the Direct branch. The
/// Direct executor is a fake (see [`FakeDirectMergeExecutor`]) so this
/// never shells out to a real `gh` process.
#[tokio::test]
async fn merge_mechanism_null_still_routes_direct() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let direct_executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "direct-null-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "direct-null-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/990".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    // Subscribe before dispatching: the bus has no replay, so the
    // Direct-merge success path's `PrReconcileRequested` publish is
    // only observable if a receiver exists first.
    let mut pr_reconcile_requests = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    // Wait for the spawned Direct-branch task to complete before
    // asserting on the fake — `handle_merge_when_ready` fires it via
    // `tokio::spawn` and replies once it resolves.
    let envelope = sink.next().await.expect("a response should be enqueued");
    assert!(matches!(envelope.payload, FrontendEvent::MergeWhenReadyAccepted { .. }));
    assert_eq!(
        direct_executor.calls.lock().unwrap().as_slice(),
        ["https://github.com/brianduff/flunge/pull/990"],
        "a NULL-mechanism product must route through the Direct executor"
    );

    match pr_reconcile_requests.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => {
            assert_eq!(pr_url, "https://github.com/brianduff/flunge/pull/990");
        }
        other => panic!("expected a PrReconcileRequested event for the merged PR, got {other:?}"),
    }

    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&chore.id)
            .unwrap()
            .is_none(),
        "a NULL-mechanism product must never create a trunk merge intent"
    );
    server.verify().await;
}

/// A stale, failed review guide on the merge-eligible root must never
/// affect eligibility or the Direct-merge path — design invariant #6 in
/// `automatic-pr-review-guides.md` ("Guide status is an independent
/// axis from CI, approval, task status, and merge readiness"). Mirrors
/// [`merge_mechanism_null_still_routes_direct`] with the worst-case
/// guide state (no published content, and a superseded comparison)
/// layered on top of the same root.
#[tokio::test]
async fn stale_failed_review_guide_never_gates_the_direct_merge_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let direct_executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "guide-stale-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "guide-stale-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/991".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

    // A failed generation attempt against a since-superseded comparison
    // — no readable content, and the source is stale.
    let (series_id, comparison_id) =
        boss_engine_runtime::test_support::seed_review_guide_series(&state.work_db, &chore.id);
    let attempt = state
        .work_db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    state.work_db.fail_pr_review_guide_attempt(&attempt.id, "boom").unwrap();
    state
        .work_db
        .persist_pr_review_guide_source_capture(
            &chore.id,
            2,
            boss_work_db::PrSourceCaptureTrigger::Poller,
            &boss_engine_runtime::test_support::review_guide_source_packet("base2", "head2"),
        )
        .unwrap();
    let summary = state
        .work_db
        .get_pr_review_guide_summary_for_root(&chore.id)
        .unwrap()
        .unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert!(summary.readable_version_id.is_none(), "no version was ever published");

    let sink = make_session_sink();
    let mut pr_reconcile_requests = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: chore.id.clone(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    assert!(
        matches!(envelope.payload, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "a failed/stale review guide must not refuse the merge; got {:?}",
        envelope.payload
    );
    assert_eq!(
        direct_executor.calls.lock().unwrap().as_slice(),
        ["https://github.com/brianduff/flunge/pull/991"],
        "merge eligibility must be unaffected by review-guide state"
    );
    match pr_reconcile_requests.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => {
            assert_eq!(pr_url, "https://github.com/brianduff/flunge/pull/991");
        }
        other => panic!("expected a PrReconcileRequested event for the merged PR, got {other:?}"),
    }
    server.verify().await;
}

/// A product with `merge_mechanism` explicitly `"direct"` also routes
/// through the Direct path — mirrors the NULL case above, pinning that
/// the explicit value behaves identically. Also uses the fake Direct
/// executor, never a real `gh` process.
#[tokio::test]
async fn merge_mechanism_explicit_direct_still_routes_direct() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let direct_executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "direct-explicit-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    state
        .work_db
        .set_product_merge_mechanism(&product.id, Some("direct"))
        .unwrap();
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "direct-explicit-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/991".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    assert!(matches!(envelope.payload, FrontendEvent::MergeWhenReadyAccepted { .. }));
    assert_eq!(
        direct_executor.calls.lock().unwrap().as_slice(),
        ["https://github.com/brianduff/flunge/pull/991"],
        "an explicit direct-mechanism product must route through the Direct executor"
    );

    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&chore.id)
            .unwrap()
            .is_none(),
        "an explicit direct-mechanism product must never create a trunk merge intent"
    );
    server.verify().await;
}

/// A successful GitHub-native merge request must transition the task into
/// Merging immediately and record its exact head, instead of waiting for
/// a replica-lagged post-command probe to discover queue membership.
#[tokio::test]
async fn direct_merge_request_marks_task_queued_and_broadcasts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-993"));
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "direct-enqueued-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "direct-enqueued-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/993".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    // Same registration as `trunk_queue_merge_submits_and_marks_task_queued`
    // so we can assert the optimistic write reaches the (push-only) app
    // as a `WorkInvalidated` event, not just a DB row.
    state.topic_broker.register_session("s1", sink.clone()).await;
    state
        .topic_broker
        .subscribe("s1", &[boss_protocol::work_product_topic(&product.id)])
        .await;

    let broker = state.topic_broker.clone();
    let decision_guard = broker.decision_snapshot.lock().await;
    let started = std::time::Instant::now();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = tokio::time::timeout(Duration::from_secs(2), sink.next())
        .await
        .expect("acknowledgement must not wait on the decision-feed lock")
        .expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_requested"),
        other => panic!("expected MergeWhenReadyAccepted, got {other:?}"),
    }

    println!(
        "merge acknowledgement while publication lock remains held: {:?}",
        started.elapsed()
    );
    drop(decision_guard);

    let invalidation = sink.next().await.expect("a work-item-changed push should be enqueued");
    match invalidation.payload {
        FrontendEvent::TopicEvent {
            event: boss_protocol::TopicEventPayload::WorkInvalidated { reason, item_ids, .. },
            ..
        } => {
            assert_eq!(reason, "gh_merge_queue_submitted");
            assert_eq!(item_ids, vec![chore.id.clone()]);
        }
        other => panic!("expected a WorkInvalidated topic push naming the work item, got {other:?}"),
    }

    let item = state.work_db.get_work_item(&chore.id).unwrap();
    let WorkItem::Chore(task) = item else {
        panic!("expected a chore");
    };
    assert_eq!(task.merge_queue_state.as_deref(), Some("queued"));
    assert!(
        state
            .work_db
            .get_active_github_merge_intent(&chore.id, "https://github.com/brianduff/flunge/pull/993")
            .unwrap()
            .is_some(),
        "the successful request must persist before its reconcile kick"
    );
    let standing = task
        .merge_intent
        .as_ref()
        .expect("the person's merge request must be remembered beyond this submission");
    assert!(standing.is_active());
    assert_eq!(
        standing.approved_head_sha.as_deref(),
        Some("head-993"),
        "the request is for the head GitHub accepted"
    );
    assert_eq!(
        task.status,
        TaskStatus::InReview,
        "a merge-queue submission must move the card into Merging without marking it done/merged"
    );

    server.verify().await;
}

/// The other way a person asks for a deferred conflict: retrying its
/// ledger row (`boss engine conflicts retry`). That releases the conflict
/// and wakes the merge poller. It must not claim a resolution started,
/// because none has: the poller starts it, through the ordinary path.
#[tokio::test]
async fn retrying_a_deferred_conflict_releases_it_and_wakes_the_poller() {
    let server = MockServer::start().await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "retry-deferred-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/997";
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "retry-deferred-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let boss_work_db::ConflictDeferralRecord::Recorded(deferral) = state
        .work_db
        .record_conflict_deferral(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product.id.clone())
                .work_item_id(chore.id.clone())
                .pr_url(pr)
                .pr_number(997)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before("head-1")
                .build(),
        )
        .unwrap()
    else {
        panic!("expected a new deferral record");
    };

    let sink = make_session_sink();
    state.topic_broker.register_session("s1", sink.clone()).await;
    state
        .topic_broker
        .subscribe("s1", &[boss_protocol::work_product_topic(&product.id)])
        .await;
    let mut pr_reconcile_requests = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));
    super::super::conflict_resolution::handle_retry_conflict_resolution(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::RetryConflictResolution {
            attempt_id: deferral.id.clone(),
        },
    )
    .await;

    match pr_reconcile_requests.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => assert_eq!(pr_url, pr),
        other => panic!("the merge poller must be woken for the released PR, got {other:?}"),
    }
    let mut released = None;
    while let Ok(Some(envelope)) = tokio::time::timeout(Duration::from_secs(2), sink.next()).await {
        match envelope.payload {
            FrontendEvent::ConflictResolutionRetried { attempt } => {
                released = Some(attempt);
                break;
            }
            FrontendEvent::ConflictResolutionStarted { .. } => {
                panic!("no resolution has started yet; the release must not announce one")
            }
            _ => {}
        }
    }
    let released = released.expect("the retry is acknowledged");
    assert_eq!(released.id, deferral.id);
    assert_eq!(released.status, boss_work_db::CONFLICT_STATUS_DEFERRAL_ENDED);
    assert_eq!(released.deferral_end_reason.as_deref(), Some("human_request"));
    assert!(state.work_db.open_conflict_deferral(&chore.id).unwrap().is_none());
    let WorkItem::Chore(task) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("expected a chore");
    };
    assert_eq!(task.status, TaskStatus::InReview, "the parent stays in review");

    // The request is spent: retrying the ended record is refused.
    let sink = make_session_sink();
    super::super::conflict_resolution::handle_retry_conflict_resolution(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::RetryConflictResolution {
            attempt_id: deferral.id.clone(),
        },
    )
    .await;
    let envelope = sink.next().await.expect("a response should be enqueued");
    assert!(matches!(envelope.payload, FrontendEvent::WorkError { .. }));
}

/// The handler must not gate durable state on a post-command probe that
/// races GitHub's queue replication. Every successful request gets the
/// same generic, accurate confirmation; a terminal poll clears it.
#[tokio::test]
async fn direct_merge_request_does_not_gate_queue_state_on_action_probe() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-994"));
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "direct-merged-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "direct-merged-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/994".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_requested"),
        other => panic!("expected MergeWhenReadyAccepted, got {other:?}"),
    }

    let item = state.work_db.get_work_item(&chore.id).unwrap();
    let WorkItem::Chore(task) = item else {
        panic!("expected a chore");
    };
    assert_eq!(
        task.merge_queue_state.as_deref(),
        Some("queued"),
        "the success response must preserve Merging until the poller observes terminal or dequeue evidence"
    );

    server.verify().await;
}

/// An unknown `product_id` on the task fails the new product preflight
/// loudly rather than silently falling through to either merge path.
#[tokio::test]
async fn unknown_product_is_a_loud_work_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    // Create a product, bind a chore to it, then delete the product row
    // out from under the chore — `create_chore` validates the product
    // exists at insert time, so this is the simplest way to leave a
    // chore pointing at a `product_id` `get_product` no longer resolves.
    let product = create_test_product_with_repo(
        &state.work_db,
        "vanishing-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "orphaned-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/992".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        // The chore still references this product, so the delete must
        // run with the FK check off — deliberately reproducing an
        // orphaned `product_id` rather than a state schema constraints
        // would allow.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute("DELETE FROM products WHERE id = ?1", [&product.id])
            .unwrap();
    }

    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert_plain_merge_message(&message);
            assert!(
                message.contains("product for this PR could not be loaded"),
                "expected an unknown-product error, got: {message}"
            );
        }
        other => panic!("expected WorkError, got {other:?}"),
    }
    server.verify().await;
}

/// A corrupt `merge_mechanism` value (anything other than `NULL`,
/// `"direct"`, `"trunk_queue"`) fails loudly rather than silently
/// defaulting to either merge path.
#[tokio::test]
async fn corrupt_merge_mechanism_is_a_loud_work_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "corrupt-mechanism-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    // `set_product_merge_mechanism` validates before writing, so a
    // corrupt value can only arise as data corruption — write it
    // directly, bypassing that validation, to simulate that.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE products SET merge_mechanism = 'bogus' WHERE id = ?1",
            [&product.id],
        )
        .unwrap();
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "corrupt-mechanism-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/brianduff/flunge/pull/993".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;

    let envelope = sink.next().await.expect("a response should be enqueued");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert_plain_merge_message(&message);
            assert!(
                message.contains("check the product’s merge settings"),
                "expected a merge-settings recovery action, got: {message}"
            );
        }
        other => panic!("expected WorkError, got {other:?}"),
    }
    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&chore.id)
            .unwrap()
            .is_none(),
        "a corrupt mechanism must never create a trunk merge intent"
    );
    server.verify().await;
}
#[tokio::test]
async fn merge_confirmation_gate_rechecks_status_and_accepts_explicit_consent() {
    let server = MockServer::start().await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/978";
    let (product, root) = seed_trunk_queue_chore(&state.work_db, "merge gate", pr_url);
    seed_active_trunk_intent(&state.work_db, &root, pr_url, Some("testing"));
    let revision = create_test_chore_manual(&state.work_db, product, "open revision");
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'blocked' WHERE id = ?1",
            rusqlite::params![revision.id, root],
        )
        .unwrap();
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root.clone(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    let FrontendEvent::MergeConfirmationRequired { revisions, .. } = sink.next().await.unwrap().payload else {
        panic!("must prompt before the merge path");
    };
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].id, revision.id);
    assert_eq!(revisions[0].status, "blocked");
    let history = state.work_db.list_task_field_audit(&root).unwrap();
    let confirmation = history
        .iter()
        .find(|row| row.reason_code.as_deref() == Some("open_revisions"))
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(confirmation.new_value.as_deref().unwrap()).unwrap();
    assert_eq!(event["event"], "confirmation_required");
    assert_eq!(event["surface"], "engine_internal");
    assert_eq!(confirmation.basis, "handle_merge_when_ready:open_merge_revisions");
    assert!(
        history
            .iter()
            .any(|row| row.reason_code.as_deref() == Some("merge_when_ready"))
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
        .unwrap();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root.clone(),
            confirmed_revisions: revisions,
            design_plan_consent: None,
        },
    )
    .await;
    let FrontendEvent::MergeConfirmationRequired { revisions, .. } = sink.next().await.unwrap().payload else {
        panic!("changed revision status must require fresh consent");
    };
    assert_eq!(revisions[0].status, "active");
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root.clone(),
            confirmed_revisions: revisions,
            design_plan_consent: None,
        },
    )
    .await;
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::MergeWhenReadyAccepted { .. }
    ));
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root.clone(),
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::MergeWhenReadyAccepted { .. }
    ));
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
        .unwrap();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root,
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    assert!(
        matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::MergeWhenReadyAccepted { .. }
        ),
        "in_review revisions have already published and must not prompt"
    );
}

/// The Direct-merge executor injected on [`ServerState`] is the same
/// object the poller's sweep host uses to continue a merge after
/// conflict resolution. The one-line `with_merge_executor` wiring in
/// `app.rs` is the production path this pins.
#[tokio::test]
async fn server_state_direct_merge_executor_sees_poller_continuation() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/brianduff/flunge/pull/998";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("resolved-head"));
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(direct_executor.clone()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "poller-continuation-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "poller-continuation-chore");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    state
        .work_db
        .start_merge_conflict_resolution(&chore.id, pr_url, "main")
        .unwrap();
    state
        .work_db
        .mark_chore_blocked_merge_conflict(&chore.id, pr_url)
        .unwrap();
    let attempt = state
        .work_db
        .insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product.id.clone())
                .work_item_id(chore.id.clone())
                .pr_url(pr_url)
                .pr_number(998)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base")
                .head_sha_before("old-head")
                .build(),
        )
        .unwrap()
        .unwrap();
    state
        .work_db
        .clear_chore_blocked_merge_conflict(&chore.id, pr_url)
        .unwrap();
    state
        .work_db
        .mark_conflict_resolution_succeeded_at_rung(&attempt.id, Some("resolved-head"), 1)
        .unwrap();

    let probe = boss_engine_merge_poller::tests::StubProbe::new();
    probe.set(
        pr_url,
        boss_engine_merge_poller::PrLifecycleState::Open(boss_engine_merge_poller::OpenPrStatus::clean()),
    );
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;

    assert_eq!(
        direct_executor.calls.lock().unwrap().as_slice(),
        &[pr_url.to_owned()],
        "the injected ServerState executor must be the one the poller continuation calls"
    );
    server.verify().await;
}

fn merge_audit_events(db: &boss_work_db::WorkDb, item: &str) -> Vec<serde_json::Value> {
    db.list_task_field_audit(item)
        .unwrap()
        .iter()
        .filter(|row| row.property == "merge_intent")
        .map(|row| serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap())
        .collect()
}

#[tokio::test]
async fn direct_merge_rate_limit_accepts_standing_request_without_refusal_toast() {
    for unread_head in [false, true] {
        let server = MockServer::start().await;
        let mut executor =
            FakeDirectMergeExecutor::failing(boss_engine_runtime::merge_when_ready::MergeFailure::NotAnswered(
                "GraphQL: API rate limit already exceeded for user ID 401512.".into(),
            ));
        executor.unread_head = unread_head;
        let executor = Arc::new(executor);
        let (state, _temp) = test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(executor));
        let product = create_test_product_with_repo(
            &state.work_db,
            "retry-product",
            Some("git@github.com:brianduff/flunge.git"),
        );
        let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Retry merge");
        let url = "https://github.com/brianduff/flunge/pull/993";
        state
            .work_db
            .update_work_item(
                &chore.id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some(url.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        state
            .work_db
            .update_task_pr_poll_state(
                &chore.id,
                boss_work_db::PrPollStateInput {
                    caller: "merge_retry_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some("displayed-head"),
                    ..Default::default()
                },
            )
            .unwrap();
        let sink = make_session_sink();
        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            boss_protocol::rpc::MergeWhenReady {
                confirmed_revisions: vec![],
                work_item_id: chore.id.clone(),
                design_plan_consent: None,
            },
        )
        .await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::MergeWhenReadyAccepted { .. }
        ));
        let intent = state.work_db.active_merge_intent(&chore.id, url).unwrap().unwrap();
        assert_eq!(
            intent.approved_head_sha.as_deref(),
            Some(if unread_head { "displayed-head" } else { "unused-head" })
        );
        assert!(
            intent
                .detail
                .as_deref()
                .unwrap()
                .starts_with("GitHub rate limit; Boss will retry automatically")
        );
        assert!(
            !state
                .work_db
                .merge_retry_due(&intent.id, boss_engine_utils::epoch_time::now_epoch_secs())
                .unwrap()
        );
        assert!(
            state
                .work_db
                .get_active_github_merge_intent(&chore.id, url)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn direct_merge_rate_limit_refuses_immediately_when_transient_retry_kill_switch_is_off() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::failing(
        boss_engine_runtime::merge_when_ready::MergeFailure::NotAnswered(
            "GraphQL: API rate limit already exceeded for user ID 401512.".into(),
        ),
    ));
    let (state, _temp) = test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(executor));
    state
        .feature_flags
        .set(boss_feature_flags::MERGE_TRANSIENT_RETRY_FLAG, false)
        .unwrap();
    let product = create_test_product_with_repo(
        &state.work_db,
        "retry-off-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "Retry merge off");
    let url = "https://github.com/brianduff/flunge/pull/994";
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(url.into()),
                ..Default::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
            design_plan_consent: None,
        },
    )
    .await;
    match sink.next().await.unwrap().payload {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "GitHub is rate-limiting this merge; try again shortly.");
        }
        other => panic!("expected WorkError, got {other:?}"),
    }
    assert!(state.work_db.active_merge_intent(&chore.id, url).unwrap().is_none());
}

#[tokio::test]
async fn pushed_revision_merges_without_confirmation() {
    let server = MockServer::start().await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/979";
    let (product, root) = seed_trunk_queue_chore(&state.work_db, "delivered fix", pr_url);
    seed_active_trunk_intent(&state.work_db, &root, pr_url, Some("testing"));
    let revision = create_test_chore_manual(&state.work_db, product, "pushed revision");
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'in_review' WHERE id = ?1",
            rusqlite::params![revision.id, root],
        )
        .unwrap();
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: root,
            confirmed_revisions: vec![],
            design_plan_consent: None,
        },
    )
    .await;
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::MergeWhenReadyAccepted { .. }
    ));
}

#[tokio::test]
async fn findings_database_error_keeps_summary_rpc_available() {
    let server = MockServer::start().await;
    let (state, _temp) = test_server_state(trunk_client_for(server.uri()));
    let pr_url = "https://github.com/brianduff/flunge/pull/980";
    let (_, root) = seed_trunk_queue_chore(&state.work_db, "guide", pr_url);
    state
        .work_db
        .persist_pr_review_guide_source_capture(
            &root,
            1,
            boss_work_db::PrSourceCaptureTrigger::Creation,
            &boss_engine_runtime::test_support::source_capture_packet(pr_url, "base", "head"),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute("DROP TABLE pr_review_verdicts", [])
        .unwrap();
    let sink = make_session_sink();
    super::super::review_guide::handle_get_review_guide_summary(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::GetReviewGuideSummary {
            root_task_id: root,
            series_id: None,
        },
    )
    .await;
    let FrontendEvent::ReviewGuideSummary { summary: Some(summary) } = sink.next().await.unwrap().payload else {
        panic!("supplement failure must not become WorkError");
    };
    assert!(summary.findings.is_none());
}

#[test]
fn trunk_merge_hold_adopts_a_draft_only_on_the_intent_branch() {
    let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
    let pr_url = "https://github.com/brianduff/flunge/pull/2144";
    let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "draft-adoption", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, None);
    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    state
        .work_db
        .record_draft_pr_intent_for_execution(&work_item_id, false, None, Some("feature"))
        .unwrap();

    assert!(hold_trunk_merge_for_draft(
        &state.work_db,
        &work_item_id,
        pr_url,
        &intent.id,
        Some("feature"),
        true,
    ));
    assert!(state.work_db.draft_publication(pr_url).unwrap().is_some());
}

#[test]
fn trunk_merge_hold_refuses_a_draft_on_another_branch() {
    let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
    let pr_url = "https://github.com/brianduff/flunge/pull/2145";
    let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "draft-branch", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, None);
    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    state
        .work_db
        .record_draft_pr_intent_for_execution(&work_item_id, false, None, Some("someone/else"))
        .unwrap();

    assert!(!hold_trunk_merge_for_draft(
        &state.work_db,
        &work_item_id,
        pr_url,
        &intent.id,
        Some("feature"),
        true,
    ));
    assert_eq!(state.work_db.draft_publication(pr_url).unwrap(), None);
}

#[test]
fn trunk_merge_hold_with_branch_gate_off_adopts_any_branch() {
    let (state, _temp) = test_server_state(trunk_client_for("http://unused.invalid".to_owned()));
    let pr_url = "https://github.com/brianduff/flunge/pull/2146";
    let (_, work_item_id) = seed_trunk_queue_chore(&state.work_db, "draft-gate-off", pr_url);
    seed_active_trunk_intent(&state.work_db, &work_item_id, pr_url, None);
    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&work_item_id)
        .unwrap()
        .unwrap();
    state
        .work_db
        .record_draft_pr_intent_for_execution(&work_item_id, false, None, Some("someone/else"))
        .unwrap();

    assert!(hold_trunk_merge_for_draft(
        &state.work_db,
        &work_item_id,
        pr_url,
        &intent.id,
        Some("feature"),
        false,
    ));
    assert!(state.work_db.draft_publication(pr_url).unwrap().is_some());
}
