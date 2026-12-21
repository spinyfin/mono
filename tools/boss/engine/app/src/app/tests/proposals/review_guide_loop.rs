use super::*;
use crate::app::comments;
use boss_engine_runtime::test_support::{counting_source_collector, seed_published_guide, source_capture_packet};
use boss_protocol::{CommentAnchor, CreateCommentInput, CreateExecutionInput, GuideCommentDisposition};
use boss_work_db::{FakePrStateChecker, PrOpenState, ReviseDocInput, ReviseDocOutcome};
use std::sync::atomic::{AtomicUsize, Ordering};

async fn comment_request(state: &Arc<ServerState>, req: FrontendRequest) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, Some(std::process::id() as libc::pid_t));
    match req {
        r @ FrontendRequest::CommentsCreate { .. } => comments::handle_comments_create(ctx, r).await,
        r @ FrontendRequest::CommentsReviseDoc { .. } => comments::handle_comments_revise_doc(ctx, r).await,
        r @ FrontendRequest::CommentsRecordGuideOutcome { .. } => {
            comments::handle_comments_record_guide_outcome(ctx, r).await;
        }
        _ => panic!("unsupported comment request"),
    }
    sink.close();
    let event = sink.next().await.unwrap().payload;
    assert!(sink.next().await.is_none());
    event
}

