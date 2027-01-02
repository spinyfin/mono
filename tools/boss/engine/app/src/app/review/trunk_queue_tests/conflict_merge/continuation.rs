use super::*;
use boss_work_db::WorkDbTestCreators;

/// A Merge press on a `blocked: merge_conflict` card belonging to a
/// `trunk_queue` product with no prior Trunk intent creates a parked Trunk
/// continuation (`boss:superseded_by_conflict`) with the configured target
/// branch instead of falling through to the Direct merge executor.
#[tokio::test]
async fn blocked_conflict_press_on_trunk_product_preserves_trunk_mechanism() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) = state_with(
        Some(executor.clone()),
        conflicting_probe(),
        trunk_client_for(server.uri()),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2160";
    let (product_id, id) = seed_trunk_queue_chore(&state.work_db, "trunk-blocked-conflict", pr);
    state.work_db.mark_chore_blocked_merge_conflict(&id, pr).unwrap();
    assert!(
        state.work_db.get_active_trunk_merge_intent(&id).unwrap().is_none(),
        "starts with no active Trunk intent"
    );

    assert_accepted(press_merge(&state, &id).await);

    assert!(
        trunk_state_eventually(
            &state,
            &id,
            boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
        )
        .await,
        "must create a parked Trunk intent with the configured target branch"
    );
    let trunk_intent = state
        .work_db
        .get_active_trunk_merge_intent(&id)
        .unwrap()
        .expect("parked Trunk intent");
    assert_eq!(trunk_intent.target_branch, "main");
    assert!(
        loop_until(|| chore(&state, &id).merge_queue_state.as_deref() == Some("resolving_conflicts")).await,
        "card enters resolving_conflicts"
    );

    finish_resolution_and_resubmit(&state, &server, &product_id, &id, pr, executor.as_ref(), 0).await;
}

/// A Merge press on a `blocked: merge_conflict` card runs the open-revision
/// confirmation step first and attaches the confirmation snapshot so
/// `resume_after_conflict` does not later stop the merge over already-open
/// revisions.
#[tokio::test]
async fn blocked_conflict_press_requires_open_revision_confirmation_and_preserves_snapshot() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) = state_with(
        Some(executor.clone()),
        conflicting_probe(),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "blocked-confirm-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2161";
    let id = in_review_chore(&state.work_db, &product.id, "blocked-confirm", pr);
    state.work_db.mark_chore_blocked_merge_conflict(&id, pr).unwrap();

    // Attach an open chain revision to the parent chore.
    let rev = state
        .work_db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Open revision")
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();

    // First press without confirmation must ask for MergeConfirmationRequired.
    let revisions = match press_merge(&state, &id).await {
        FrontendEvent::MergeConfirmationRequired {
            work_item_id,
            revisions,
        } => {
            assert_eq!(work_item_id, id);
            assert!(revisions.iter().any(|r| r.id == rev.id), "{revisions:?}");
            revisions
        }
        other => panic!("expected MergeConfirmationRequired, got {other:?}"),
    };

    // Second press with confirmed revisions is accepted and attaches the snapshot.
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: id.clone(),
            confirmed_revisions: revisions,
            design_plan_consent: None,
        },
    )
    .await;
    let response = tokio::time::timeout(Duration::from_secs(15), sink.next())
        .await
        .expect("answered")
        .expect("event")
        .payload;
    assert_accepted(response);
    let card = chore(&state, &id);
    assert_eq!(
        card.merge_queue_state.as_deref(),
        Some("resolving_conflicts"),
        "{card:?}; attempts: {:?}",
        state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .unwrap()
    );
    assert!(state.work_db.get_active_github_merge_intent(&id, pr).unwrap().is_none());

    // After conflict resolution unblocks the card, `resume_after_conflict`
    // sees the attached confirmation snapshot and proceeds with the merge.
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: id.clone(),
        product_id: product.id,
        pr_url: pr.to_owned(),
    };
    boss_engine_runtime::merge_when_ready::resume_after_conflict(
        &state.work_db,
        &boss_execution_contracts::NoopExecutionPublisher,
        &candidate,
        executor.as_ref(),
    )
    .await;
    assert!(
        state.work_db.active_merge_intent(&id, pr).unwrap().is_some(),
        "confirmed open revision must not stop resume_after_conflict"
    );
    assert_eq!(
        state.work_db.merge_stopped_reason(&id).unwrap(),
        None,
        "confirmed open revision must not stop resume_after_conflict"
    );
}

