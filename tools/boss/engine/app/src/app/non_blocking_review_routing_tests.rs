use super::*;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_protocol::{
    NonBlockingFindingRouteAction, NonBlockingReviewRoutingRejectionReason, ProposalKind, ReviewVerdictProposalPayload,
    TaskKind, TaskStatus, WorkerTierDenialReason,
};
use boss_work_db::{
    CreateExecutionInput, PrOpenState, PrStateChecker, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, ReviewVerdictInput,
};

struct FixedPrChecker(PrOpenState);

impl PrStateChecker for FixedPrChecker {
    fn check(&self, _pr_url: &str) -> anyhow::Result<PrOpenState> {
        Ok(self.0.clone())
    }
}

fn test_state(pr_state: PrOpenState) -> (Arc<ServerState>, tempfile::TempDir) {
    super::super::tests::test_server_state_with_pr_state_checker(Arc::new(FixedPrChecker(pr_state)))
}

async fn send(state: &Arc<ServerState>, request: FrontendRequest) -> FrontendEvent {
    let (shutdown, _rx) = oneshot::channel();
    let sink = Arc::new(SessionSink::new(
        shutdown,
        crate::app::frontend_metrics::test_registry(),
    ));
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("nb-routing-test")
        .request_id("nb-routing-req")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    dispatch::dispatch_request(ctx, request, false).await;
    sink.next().await.unwrap().payload
}

fn seed_verdict(state: &ServerState) -> (String, String) {
    let product = create_test_product_with_repo(
        &state.work_db,
        "example/repo",
        Some("https://github.com/example/repo.git"),
    );
    let root = create_test_chore_manual(&state.work_db, product.id, "Owner PR #77");
    let pr_url = "https://github.com/example/repo/pull/77";
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks
             SET status = 'in_review', pr_url = ?2, pr_head_sha = 'sha_77',
                 ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            rusqlite::params![root.id, pr_url],
        )
        .unwrap();
    }
    let exec = state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let conn = state.work_db.connect().unwrap();
    let payload = ReviewVerdictProposalPayload {
        batch_id: "rb_77".into(),
        verdict: serde_json::json!({
            "batch_id": "rb_77",
            "pr_url": pr_url,
            "target_sha": "sha_77",
            "phase": "pre_merge",
            "summary": "Two non-blocking findings",
            "revision_warranted": false,
            "findings": [
                {
                    "id": "f1",
                    "severity": "low",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/lib.rs",
                    "title": "First finding",
                    "detail": "Fix first finding.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "f2",
                    "severity": "low",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/lib.rs",
                    "title": "Second finding",
                    "detail": "Fix second finding.",
                    "sources": ["claude-2"]
                }
            ],
            "contradictions": []
        }),
    };
    let proposal_id = "prp_nb_77";
    conn.execute(
        "INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, idempotency_key, payload_json, state, created_at, decided_at)
         VALUES (?1, ?2, ?3, ?4, 'idem_nb_77', ?5, 'applied', '1000', '1000')",
        rusqlite::params![
            proposal_id,
            exec.id,
            root.id,
            ProposalKind::ReviewVerdict.as_str(),
            serde_json::to_string(&payload).unwrap(),
        ],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &exec.id,
        &root.id,
        &ReviewVerdictInput {
            head_sha: Some("sha_77".into()),
            findings_count: 2,
            revision_warranted: false,
            gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
    let verdict_id: String = conn
        .query_row(
            "SELECT id FROM pr_review_verdicts WHERE execution_id = ?1 ORDER BY rowid DESC LIMIT 1",
            rusqlite::params![exec.id],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE pr_review_verdicts SET proposal_id = ?2 WHERE id = ?1",
        rusqlite::params![verdict_id, proposal_id],
    )
    .unwrap();
    (root.id, verdict_id)
}

#[tokio::test]
async fn dispatch_reads_and_routes_both_actions_and_honours_runtime_kill_switch() {
    let (state, _dir) = test_state(PrOpenState::Open);
    let (root_id, verdict_id) = seed_verdict(&state);

    // Default-on kill switch: read reports routing_enabled = true and both findings.
    let read_event = send(
        &state,
        FrontendRequest::GetNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: None,
        },
    )
    .await;
    match read_event {
        FrontendEvent::NonBlockingReviewFindingsResult {
            verdict_id: got_vid,
            routing_enabled,
            total_count,
            routed_count,
            remaining_count,
            findings,
            ..
        } => {
            assert_eq!(got_vid, verdict_id);
            assert!(routing_enabled);
            assert_eq!(total_count, 2);
            assert_eq!(routed_count, 0);
            assert_eq!(remaining_count, 2);
            assert_eq!(findings.len(), 2);
        }
        other => panic!("expected NonBlockingReviewFindingsResult, got {other:?}"),
    }

    // Turn kill switch OFF: read reports routing_enabled = false; both mutations refuse cleanly.
    state
        .feature_flags
        .set(boss_feature_flags::NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG, false)
        .unwrap();
    let read_disabled = send(
        &state,
        FrontendRequest::GetNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: Some(verdict_id.clone()),
        },
    )
    .await;
    assert!(matches!(
        read_disabled,
        FrontendEvent::NonBlockingReviewFindingsResult {
            routing_enabled: false,
            ..
        }
    ));
    for req in [
        FrontendRequest::FixNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: verdict_id.clone(),
            head_sha: Some("sha_77".into()),
            finding_ids: Some(vec!["f1".into()]),
        },
        FrontendRequest::FollowUpNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: verdict_id.clone(),
            head_sha: Some("sha_77".into()),
            finding_ids: Some(vec!["f2".into()]),
        },
    ] {
        match send(&state, req).await {
            FrontendEvent::NonBlockingReviewFindingsRoutingRejected { reason, .. } => {
                assert_eq!(reason, NonBlockingReviewRoutingRejectionReason::FeatureDisabled);
            }
            other => panic!("expected FeatureDisabled rejection, got {other:?}"),
        }
    }

    // Turn kill switch back ON: FixInPr routes f1, FollowUpAfterMerge routes f2.
    state
        .feature_flags
        .set(boss_feature_flags::NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG, true)
        .unwrap();
    let fix_event = send(
        &state,
        FrontendRequest::FixNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: verdict_id.clone(),
            head_sha: Some("sha_77".into()),
            finding_ids: Some(vec!["f1".into()]),
        },
    )
    .await;
    match fix_event {
        FrontendEvent::NonBlockingReviewFindingsRouted {
            action,
            routed_finding_ids,
            destinations,
            summary,
            ..
        } => {
            assert_eq!(action, NonBlockingFindingRouteAction::FixInPr);
            assert_eq!(routed_finding_ids, vec!["f1"]);
            assert_eq!(destinations.len(), 1);
            assert_eq!(destinations[0].kind, TaskKind::Revision);
            assert!(destinations[0].created);
            assert_eq!(summary.routed_count, 1);
            assert_eq!(summary.remaining_count, 1);
        }
        other => panic!("expected NonBlockingReviewFindingsRouted, got {other:?}"),
    }

    let fu_event = send(
        &state,
        FrontendRequest::FollowUpNonBlockingReviewFindings {
            work_item_id: root_id.clone(),
            verdict_id: verdict_id.clone(),
            head_sha: Some("sha_77".into()),
            finding_ids: Some(vec!["f2".into()]),
        },
    )
    .await;
    match fu_event {
        FrontendEvent::NonBlockingReviewFindingsRouted {
            action,
            routed_finding_ids,
            destinations,
            summary,
            ..
        } => {
            assert_eq!(action, NonBlockingFindingRouteAction::FollowUpAfterMerge);
            assert_eq!(routed_finding_ids, vec!["f2"]);
            assert_eq!(destinations.len(), 1);
            assert_eq!(destinations[0].kind, TaskKind::Followup);
            assert_eq!(destinations[0].status, TaskStatus::Blocked);
            assert!(destinations[0].created);
            assert_eq!(summary.routed_count, 2);
            assert_eq!(summary.remaining_count, 0);
        }
        other => panic!("expected NonBlockingReviewFindingsRouted, got {other:?}"),
    }
}