#[tokio::test]
async fn revision_delivery_automatically_regenerates_guide_and_preserves_feedback() {
    let (state, dir) = test_server_state_with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    *state.app_pid.lock().unwrap() = Some(std::process::id() as libc::pid_t);
    let db = &state.work_db;
    let (root, series) = seed_published_guide(db, 9);
    let pr_url = "https://github.com/acme/widget/pull/9";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget' WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let old_id = db
        .get_pr_review_guide_summary_for_root(&root)
        .unwrap()
        .unwrap()
        .readable_version_id
        .unwrap();
    let old_version = db.get_pr_review_guide_version(&old_id).unwrap().unwrap();
    let product_id = db.get_work_item(&root).unwrap().product_id().to_owned();
    db.update_product(
        &product_id,
        boss_protocol::WorkItemPatch {
            repo_remote_url: Some("https://github.com/acme/widget".into()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let tasks_before_save = db.list_tasks(&product_id, None, None, false).unwrap().len();
    let response = comment_request(
        &state,
        FrontendRequest::CommentsCreate {
            input: CreateCommentInput::builder()
                .artifact_kind("pr_review_guide")
                .artifact_id(&series)
                .anchor(CommentAnchor {
                    exact: "Original quote".into(),
                    ..Default::default()
                })
                .body("Stop retrying permission errors and add a regression test.")
                .author("user:test")
                .doc_version("hash")
                .plain_text_projection_version(1)
                .build(),
            guide_version_id: Some(old_id.clone()),
        },
    )
    .await;
    let FrontendEvent::CommentResult { comment } = response else {
        panic!("{response:?}")
    };
    let original_context = comment.guide_context.clone().unwrap();
    db.set_comment_intent(&comment.id, "revision", 1.0).unwrap();
    // Saving the comment alone must not create a revision.
    assert_eq!(
        db.list_tasks(&product_id, None, None, false).unwrap().len(),
        tasks_before_save
    );
    assert!(db.get_comment(&comment.id).unwrap().unwrap().revise_task_id.is_none());
    // Submit through the production Revise PR handler (app authority).
    let response = comment_request(
        &state,
        FrontendRequest::CommentsReviseDoc {
            input: ReviseDocInput::builder()
                .artifact_kind("pr_review_guide")
                .artifact_id(&series)
                .build(),
        },
    )
    .await;
    let FrontendEvent::CommentsReviseDocResult {
        outcome:
            ReviseDocOutcome::Created {
                task_id,
                pr_url: revision_pr,
                ..
            },
    } = response
    else {
        panic!("expected a same-PR revision: {response:?}")
    };
    assert_eq!(revision_pr.as_deref(), Some(pr_url));
    assert_eq!(
        db.get_comment(&comment.id).unwrap().unwrap().revise_task_id.as_deref(),
        Some(task_id.as_str())
    );
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task_id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "mono",
        "lease",
        "ws",
        dir.path().to_str().unwrap(),
    )
    .unwrap();
    // This synthetic worker has no leased checkout or unpublished edits.
    // Model completed workspace teardown before testing guide regeneration.
    db.clear_execution_workspace(&execution.id).unwrap();
    let response = comment_request(
        &state,
        FrontendRequest::CommentsRecordGuideOutcome {
            run_id: execution.id.clone(),
            comment_id: comment.id.clone(),
            disposition: GuideCommentDisposition::SourceChanged,
            body: "Retry now stops on permission errors; the regression test covers it.".into(),
            // Completion must cause regeneration without a manual retry request.
            request_regeneration: false,
        },
    )
    .await;
    assert!(matches!(response, FrontendEvent::CommentResult { .. }), "{response:?}");
    assert!(db.live_pr_review_guide_attempts_for_series(&series).unwrap().is_empty());

    // Subscribe before completion can spawn capture. The capture task publishes
    // a root-card invalidation after persisting and enqueuing the fresh guide.
    let updates = make_session_sink();
    let session = "review-guide-regeneration";
    state.topic_broker.register_session(session, updates.clone()).await;
    state
        .topic_broker
        .subscribe(session, &[boss_protocol::work_product_topic(&product_id)])
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    // A revision's declared delivery records the head it finished at, and
    // the guide's source capture pins that head. It is the head the source
    // packet below describes.
    let verifier = boss_engine_completion::tests::StubBranchVerifier::ok("boss/test");
    verifier.set_fresh_head_oid(Ok("revised-head".to_owned())).await;
    let handler = boss_engine_completion::integration_handler(db.clone(), pr_url)
        .with_branch_verifier(verifier)
        .with_collaborators(boss_engine_runtime::completion_adapters::completion_collaborators())
        .with_feature_flags(state.feature_flags.clone())
        .with_publisher(state.publisher.clone())
        .with_source_packet_collector(counting_source_collector(
            calls.clone(),
            source_capture_packet(pr_url, "base", "revised-head"),
        ));
    boss_engine_completion::tests::report_pr_created(db, &execution.id, pr_url);
    let outcome = handler
        .finalize_declared_run_done(&execution.id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, boss_engine_completion::StopOutcome::PrDetected { .. }),
        "{outcome:?}"
    );
    // Notifications are wakeups; re-read authoritative state because the broker
    // can coalesce invalidations. Bazel's test timeout is the hang guard.
    // Capture can enqueue before the completion post-effects release the
    // revision hold. Drive the normal reconciliation pass that dispatches the
    // queued guide once that writer has finished.
    // Simulate worker exit completing the revision execution and any admitted
    // pre-merge review so the family is quiet and ready for its guide.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE work_item_id IN (?1, ?2)",
            [&root, &task_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed' WHERE cycle_root_id = ?1",
            [&root],
        )
        .unwrap();
    }
    // Wait for the completion source capture to persist, then fire the
    // ready-triggered guide enqueue (simulating the poller seeing green checks
    // with no live writers).
    loop {
        if db
            .get_latest_pr_review_guide_source_capture(&root)
            .unwrap()
            .is_some_and(|c| c.packet.head_sha == "revised-head")
        {
            break;
        }
        updates.next().await.expect("guide capture subscription closed");
    }
    assert!(
        boss_engine_completion::review_guide_capture::enqueue_review_guide_when_ready(
            db,
            &state.feature_flags,
            &root,
            pr_url,
            "revised-head",
        )
    );
    let attempts = loop {
        db.reconcile_pr_review_guide_attempts_with_live_runs(&Default::default(), &|_| false)
            .unwrap();
        let attempts = db.live_pr_review_guide_attempts_for_series(&series).unwrap();
        if attempts.first().is_some_and(|attempt| attempt.execution_id.is_some()) {
            break attempts;
        }
        updates.next().await.expect("guide capture subscription closed");
    };
    let guide_execution = attempts[0].execution_id.as_deref().unwrap();
    // Subscribe before reading status: dispatch may already have started, or
    // its execution_started notification will wake us after the DB commit.
    state
        .topic_broker
        .subscribe(session, &[boss_protocol::execution_topic(guide_execution)])
        .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while db.get_execution(guide_execution).unwrap().status != ExecutionStatus::Running {
        db.reconcile_pr_review_guide_attempts_with_live_runs(&Default::default(), &|_| false)
            .unwrap();
        let _ = state.execution_coordinator.drain_ready_queue_for_test().await;
        let exec = db.get_execution(guide_execution).unwrap();
        if exec.status == ExecutionStatus::Running {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for guide_execution {guide_execution} to start; status={:?}",
            exec.status,
        );
        let _ = tokio::time::timeout(std::time::Duration::from_millis(100), updates.next()).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(attempts.len(), 1);
    let refreshed = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(refreshed.lifecycle, "generating");
    assert_eq!(refreshed.readable_version_id.as_deref(), Some(old_id.as_str()));
    assert_ne!(
        refreshed.selected_comparison_id.as_deref(),
        Some(original_context.comparison_id.as_str())
    );
    let capture = db.get_latest_pr_review_guide_source_capture(&root).unwrap().unwrap();
    assert_eq!(capture.trigger, "completion");
    assert_eq!(capture.packet.head_sha, "revised-head");

    db.record_execution_launch_config(guide_execution, "codex", "gpt-6-astra", None)
        .unwrap();
    assert_eq!(
        boss_engine_completion::driver_transcript::driver_for_spawned_execution(db, guide_execution)
            .unwrap()
            .descriptor()
            .name,
        "codex"
    );
    let pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(pid, guide_execution.to_owned());
    let guide = "# Revised retry guide\n## Orientation\nPermission errors used to retry; they now stop immediately.\n## Changed since the previous version\nPermission errors now stop immediately.\n## Problem\nPermission errors used to retry.\n## Implementation\nStop immediately.\n## Example\nA permission error returns once.\n## Review\nCheck the regression test.\n## Evidence\nThe revision added a permission-error regression test.";
    let (proposal, _) = submitted(
        call_with_peer(
            &state,
            Some(pid),
            submit_request(
                guide_execution,
                ProposalKind::ReviewGuide,
                json!({"body_markdown": guide}),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied, "{proposal:?}");
    assert_eq!(
        db.get_execution(guide_execution).unwrap().status,
        ExecutionStatus::Completed
    );
    let ready = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(ready.lifecycle, "ready");
    let new_id = ready.readable_version_id.unwrap();
    assert_ne!(new_id, old_id);
    let new_version = db.get_pr_review_guide_version(&new_id).unwrap().unwrap();
    assert_eq!(new_version.markdown, guide);
    assert_eq!(new_version.comparison_id, attempts[0].comparison_id);
    assert_ne!(new_version.comparison_id, old_version.comparison_id);
    assert_eq!(db.get_pr_review_guide_version(&old_id).unwrap().unwrap(), old_version);
    let preserved = db.get_comment(&comment.id).unwrap().unwrap();
    assert_eq!(preserved.status, boss_protocol::COMMENT_STATUS_RESOLVED);
    assert_eq!(preserved.guide_context, Some(original_context));
    assert_eq!(preserved.revise_task_id.as_deref(), Some(task_id.as_str()));
}

#[tokio::test]
async fn review_guide_submission_cannot_bind_to_another_execution_or_a_chore() {
    let fx = WorkerFixture::new();
    let mismatched = call_with_peer(
        &fx.server_state,
        Some(fx.peer_pid),
        submit_request(
            "exec_other",
            ProposalKind::ReviewGuide,
            json!({"body_markdown": "# Guide"}),
        ),
    )
    .await;
    assert!(matches!(mismatched, FrontendEvent::ProposalRejected { .. }));
    let response = call_with_peer(
        &fx.server_state,
        Some(fx.peer_pid),
        submit_request(
            &fx.execution_id,
            ProposalKind::ReviewGuide,
            json!({"body_markdown": "# Guide"}),
        ),
    )
    .await;
    let FrontendEvent::ProposalRejected { error } = response else {
        panic!("{response:?}")
    };
    assert_eq!(error.code, ProposalErrorCode::NotAccepted);
    assert!(
        error.message.contains("no running review-guide attempt"),
        "{}",
        error.message
    );
    assert!(
        fx.server_state
            .work_db
            .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::ReviewGuide)
            .unwrap()
            .is_empty(),
        "a refused guide must not leave a stored proposal row behind",
    );
}

#[tokio::test]
async fn review_guide_submission_publishes_for_its_attributed_codex_execution() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_product(db);
    let root = boss_engine_runtime::test_support::create_active_chore(db, &product, "guide producer");
    let (series, comparison) = boss_engine_runtime::test_support::seed_review_guide_series(db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    let execution = db.create_pr_review_guide_execution(&comparison, "acme/widget").unwrap();
    db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
        .unwrap();
    db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.record_execution_launch_config(&execution.id, "codex", "gpt-6-astra", None)
        .unwrap();
    let pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(pid, execution.id.clone());
    let guide = "# Guide\n## Orientation\nA change.\n## Problem\n## Implementation\n## Example\n## Review\n## Evidence\nNo validation results reported; no screenshots registered.";
    let request = || {
        submit_request(
            &execution.id,
            ProposalKind::ReviewGuide,
            json!({"body_markdown": guide}),
        )
    };
    // Persist the guide but stop before the handler's finalization step.
    // A live caller must be able to replay this acknowledgement safely.
    let validated =
        boss_engine_proposal_validation::validate_payload(ProposalKind::ReviewGuide, &json!({"body_markdown": guide}))
            .unwrap();
    let key = boss_engine_proposal_validation::derive_idempotency_key(
        &execution.id,
        ProposalKind::ReviewGuide,
        &validated.canonical_json,
    );
    let persisted = boss_engine_runtime::review_guide_validation::submit_worker_proposal_with_flags(
        db,
        boss_work_db::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &execution.work_item_id,
            kind: ProposalKind::ReviewGuide,
            payload_json: &validated.canonical_json,
            idempotency_key: &key,
        },
        false,
    )
    .unwrap()
    .unwrap();
    assert!(!persisted.already_submitted);
    assert!(db.get_execution(&execution.id).unwrap().status.is_live());
    let response = call_with_peer(&state, Some(pid), request()).await;
    let FrontendEvent::ProposalSubmitted {
        proposal,
        already_submitted,
    } = response
    else {
        panic!("{response:?}")
    };
    assert!(already_submitted);
    assert_eq!(proposal.id, persisted.proposal.id);
    assert_eq!(proposal.state, ProposalState::Applied);
    assert_eq!(proposal.applied_ref.as_deref(), Some(attempt.id.as_str()));
    let summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(summary.lifecycle, "ready");
    let version = db
        .get_pr_review_guide_version(&summary.readable_version_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(version.markdown, guide);
    assert!(db.get_execution(&execution.id).unwrap().status.is_terminal());
    // The same key recovers its acknowledgement after finalization.
    state.worker_registry.register(pid, execution.id.clone());
    let replay = call_with_peer(&state, Some(pid), request()).await;
    let (replayed, already) = submitted(replay);
    assert!(already);
    assert_eq!(replayed.id, proposal.id);
    assert_eq!(state.worker_registry.lookup_with_ancestor_walk(pid), Some(execution.id));
}

#[tokio::test]
async fn review_guide_invented_link_is_rejected_and_a_corrected_resubmission_publishes() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_product(db);
    let root = boss_engine_runtime::test_support::create_active_chore(db, &product, "guide producer");
    let (series, comparison) = boss_engine_runtime::test_support::seed_review_guide_series(db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    let execution = db.create_pr_review_guide_execution(&comparison, "acme/widget").unwrap();
    db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
        .unwrap();
    db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.record_execution_launch_config(&execution.id, "codex", "gpt-6-astra", None)
        .unwrap();
    let pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(pid, execution.id.clone());
    let invented = "# Guide\n## Orientation\nA change.\n## Problem\nSee [x](https://github.com/acme/widget/blob/deadbeefdeadbeefdeadbeefdeadbeefdeadbeef/src/retry.rs#L1)\n## Implementation\n## Example\n## Review\n## Evidence\nNo validation results reported; no screenshots registered.";
    let rejected = call_with_peer(
        &state,
        Some(pid),
        submit_request(
            &execution.id,
            ProposalKind::ReviewGuide,
            json!({"body_markdown": invented}),
        ),
    )
    .await;
    // Refused before anything is stored: the worker sees the reason, and
    // the corrected resubmission below is a fresh submission, not a replay.
    let FrontendEvent::ProposalRejected { error } = rejected else {
        panic!("{rejected:?}")
    };
    assert_eq!(error.code, ProposalErrorCode::NotAccepted);
    assert!(
        error
            .message
            .contains("does not resolve to source at the recorded head or merge-base revision"),
        "{:?}",
        error.message
    );
    assert!(
        db.list_worker_proposals_for_execution(&execution.id, ProposalKind::ReviewGuide)
            .unwrap()
            .is_empty(),
        "a refused guide must not leave a stored proposal row behind",
    );
    let still_running = db
        .pr_review_guide_attempt_for_execution(&execution.id)
        .unwrap()
        .unwrap();
    assert_eq!(still_running.status, "running");
    assert!(!db.get_execution(&execution.id).unwrap().status.is_terminal());
    let corrected = "# Guide\n## Orientation\nA change.\n## Problem\n## Implementation\n## Example\n## Review\n## Evidence\nNo validation results reported; no screenshots registered.";
    let published = call_with_peer(
        &state,
        Some(pid),
        submit_request(
            &execution.id,
            ProposalKind::ReviewGuide,
            json!({"body_markdown": corrected}),
        ),
    )
    .await;
    let FrontendEvent::ProposalSubmitted {
        proposal,
        already_submitted,
    } = published
    else {
        panic!("{published:?}")
    };
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Applied);
    let summary = db.get_pr_review_guide_summary_for_root(&root).unwrap().unwrap();
    assert_eq!(summary.lifecycle, "ready");
}