/// When acceptance was already sent (`reply_already_sent = true`,
/// e.g. after a CI-merge rebase) and Trunk refuses due to a conflict, conflict
/// handoff still runs (parking the Trunk intent and starting resolution) while
/// suppressing duplicate responses and avoiding `ci_merge_rebase_arm_failed`.
#[tokio::test]
async fn post_ci_rebase_trunk_conflict_refusal_hands_off_without_duplicate_reply_or_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(422).set_body_string("pull request has merge conflicts"))
        .mount(&server)
        .await;
    let executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) = state_with(
        Some(executor.clone()),
        conflicting_probe(),
        trunk_client_for(server.uri()),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2162";
    let (product_id, id) = seed_trunk_queue_chore(&state.work_db, "trunk-post-ci-conflict", pr);
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some("ci_failure".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

    let sink = make_session_sink();
    handle_trunk_queue_merge(
        state.clone(),
        state.work_db.clone(),
        sink.clone(),
        "req-post-ci".to_owned(),
        TrunkQueueMergeRequest::builder()
            .product_id(product_id.clone())
            .work_item_id(id.clone())
            .pr_url(pr)
            .target_branch("main")
            .retire_stale_and_retry(true)
            .kick_pr_reconciler(true)
            .publish_reason("ci_merge_rebase_trunk_submitted")
            .after_rebase(AfterRebaseRecord {
                base_branch: "main".to_owned(),
                head_sha_before: Some("old-head".to_owned()),
                rebased_head_sha: Some("new-head".to_owned()),
            })
            .reply_already_sent(true)
            .build(),
    )
    .await;

    assert!(
        trunk_state_eventually(
            &state,
            &id,
            boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
        )
        .await,
        "post-CI-rebase conflict refusal must park the Trunk intent instead of deleting it"
    );
    assert!(
        loop_until(|| !state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .unwrap()
            .is_empty())
        .await,
        "conflict resolution must be started"
    );
    let task = chore(&state, &id);
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));
    assert!(
        task.blocked_detail
            .as_deref()
            .is_none_or(|d| !d.contains("trunk queue submission failed")),
        "must not surface ci_merge_rebase_arm_failed, got {:?}",
        task.blocked_detail
    );
    // No duplicate response should have been sent on the sink.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sink.next())
            .await
            .is_err(),
        "must suppress duplicate reply when reply_already_sent is true"
    );
    finish_resolution_and_resubmit(&state, &server, &product_id, &id, pr, executor.as_ref(), 1).await;
}

/// When Trunk refuses a submission and GitHub still
/// reports `mergeable == UNKNOWN`, the Trunk intent is parked and the standing
/// request is retained durably so background reconciliation can advance it to
/// `awaiting_resubmit` once GitHub settles without requiring a second press.
#[tokio::test]
async fn trunk_refusal_with_unknown_mergeability_retains_durable_reconciliation_state() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(422).set_body_string("mergeability unknown"))
        .mount(&server)
        .await;
    let unknown_probe: Option<Arc<dyn MergeProbe>> = Some(Arc::new(FixedMergeProbe(OpenPrMergeability::Unknown)));
    let executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) = state_with(Some(executor.clone()), unknown_probe, trunk_client_for(server.uri()));
    let pr = "https://github.com/brianduff/flunge/pull/2163";
    let (product_id, id) = seed_trunk_queue_chore(&state.work_db, "trunk-unknown-refusal", pr);

    assert_accepted(press_merge(&state, &id).await);

    assert!(
        trunk_state_eventually(
            &state,
            &id,
            boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
        )
        .await,
        "Trunk intent must remain parked instead of rolling back"
    );
    assert!(
        loop_until(|| {
            state
                .work_db
                .active_merge_intent(&id, pr)
                .unwrap()
                .is_some_and(|i| i.reason.as_deref() == Some(boss_work_db::MERGE_INTENT_CLAIMED_REASON))
        })
        .await,
        "standing merge request must retain its durable claim while GitHub is UNKNOWN"
    );

    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: id.clone(),
        product_id: product_id.clone(),
        pr_url: pr.to_owned(),
    };
    let conflicting = FixedMergeProbe(OpenPrMergeability::Conflict).probe(pr).await.unwrap();
    boss_engine_runtime::conflict_watch::on_conflict_detected(
        &state.work_db,
        state.publisher.as_ref(),
        None,
        &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        &candidate,
        &conflicting,
    )
    .await;
    let card = chore(&state, &id);
    assert_eq!(
        card.merge_queue_state.as_deref(),
        Some("resolving_conflicts"),
        "{card:?}; attempts: {:?}",
        state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .unwrap()
    );
    assert!(state.work_db.get_active_github_merge_intent(&id, pr).unwrap().is_none());
    assert!(state.work_db.get_active_github_merge_intent(&id, pr).unwrap().is_none());
    assert!(chore(&state, &id).merge_intent.unwrap().is_active());
    finish_resolution_and_resubmit(&state, &server, &product_id, &id, pr, executor.as_ref(), 1).await;
}