#[tokio::test]
async fn dispatch_refuses_fix_in_pr_for_closed_pr_and_denies_background_coordinator() {
    let (state, _dir) = test_state(PrOpenState::ClosedUnmerged);
    let (root_id, verdict_id) = seed_verdict(&state);

    let fix_req = FrontendRequest::FixNonBlockingReviewFindings {
        work_item_id: root_id.clone(),
        verdict_id: verdict_id.clone(),
        head_sha: Some("sha_77".into()),
        finding_ids: None,
    };
    // Background coordinator is denied with HumanOnly.
    let denial = state
        .coordinator_denial(&PeerClass::BackgroundCoordinator, Some(99999), &fix_req)
        .expect("background coordinator must be denied");
    assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly);

    let fu_req = FrontendRequest::FollowUpNonBlockingReviewFindings {
        work_item_id: root_id.clone(),
        verdict_id: verdict_id.clone(),
        head_sha: Some("sha_77".into()),
        finding_ids: None,
    };
    let denial = state
        .coordinator_denial(&PeerClass::BackgroundCoordinator, Some(99999), &fu_req)
        .expect("background coordinator must be denied");
    assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly);

    // Owner calling FixInPr against a closed PR gets typed PrNotOpen refusal.
    match send(&state, fix_req).await {
        FrontendEvent::NonBlockingReviewFindingsRoutingRejected { reason, .. } => {
            assert_eq!(reason, NonBlockingReviewRoutingRejectionReason::PrNotOpen);
        }
        other => panic!("expected PrNotOpen rejection, got {other:?}"),
    }
}