/// Finish the remediation's worker, retire the conflict via production code,
/// then run the queue poller against the mock Trunk HTTP service.
async fn finish_resolution_and_resubmit(
    state: &Arc<ServerState>,
    server: &MockServer,
    product: &str,
    id: &str,
    pr: &str,
    executor: &FakeDirectMergeExecutor,
    initial_submits: usize,
) {
    let attempt = state
        .work_db
        .active_conflict_resolution_for_work_item(id)
        .unwrap()
        .expect("resolution attempt");
    if let Some(revision) = &attempt.revision_task_id {
        state
            .work_db
            .update_work_item(
                revision,
                WorkItemPatch {
                    status: Some("done".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: id.to_owned(),
        product_id: product.to_owned(),
        pr_url: pr.to_owned(),
    };
    assert!(
        boss_engine_runtime::conflict_watch::on_resolved(
            &state.work_db,
            state.publisher.as_ref(),
            None,
            &candidate,
            &[],
            "MERGEABLE",
            "CLEAN"
        )
        .await
    );
    let intent = state.work_db.get_active_trunk_merge_intent(id).unwrap().unwrap();
    assert_eq!(
        intent.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT)
    );
    assert!(state.work_db.active_merge_intent(id, pr).unwrap().is_some());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.iter().filter(|r| r.url.path() == "/submitPullRequest").count(),
        initial_submits
    );
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/getQueue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"state":"RUNNING", "branch":intent.target_branch, "enqueuedPullRequests":[]}),
        ))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"targetBranch":intent.target_branch}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(server)
        .await;
    let mut poller = boss_engine_merge_poller::trunk_queue_poller::TrunkQueueProbe::new();
    let outcome = poller
        .run_pass(
            &boss_engine_merge_poller::trunk_queue_poller::TrunkSweepContext {
                work_db: &state.work_db,
                publisher: state.publisher.as_ref(),
                api: &state.trunk_client,
                contract_fetcher: &boss_engine_merge_poller::queue_ci_contract::ProviderFetcher,
            },
            std::time::Instant::now(),
        )
        .await;
    assert_eq!(outcome.resubmits, 1, "{outcome:?}; initial submits: {initial_submits}");
    assert_eq!(executor.calls.lock().unwrap().len(), 0);
    let card = chore(state, id);
    assert!(card.merge_intent.unwrap().is_active());
    assert_eq!(card.merge_queue_state.as_deref(), Some("queued"));
    assert!(!card.merge_queue_detail.unwrap_or_default().contains("Merge paused"));
    server.verify().await;
}

#[tokio::test]
async fn non_conflict_trunk_validation_refusal_is_reported_while_github_is_unknown() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(422).set_body_string("repository is not onboarded; invalid target branch"))
        .expect(1)
        .mount(&server)
        .await;
    let executor = Arc::new(FakeDirectMergeExecutor::default());
    let (state, _temp) = state_with(
        Some(executor.clone()),
        Some(Arc::new(FixedMergeProbe(OpenPrMergeability::Unknown))),
        trunk_client_for(server.uri()),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2164";
    let (_, id) = seed_trunk_queue_chore(&state.work_db, "trunk-validation-refusal", pr);
    assert!(matches!(
        press_merge(&state, &id).await,
        FrontendEvent::WorkError { .. }
    ));
    assert!(state.work_db.get_active_trunk_merge_intent(&id).unwrap().is_none());
    assert!(state.work_db.active_merge_intent(&id, pr).unwrap().is_none());
    assert!(executor.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_revision_survives_unknown_acceptance_and_conflict_resolution() {
    struct UnsettledThenSuccess(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl boss_engine_runtime::merge_when_ready::DirectMergeExecutor for UnsettledThenSuccess {
        async fn execute(&self, _: &str) -> anyhow::Result<boss_engine_runtime::merge_when_ready::DirectMergeSuccess> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Err(boss_engine_runtime::merge_when_ready::MergeabilityUnsettled {
                    head_sha: "original-head".into(),
                }
                .into())
            } else {
                Ok(boss_engine_runtime::merge_when_ready::DirectMergeSuccess {
                    head_sha: "resolved-head".into(),
                })
            }
        }
        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            panic!("no disarm expected")
        }
    }
    let executor = Arc::new(UnsettledThenSuccess(std::sync::atomic::AtomicUsize::new(0)));
    let (state, _temp) = state_with(
        Some(executor.clone()),
        conflicting_probe(),
        trunk_client_for("http://unused.invalid".into()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "confirmed-wait",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2165";
    let id = in_review_chore(&state.work_db, &product.id, "confirmed-wait", pr);
    let existing_rev = state
        .work_db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Existing revision")
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    let revisions = match press_merge(&state, &id).await {
        FrontendEvent::MergeConfirmationRequired { revisions, .. } => revisions,
        other => panic!("{other:?}"),
    };
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        boss_protocol::rpc::MergeWhenReady {
            work_item_id: id.clone(),
            confirmed_revisions: revisions,
            design_plan_consent: None,
        },
    )
    .await;
    assert_accepted(
        tokio::time::timeout(Duration::from_secs(15), sink.next())
            .await
            .unwrap()
            .unwrap()
            .payload,
    );
    let candidate = boss_work_db::PendingMergeCheck {
        product_id: product.id,
        work_item_id: id.clone(),
        pr_url: pr.into(),
    };
    let probe = FixedMergeProbe(OpenPrMergeability::Conflict).probe(pr).await.unwrap();
    assert!(
        boss_engine_runtime::merge_when_ready::resume_waiting_merge(
            &state.work_db,
            state.publisher.as_ref(),
            &candidate,
            &probe,
            executor.as_ref()
        )
        .await
    );
    boss_engine_runtime::conflict_watch::on_conflict_detected(
        &state.work_db,
        state.publisher.as_ref(),
        None,
        &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        &candidate,
        &probe,
    )
    .await;
    let attempt = state
        .work_db
        .active_conflict_resolution_for_work_item(&id)
        .unwrap()
        .unwrap();
    let revision = attempt.revision_task_id.unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE conflict_resolutions SET head_sha_after = 'resolved-head' WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    state
        .work_db
        .update_work_item(
            &revision,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "confirmed_revision_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("resolved-head"),
                ..Default::default()
            },
        )
        .unwrap();
    let review_exec = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(boss_work_db::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&review_exec.id],
        )
        .unwrap();
    state
        .work_db
        .record_settled_review_skip(
            &review_exec.id,
            &id,
            Some("resolved-head"),
            boss_work_db::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            None,
            None,
        )
        .unwrap();
    assert!(
        boss_engine_runtime::conflict_watch::on_resolved(
            &state.work_db,
            state.publisher.as_ref(),
            None,
            &candidate,
            &[],
            "MERGEABLE",
            "CLEAN"
        )
        .await
    );
    assert!(state.work_db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
    struct EquivalentReview;

    #[async_trait::async_trait]
    impl boss_engine_runtime::merge_intent_review::RepairReview for EquivalentReview {
        async fn assess_for_ready(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &boss_engine_merge_intent_review::RepairReviewContext,
        ) -> Result<
            boss_engine_runtime::merge_intent_review::Decision,
            boss_engine_runtime::merge_intent_review::TransientFailure,
        > {
            Ok(boss_engine_runtime::merge_intent_review::Decision::Equivalent(
                "Same behavior".into(),
            ))
        }
    }

    boss_engine_runtime::merge_when_ready::resume_after_conflict(
        &state.work_db,
        state.publisher.as_ref(),
        &candidate,
        executor.as_ref(),
    )
    .await;
    assert_eq!(state.work_db.merge_stopped_reason(&id).unwrap(), None);
    state
        .work_db
        .update_work_item(
            &existing_rev.id,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    boss_engine_runtime::merge_intent::settle_after_clean_probe(
        &state.work_db,
        state.publisher.as_ref(),
        &candidate,
        executor.as_ref(),
        &EquivalentReview,
    )
    .await;
    assert_eq!(executor.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        state
            .work_db
            .get_active_github_merge_intent(&id, pr)
            .unwrap()
            .unwrap()
            .head_sha,
        "resolved-head"
    );
}
