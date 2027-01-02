use super::*;
#[tokio::test]
async fn phone_merge_trunk_checks_live_head_before_recording_even_with_standing_intent() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    for known_conflict in [false, true] {
        for (cached, live, standing, expected_reason) in [
            (
                "old-head",
                Some("new-head"),
                false,
                ClientMergeRefusalReason::HeadChanged,
            ),
            (
                "new-head",
                Some("new-head"),
                true,
                ClientMergeRefusalReason::HeadChanged,
            ),
            (
                "old-head",
                Some("new-head"),
                true,
                ClientMergeRefusalReason::HeadChanged,
            ),
            ("old-head", None, false, ClientMergeRefusalReason::HeadUnknown),
        ] {
            let queue = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&queue)
                .await;
            let trunk_client = boss_trunk_client::TrunkClient::new(
                Arc::new(boss_trunk_client::StaticTokenProvider::new("fake-token")),
                boss_trunk_client::CallConfig::new(std::time::Duration::from_secs(5)).with_base_url(queue.uri()),
            );
            let (state, _dir) = test_server_state_with_overrides(
                ServerStateOverrides::builder()
                    .trunk_client(trunk_client)
                    .merge_probe(Arc::new(PhoneHeadProbe { head: live }))
                    .build(),
            );
            let runtime = state.board_runtime();
            let product =
                create_test_product_with_repo(&state.work_db, "trunk-head", Some("git@github.com:spinyfin/mono.git"));
            state
                .work_db
                .set_product_merge_mechanism(&product.id, Some("trunk_queue"))
                .unwrap();
            let root = seed_ready_chore(&state.work_db, &product.id, 450, Some(cached));
            if known_conflict {
                state
                    .work_db
                    .update_task_pr_poll_state(
                        &root,
                        PrPollStateInput {
                            caller: "phone_merge_test",
                            ci_required_state: "success",
                            review_required_state: "approved",
                            pr_mergeable_state: "conflicting",
                            pr_head_sha: Some(cached),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            let pr = "https://github.com/spinyfin/mono/pull/450";
            state
                .work_db
                .record_draft_pr_intent_for_execution(&root, false, None, Some("feature"))
                .unwrap();
            if standing {
                state.work_db.record_merge_intent(&root, pr, Some("old-head")).unwrap();
            }
            let response = runtime
                .merge_when_ready(
                    pair_ios_caller(&runtime),
                    ClientMergeWhenReadyRequest {
                        work_item_id: root.clone(),
                        client_request_id: "trunk-head".into(),
                        expected_head_sha: "old-head".into(),
                        design_plan_consent: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Refused));
            assert_eq!(response.refusal_reason, i32::from(expected_reason));
            assert!(state.work_db.get_active_trunk_merge_intent(&root).unwrap().is_none());
            queue.verify().await;
        }
    }
}

#[tokio::test]
async fn phone_merge_continuation_adopted_head_is_still_the_same_request() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let product =
        create_test_product_with_repo(&state.work_db, "adopted-head", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 453, Some("adopted-head"));
    let intent = state
        .work_db
        .record_merge_intent(
            &root,
            "https://github.com/spinyfin/mono/pull/453",
            Some("approved-head"),
        )
        .unwrap();
    state
        .work_db
        .record_merge_intent_rearm(&intent.id, "adopted-head")
        .unwrap();
    let response = runtime
        .merge_when_ready(
            pair_ios_caller(&runtime),
            ClientMergeWhenReadyRequest {
                work_item_id: root,
                client_request_id: "adopted".into(),
                expected_head_sha: "adopted-head".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(response.outcome, i32::from(ClientMergeOutcome::AlreadyRequested));
    assert_eq!(executor.call_count(), 0);
}

#[tokio::test]
async fn phone_merge_mac_repeats_rearm_and_stale_phone_intents_refuse() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let product =
        create_test_product_with_repo(&state.work_db, "repeat-head", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 451, Some("old-head"));
    for _ in 0..2 {
        assert!(matches!(
            mac_merge(&state, &root).await,
            FrontendEvent::MergeWhenReadyAccepted { .. }
        ));
    }
    assert_eq!(executor.call_count(), 2);
    seed_ready_head(&state, &root, "new-head");
    let response = runtime
        .merge_when_ready(
            pair_ios_caller(&runtime),
            ClientMergeWhenReadyRequest {
                work_item_id: root.clone(),
                client_request_id: "stale-head".into(),
                expected_head_sha: "old-head".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        response.refusal_reason,
        i32::from(ClientMergeRefusalReason::HeadChanged)
    );
    assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(executor.call_count(), 2);
    executor.set_next_failure(MergeFailure::HeadChanged);
    let new_head_request = runtime
        .merge_when_ready(
            pair_ios_caller(&runtime),
            ClientMergeWhenReadyRequest {
                work_item_id: root,
                client_request_id: "new-head".into(),
                expected_head_sha: "new-head".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(new_head_request.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(
        new_head_request.refusal_reason,
        i32::from(ClientMergeRefusalReason::HeadChanged)
    );
    assert_eq!(executor.call_count(), 3);
}

fn seed_ready_head(state: &TestServer, root: &str, head: &str) {
    state
        .work_db
        .update_task_pr_poll_state(
            root,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(head),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn phone_merge_cancelled_rpc_retries_without_a_second_direct_execution() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let executor = Arc::new(ScriptedDirectMergeExecutor {
        entered: Some(entered.clone()),
        hold_gate: Some(gate.clone()),
        ..Default::default()
    });
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let product = create_test_product_with_repo(
        &state.work_db,
        "cancelled-rpc",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let root = seed_ready_chore(&state.work_db, &product.id, 452, Some("head"));
    let caller = pair_ios_caller(&runtime);
    let request = ClientMergeWhenReadyRequest {
        work_item_id: root,
        client_request_id: "cancelled".into(),
        expected_head_sha: "head".into(),
        design_plan_consent: None,
    };
    let first = {
        let runtime = runtime.clone();
        let caller = caller.clone();
        let request = request.clone();
        tokio::spawn(async move { runtime.merge_when_ready(caller, request).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    gate.notify_one();
    let retried = runtime.merge_when_ready(caller.clone(), request.clone()).await.unwrap();
    let replayed = runtime.merge_when_ready(caller, request).await.unwrap();
    assert_eq!(retried, replayed);
    assert_eq!(retried.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(executor.call_count(), 1);
}

#[tokio::test]
async fn phone_merge_unknown_and_non_task_items_return_not_found() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let caller = pair_ios_caller(&runtime);
    let product = create_test_product_with_repo(
        &state.work_db,
        "not-found-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );

    for (idx, bad_id) in ["nope", "task_missing", product.id.as_str(), "cmt_missing"]
        .into_iter()
        .enumerate()
    {
        let err = runtime
            .merge_when_ready(
                caller.clone(),
                ClientMergeWhenReadyRequest {
                    work_item_id: bad_id.into(),
                    client_request_id: format!("nf-{idx}"),
                    expected_head_sha: "sha-1".into(),
                    design_plan_consent: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound, "expected NOT_FOUND for {bad_id}");
    }
    assert_eq!(executor.call_count(), 0);
}

#[tokio::test]
async fn phone_merge_kill_switch_off_returns_unimplemented_and_leaves_mac_unaffected() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let caller = pair_ios_caller(&runtime);
    let product = create_test_product_with_repo(
        &state.work_db,
        "flag-off-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let task_id = seed_ready_chore(&state.work_db, &product.id, 101, Some("sha-flag"));

    state.feature_flags.set(CLIENT_MERGE_WHEN_READY_FLAG, false).unwrap();

    let err = runtime
        .merge_when_ready(
            caller,
            ClientMergeWhenReadyRequest {
                work_item_id: task_id.clone(),
                client_request_id: "req-flag-off".into(),
                expected_head_sha: "sha-flag".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unimplemented);
    assert_eq!(executor.call_count(), 0);

    let snap = runtime.load_navigator_snapshot(&product.id).await.unwrap();
    assert!(snap.cards.iter().all(|c| c.merge.is_none()));
    let item = runtime.get_work_item(&task_id).await.unwrap();
    assert!(item.card.unwrap().merge.is_none());

    // Mac path remains completely unaffected by the phone kill switch.
    let mac_reply = mac_merge(&state, &task_id).await;
    assert!(matches!(mac_reply, FrontendEvent::MergeWhenReadyAccepted { .. }));
    assert_eq!(executor.call_count(), 1);
}

#[tokio::test]
async fn phone_merge_covers_every_typed_refusal_reason_and_merges_nothing() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let caller = pair_ios_caller(&runtime);
    let product = create_test_product_with_repo(
        &state.work_db,
        "refusals-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let mut observed_reasons = BTreeSet::<&'static str>::new();
    let mut req_seq = 0u64;

    let mut expect_refused = async |task_id: String, head: &str, expected: ClientMergeRefusalReason| {
        req_seq += 1;
        let resp = runtime
            .merge_when_ready(
                caller.clone(),
                ClientMergeWhenReadyRequest {
                    work_item_id: task_id.clone(),
                    client_request_id: format!("refuse-{req_seq}"),
                    expected_head_sha: head.into(),
                    design_plan_consent: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            resp.outcome,
            i32::from(ClientMergeOutcome::Refused),
            "expected Refused({expected:?}) for {task_id}, got {resp:?}"
        );
        let actual = ClientMergeRefusalReason::try_from(resp.refusal_reason).unwrap();
        assert_eq!(actual, expected, "detail: {}", resp.detail);
        assert!(!resp.detail.trim().is_empty());
        observed_reasons.insert(refusal_bucket(actual).expect("non-unspecified refusal reason"));
    };

    // 1. HeadUnknown
    let head_unknown = seed_ready_chore(&state.work_db, &product.id, 201, None);
    expect_refused(head_unknown, "sha-any", ClientMergeRefusalReason::HeadUnknown).await;

    // 2. HeadChanged (pre-flight mismatch — must not invoke DirectMergeExecutor)
    let head_changed = seed_ready_chore(&state.work_db, &product.id, 202, Some("sha-new"));
    expect_refused(head_changed.clone(), "sha-old", ClientMergeRefusalReason::HeadChanged).await;
    assert_eq!(executor.call_count(), 0, "pre-flight head mismatch must merge nothing");

    // 2b. HeadChanged (live executor reports moved head — must disarm and leave no active intent)
    executor.set_next_success("sha-moved-live");
    expect_refused(head_changed.clone(), "sha-new", ClientMergeRefusalReason::HeadChanged).await;
    assert_eq!(executor.take_calls().len(), 1);
    assert!(
        state
            .work_db
            .get_active_github_merge_intent(&head_changed, "https://github.com/spinyfin/mono/pull/202")
            .unwrap()
            .is_none()
    );

    // 3. NoPullRequest
    let no_pr = create_test_chore_manual(&state.work_db, product.id.clone(), "No PR");
    state
        .work_db
        .update_work_item(
            &no_pr.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
    expect_refused(no_pr.id, "sha-1", ClientMergeRefusalReason::NoPullRequest).await;

    // 4. NotInReview
    let active_task = create_test_chore_manual(&state.work_db, product.id.clone(), "Still coding");
    state
        .work_db
        .update_work_item(
            &active_task.id,
            WorkItemPatch {
                status: Some("active".into()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/204".into()),
                ..Default::default()
            },
        )
        .unwrap();
    expect_refused(active_task.id, "sha-1", ClientMergeRefusalReason::NotInReview).await;

    // 5. Parked
    let parked = seed_ready_chore(&state.work_db, &product.id, 205, Some("sha-205"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '1700000000' WHERE id = ?1", [&parked])
        .unwrap();
    expect_refused(parked, "sha-205", ClientMergeRefusalReason::Parked).await;

    // 6. ChangesRequested
    let changes_req = seed_ready_chore(&state.work_db, &product.id, 206, Some("sha-206"));
    state
        .work_db
        .update_task_pr_poll_state(
            &changes_req,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "changes_requested",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("sha-206"),
                ..Default::default()
            },
        )
        .unwrap();
    expect_refused(changes_req, "sha-206", ClientMergeRefusalReason::ChangesRequested).await;

    // 7-10. Blocked reasons: ReviewFindings, OpenQuestion, DeletionSignoff, PrerequisitePending,
    // plus open -> answered -> dismissed question lifecycle on both GetWorkItem and MergeWhenReady.
    for (idx, (blocked_reason, expected)) in [
        ("review_feedback", ClientMergeRefusalReason::ReviewFindings),
        ("awaiting_operator_answer", ClientMergeRefusalReason::OpenQuestion),
        ("deletion_signoff", ClientMergeRefusalReason::DeletionSignoff),
        ("dependency", ClientMergeRefusalReason::PrerequisitePending),
    ]
    .into_iter()
    .enumerate()
    {
        let id = seed_ready_chore(&state.work_db, &product.id, 210 + idx as u32, Some("sha-blk"));
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                rusqlite::params![id, blocked_reason],
            )
            .unwrap();
        expect_refused(id, "sha-blk", expected).await;
    }
    let q_id = seed_ready_chore(&state.work_db, &product.id, 3717, Some("1dbb486ba5b9"));
    let q_json = r#"{"text":"Proceed?","answer_type":{"kind":"yes_no"},"explanation":"Context:\nC.\nYes:\nY.\nNo:\nN.\nRecommendation:\nYes."}"#;
    for (qid, dismiss) in [("oq_ans", false), ("oq_dis", true)] {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&q_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at) VALUES (?1, ?2, ?3, 'open', '1700000100')",
            rusqlite::params![qid, q_id, q_json],
        )
        .unwrap();
        drop(conn);
        let open = runtime.get_work_item(&q_id).await.unwrap().card.unwrap().merge.unwrap();
        assert_eq!(open.refusal_reason, i32::from(ClientMergeRefusalReason::OpenQuestion));
        assert_eq!(
            open.refusal_detail,
            "Answer the open question on this item before merging."
        );
        if dismiss {
            state
                .work_db
                .dismiss_operator_question_from(&q_id, Some(qid), None, "human", None)
                .unwrap();
            let expected =
                "This item’s question was dismissed; start it again or move it back to Review before merging.";
            let item = runtime.get_work_item(&q_id).await.unwrap();
            assert!(item.owner_questions.is_empty());
            let merge = item.card.unwrap().merge.unwrap();
            assert_eq!(merge.refusal_reason, i32::from(ClientMergeRefusalReason::NotInReview));
            assert_eq!(merge.refusal_detail, expected);
            let req = ClientMergeWhenReadyRequest {
                work_item_id: q_id.clone(),
                client_request_id: "q-dis".into(),
                expected_head_sha: "1dbb486ba5b9".into(),
                design_plan_consent: None,
            };
            let rpc = runtime.merge_when_ready(caller.clone(), req).await.unwrap();
            assert_eq!(rpc.outcome, i32::from(ClientMergeOutcome::Refused));
            assert_eq!(rpc.refusal_reason, i32::from(ClientMergeRefusalReason::NotInReview));
            assert_eq!(rpc.detail, expected);
        } else {
            let ans = boss_protocol::OperatorAnswer::YesNo { value: true };
            state.work_db.answer_operator_question(&q_id, ans).unwrap();
            let merge = runtime.get_work_item(&q_id).await.unwrap().card.unwrap().merge.unwrap();
            assert_ne!(merge.refusal_reason, i32::from(ClientMergeRefusalReason::OpenQuestion));
            assert_ne!(
                merge.refusal_detail,
                "Answer the open question on this item before merging."
            );
        }
    }

    // 11. ChecksFailing
    let checks_failing = seed_ready_chore(&state.work_db, &product.id, 220, Some("sha-220"));
    executor.set_next_failure(MergeFailure::FailedChecks);
    expect_refused(checks_failing, "sha-220", ClientMergeRefusalReason::ChecksFailing).await;
    let _ = executor.take_calls();

    // 12. OpenRevisions
    let with_rev = seed_ready_chore(&state.work_db, &product.id, 221, Some("sha-221"));
    let _rev = state
        .work_db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&with_rev)
                .description("open revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    expect_refused(with_rev, "sha-221", ClientMergeRefusalReason::OpenRevisions).await;

    // 13. PlanApprovalRequired
    state.feature_flags.set("background_coordinator", true).unwrap();
    let design_project = state
        .work_db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.id.clone(),
            name: "Design with unapproved plan".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design_task = state
        .work_db
        .list_tasks(&product.id, Some(&design_project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == boss_protocol::TaskKind::Design)
        .expect("project design task")
        .id;
    let design_exec = state
        .work_db
        .create_execution(
            boss_work_db::CreateExecutionInput::builder()
                .work_item_id(design_task.clone())
                .kind(boss_protocol::ExecutionKind::ProjectDesign)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let design_pr_url = "https://github.com/spinyfin/mono/pull/222";
    state
        .work_db
        .update_work_item(
            &design_task,
            WorkItemPatch::builder()
                .pr_url(design_pr_url)
                .status(boss_protocol::TaskStatus::InReview.as_str())
                .build(),
        )
        .unwrap();
    state
        .work_db
        .update_task_pr_poll_state(
            &design_task,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("sha-222"),
                ..Default::default()
            },
        )
        .unwrap();
    let plan_payload = boss_protocol::ProjectPlanProposalPayload {
        design_task_id: design_task.clone(),
        submitted_execution_id: design_exec.id.clone(),
        pr_url: Some(design_pr_url.to_owned()),
        pr_head_sha: Some("sha-222".to_owned()),
        plan: boss_protocol::ProjectPlan {
            entries: vec![boss_protocol::ProjectPlanEntry {
                target_repo_remote_url: None,
                handle: None,
                id: None,
                title: "Ship phone merge".to_owned(),
                kind: boss_protocol::TaskKind::ProjectTask,
                deliverables: vec!["Merge When Ready RPC".to_owned()],
                likely_changed_files: vec!["src/lib.rs".to_owned()],
                estimated_changed_files: 1,
                estimated_changed_lines: 50,
                generated_deletions: None,
                effort: boss_protocol::EffortLevel::Small,
                reasoning: "Focused unit.".to_owned(),
                description: "Implement it.".to_owned(),
                ordinal: None,
                deferred: false,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: boss_protocol::Confidence::High,
            notes: "Bounded plan.".to_owned(),
        },
        continues: vec![],
    };
    state
        .work_db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &design_exec.id,
            work_item_id: &design_task,
            kind: boss_protocol::ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&plan_payload).unwrap(),
            idempotency_key: "plan-222",
        })
        .unwrap()
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_status = 'changes_requested' WHERE design_task_id = ?1",
            [&design_task],
        )
        .unwrap();
    expect_refused(design_task, "sha-222", ClientMergeRefusalReason::PlanApprovalRequired).await;

    // 14. ConflictMaintenanceDisabled
    let maint_prod = create_test_product_with_repo(
        &state.work_db,
        "maint-off-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
            [&maint_prod.id],
        )
        .unwrap();
    let conflicting = seed_ready_chore(&state.work_db, &maint_prod.id, 223, Some("sha-223"));
    state
        .work_db
        .update_task_pr_poll_state(
            &conflicting,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("sha-223"),
                ..Default::default()
            },
        )
        .unwrap();
    expect_refused(
        conflicting,
        "sha-223",
        ClientMergeRefusalReason::ConflictMaintenanceDisabled,
    )
    .await;

    // 15. PrClosed
    let closed_pr = seed_ready_chore(&state.work_db, &product.id, 224, Some("sha-224"));
    executor.set_next_failure(MergeFailure::Closed);
    expect_refused(closed_pr, "sha-224", ClientMergeRefusalReason::PrClosed).await;
    let _ = executor.take_calls();

    // 16. QueueWithdrawalPending
    let trunk_prod = create_test_product_with_repo(
        &state.work_db,
        "trunk-withdraw-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );
    state
        .work_db
        .set_product_merge_mechanism(&trunk_prod.id, Some("trunk_queue"))
        .unwrap();
    let withdrawing = seed_ready_chore(&state.work_db, &trunk_prod.id, 225, Some("sha-225"));
    let trunk_intent = state
        .work_db
        .insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(withdrawing.clone())
                .pr_url("https://github.com/spinyfin/mono/pull/225")
                .pr_number(225)
                .repo("spinyfin/mono")
                .target_branch("main")
                .initial_trunk_state(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
                .build(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        trunk_intent.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
    );
    expect_refused(withdrawing, "sha-225", ClientMergeRefusalReason::QueueWithdrawalPending).await;

    // 17. MergeMechanismUnavailable
    let bad_mech_prod = create_test_product_with_repo(
        &state.work_db,
        "bad-mech-prod",
        Some("git@github.com:spinyfin/mono.git"),
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE products SET merge_mechanism = 'invalid_mechanism' WHERE id = ?1",
            [&bad_mech_prod.id],
        )
        .unwrap();
    let bad_mech_task = seed_ready_chore(&state.work_db, &bad_mech_prod.id, 226, Some("sha-226"));
    expect_refused(
        bad_mech_task,
        "sha-226",
        ClientMergeRefusalReason::MergeMechanismUnavailable,
    )
    .await;

    // 18. GithubRefused
    let gh_refused = seed_ready_chore(&state.work_db, &product.id, 227, Some("sha-227"));
    executor.set_next_failure(MergeFailure::BranchRules);
    expect_refused(gh_refused, "sha-227", ClientMergeRefusalReason::GithubRefused).await;

    // A running repair is accepted as resolving conflicts, unlike disabled
    // maintenance which is still refused above.
    let repairing = seed_ready_chore(&state.work_db, &product.id, 228, Some("sha-repair"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure' WHERE id = ?1",
            [&repairing],
        )
        .unwrap();
    state
        .work_db
        .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: repairing.clone(),
            pr_url: "https://github.com/spinyfin/mono/pull/228".into(),
            pr_number: 228,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base".into()),
            head_sha_before: Some("sha-repair".into()),
        })
        .unwrap()
        .unwrap();
    req_seq += 1;
    let repairing_resp = runtime
        .merge_when_ready(
            caller.clone(),
            ClientMergeWhenReadyRequest {
                work_item_id: repairing,
                client_request_id: format!("repair-{req_seq}"),
                expected_head_sha: "sha-repair".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        repairing_resp.outcome,
        i32::from(ClientMergeOutcome::Accepted),
        "a running repair is attached, not refused: {repairing_resp:?}"
    );
    assert!(
        repairing_resp.detail.contains("Boss is resolving merge conflicts"),
        "detail: {}",
        repairing_resp.detail
    );

    // Verify every defined non-Unspecified enum number was exercised.
    // RepairInProgress remains on the wire for stability but is no longer
    // produced; skip it so the walk still fails if any live reason is missed.
    let mut num = 1i32;
    while let Ok(variant) = ClientMergeRefusalReason::try_from(num) {
        if variant != ClientMergeRefusalReason::RepairInProgress {
            let bucket = refusal_bucket(variant).expect("non-zero variant must have a bucket");
            assert!(
                observed_reasons.contains(bucket),
                "missing test coverage for refusal reason {variant:?}"
            );
        }
        num += 1;
    }
}

#[tokio::test]
async fn phone_merge_resolves_revision_records_device_audit_and_handles_repeats_and_already_merged() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let executor = Arc::new(ScriptedDirectMergeExecutor {
        hold_gate: Some(gate.clone()),
        entered: Some(entered.clone()),
        ..Default::default()
    });
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let caller = pair_ios_caller(&runtime);
    let BoardWriteCaller::PairedDevice { ref device_id } = caller else {
        unreachable!()
    };
    let product =
        create_test_product_with_repo(&state.work_db, "repeat-prod", Some("git@github.com:spinyfin/mono.git"));
    let root_id = seed_ready_chore(&state.work_db, &product.id, 301, Some("sha-301"));
    let revision = state
        .work_db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root_id)
                .description("completed revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
        .unwrap();

    // Concurrent double-tap with the same client_request_id passing the revision id.
    let req = ClientMergeWhenReadyRequest {
        work_item_id: revision.id.clone(),
        client_request_id: "ios-tap-1".into(),
        expected_head_sha: "sha-301".into(),
        design_plan_consent: None,
    };
    let first_fut = runtime.merge_when_ready(caller.clone(), req.clone());
    let second_fut = runtime.merge_when_ready(caller.clone(), req.clone());
    let release = tokio::spawn(async move {
        entered.notified().await;
        gate.notify_one();
    });
    let (first, second) = tokio::join!(first_fut, second_fut);
    release.await.unwrap();
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second);
    assert_eq!(first.root_id, root_id);
    assert_eq!(first.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(
        executor.take_calls(),
        vec![(
            "https://github.com/spinyfin/mono/pull/301".into(),
            Some("sha-301".into())
        )],
        "concurrent retry must execute the merge once against the resolved root"
    );

    // Audit ledger records the paired iOS device and client_request_id.
    let audit_rows = state.work_db.list_task_field_audit(&root_id).unwrap();
    let requested_row = audit_rows
        .iter()
        .find(|row| row.property == "merge_intent" && row.reason_code.as_deref() == Some("merge_when_ready"))
        .expect("merge_when_ready audit row");
    assert_eq!(requested_row.actor, "human");
    assert!(
        requested_row.basis.contains(device_id) && requested_row.basis.contains("ios-tap-1"),
        "audit basis must record device_id and client_request_id: {}",
        requested_row.basis
    );
    let payload: serde_json::Value =
        serde_json::from_str(requested_row.new_value.as_deref().unwrap()).expect("audit json");
    assert_eq!(payload["surface"], "ios_app");

    // Reusing client_request_id with different parameters returns ALREADY_EXISTS.
    let conflict_key = runtime
        .merge_when_ready(
            caller.clone(),
            ClientMergeWhenReadyRequest {
                work_item_id: revision.id.clone(),
                client_request_id: "ios-tap-1".into(),
                expected_head_sha: "sha-different".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(conflict_key.code(), tonic::Code::AlreadyExists);

    // Retry with the same client_request_id after lost reply replays ACCEPTED.
    let replayed = runtime.merge_when_ready(caller.clone(), req).await.unwrap();
    assert_eq!(replayed.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(executor.call_count(), 0);

    // Second tap with a new client_request_id while merge is active returns ALREADY_REQUESTED.
    let unheld_executor = ScriptedDirectMergeExecutor::new();
    let (state2, runtime2, _dir2) = setup_runtime_with_executor(unheld_executor.clone());
    let caller2 = pair_ios_caller(&runtime2);
    let prod2 = create_test_product_with_repo(
        &state2.work_db,
        "repeat-prod-2",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let root2 = seed_ready_chore(&state2.work_db, &prod2.id, 302, Some("sha-302"));
    let initial = runtime2
        .merge_when_ready(
            caller2.clone(),
            ClientMergeWhenReadyRequest {
                work_item_id: root2.clone(),
                client_request_id: "tap-a".into(),
                expected_head_sha: "sha-302".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(initial.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(unheld_executor.take_calls().len(), 1);

    let second_tap = runtime2
        .merge_when_ready(
            caller2.clone(),
            ClientMergeWhenReadyRequest {
                work_item_id: root2.clone(),
                client_request_id: "tap-b".into(),
                expected_head_sha: "sha-302".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(second_tap.outcome, i32::from(ClientMergeOutcome::AlreadyRequested));
    assert_eq!(unheld_executor.call_count(), 0);

    // Once the PR merges, a subsequent request returns ALREADY_MERGED on both Phone and Mac.
    state2
        .work_db
        .mark_chore_pr_merged(&root2, "https://github.com/spinyfin/mono/pull/302")
        .unwrap();
    let already_merged = runtime2
        .merge_when_ready(
            caller2,
            ClientMergeWhenReadyRequest {
                work_item_id: root2.clone(),
                client_request_id: "tap-c".into(),
                expected_head_sha: "sha-302".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(already_merged.outcome, i32::from(ClientMergeOutcome::AlreadyMerged));
    assert!(matches!(
        mac_merge(&state2, &root2).await,
        FrontendEvent::MergeWhenReadyAccepted { ref action, .. } if action == "already_merged"
    ));
    assert_eq!(unheld_executor.call_count(), 0);
}

#[tokio::test]
async fn phone_and_mac_requests_produce_identical_intent_and_visible_board_progress() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    let caller = pair_ios_caller(&runtime);
    let product =
        create_test_product_with_repo(&state.work_db, "parity-prod", Some("git@github.com:spinyfin/mono.git"));
    let mac_id = seed_ready_chore(&state.work_db, &product.id, 401, Some("sha-parity"));
    let phone_id = seed_ready_chore(&state.work_db, &product.id, 402, Some("sha-parity"));

    executor.set_next_success("sha-parity");
    let mac_event = mac_merge(&state, &mac_id).await;
    assert!(matches!(
        mac_event,
        FrontendEvent::MergeWhenReadyAccepted { ref action, .. } if action == "merge_requested"
    ));

    let phone_resp = runtime
        .merge_when_ready(
            caller,
            ClientMergeWhenReadyRequest {
                work_item_id: phone_id.clone(),
                client_request_id: "parity-req".into(),
                expected_head_sha: "sha-parity".into(),
                design_plan_consent: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(phone_resp.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(executor.call_count(), 2);

    // Both items record active github_merge_intents and standing merge_intents,
    // and both remain visible on the phone Ready board stream with identical merge state.
    let mac_gh = state
        .work_db
        .get_active_github_merge_intent(&mac_id, "https://github.com/spinyfin/mono/pull/401")
        .unwrap()
        .expect("Mac github_merge_intent");
    let phone_gh = state
        .work_db
        .get_active_github_merge_intent(&phone_id, "https://github.com/spinyfin/mono/pull/402")
        .unwrap()
        .expect("Phone github_merge_intent");
    assert_eq!(mac_gh.head_sha, phone_gh.head_sha);

    let mac_standing = state
        .work_db
        .active_merge_intent(&mac_id, "https://github.com/spinyfin/mono/pull/401")
        .unwrap()
        .expect("Mac standing merge_intent");
    let phone_standing = state
        .work_db
        .active_merge_intent(&phone_id, "https://github.com/spinyfin/mono/pull/402")
        .unwrap()
        .expect("Phone standing merge_intent");
    assert_eq!(mac_standing.status, phone_standing.status);
    assert_eq!(mac_standing.approved_head_sha, phone_standing.approved_head_sha);

    let snapshot = runtime.load_navigator_snapshot(&product.id).await.unwrap();
    let mac_card = snapshot
        .cards
        .iter()
        .find(|c| c.root_id == mac_id)
        .expect("Mac card on phone stream");
    let phone_card = snapshot
        .cards
        .iter()
        .find(|c| c.root_id == phone_id)
        .expect("Phone card on phone stream");
    let mac_merge_state = mac_card.merge.as_ref().expect("Mac card merge state");
    let phone_merge_state = phone_card.merge.as_ref().expect("Phone card merge state");
    assert_eq!(mac_merge_state.state, phone_merge_state.state);
    assert_eq!(mac_merge_state.can_merge, phone_merge_state.can_merge);
    assert!(!mac_merge_state.can_merge);
}

struct SeededDesignPlan {
    task_id: String,
    proposal_id: String,
    pr_url: String,
    head: String,
}

fn seed_design_plan_awaiting_signoff(
    state: &TestServer,
    product_id: &str,
    pr_number: u32,
    head: &str,
    scope_decisions: Vec<String>,
) -> SeededDesignPlan {
    let project = state
        .work_db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product_id.to_owned(),
            name: "Design with merge signoff".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design_task = state
        .work_db
        .list_tasks(product_id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == boss_protocol::TaskKind::Design)
        .expect("project design task")
        .id;
    let design_exec = state
        .work_db
        .create_execution(
            boss_work_db::CreateExecutionInput::builder()
                .work_item_id(design_task.clone())
                .kind(boss_protocol::ExecutionKind::ProjectDesign)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
    state
        .work_db
        .update_work_item(
            &design_task,
            WorkItemPatch::builder()
                .pr_url(&pr_url)
                .status(boss_protocol::TaskStatus::InReview.as_str())
                .build(),
        )
        .unwrap();
    state
        .work_db
        .update_task_pr_poll_state(
            &design_task,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(head),
                ..Default::default()
            },
        )
        .unwrap();
    let plan_payload = boss_protocol::ProjectPlanProposalPayload {
        design_task_id: design_task.clone(),
        submitted_execution_id: design_exec.id.clone(),
        pr_url: Some(pr_url.clone()),
        pr_head_sha: Some(head.to_owned()),
        plan: boss_protocol::ProjectPlan {
            entries: vec![boss_protocol::ProjectPlanEntry {
                target_repo_remote_url: None,
                handle: None,
                id: None,
                title: "Ship phone merge".to_owned(),
                kind: boss_protocol::TaskKind::ProjectTask,
                deliverables: vec!["Merge When Ready RPC".to_owned()],
                likely_changed_files: vec!["src/lib.rs".to_owned()],
                estimated_changed_files: 1,
                estimated_changed_lines: 50,
                generated_deletions: None,
                effort: boss_protocol::EffortLevel::Small,
                reasoning: "Focused unit.".to_owned(),
                description: "Implement it.".to_owned(),
                ordinal: None,
                deferred: false,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: boss_protocol::Confidence::High,
            notes: "Bounded plan.".to_owned(),
        },
        continues: vec![],
    };
    state
        .work_db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &design_exec.id,
            work_item_id: &design_task,
            kind: boss_protocol::ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&plan_payload).unwrap(),
            idempotency_key: &format!("plan-{pr_number}"),
        })
        .unwrap()
        .unwrap();
    let conn = state.work_db.connect().unwrap();
    let proposal_id: String = conn
        .query_row(
            "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design_task],
            |row| row.get(0),
        )
        .unwrap();
    let disclosures = boss_protocol::ProjectPlanMergeDisclosures {
        proposal_id: proposal_id.clone(),
        reviewed_pr_url: pr_url.clone(),
        reviewed_pr_head_sha: head.to_owned(),
        size_signoff_required: true,
        size_note: Some("All slices map cleanly to independent crate and UI boundaries.".to_owned()),
        in_scope_entry_count: 1,
        deferred_entry_count: 0,
        estimated_changed_files: 1,
        estimated_changed_lines: 50,
        scope_decisions,
    };
    conn.execute(
        "UPDATE project_plan_proposals
         SET review_status = 'awaiting_merge_approval',
             review_round = 1,
             pr_url = ?2,
             pr_head_sha = ?3,
             merge_disclosures_json = ?4
         WHERE design_task_id = ?1",
        rusqlite::params![design_task, pr_url, head, serde_json::to_string(&disclosures).unwrap()],
    )
    .unwrap();
    drop(conn);
    SeededDesignPlan {
        task_id: design_task,
        proposal_id,
        pr_url,
        head: head.to_owned(),
    }
}

#[tokio::test]
async fn phone_merge_plan_disclosures_require_matching_captured_consent() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor.clone());
    state.feature_flags.set("background_coordinator", true).unwrap();
    let product =
        create_test_product_with_repo(&state.work_db, "plan-consent", Some("git@github.com:spinyfin/mono.git"));
    let scope_decisions = vec![
        "Decision S1: Keep the phone flow in the existing work-item sheet.".to_owned(),
        "Decision S2: Reuse the engine's pinned plan approval check.".to_owned(),
    ];
    let seeded = seed_design_plan_awaiting_signoff(&state, &product.id, 601, "sha-plan-601", scope_decisions.clone());

    let item = runtime.get_work_item(&seeded.task_id).await.unwrap();
    let signoff = item.design_plan_signoff.as_ref().expect("detail signoff");
    assert_eq!(
        signoff.state,
        i32::from(boss_protocol_client::v1::DesignPlanMergeSignoffState::PendingMerge)
    );
    assert_eq!(signoff.proposal_id, seeded.proposal_id);
    assert_eq!(signoff.scope_decisions, scope_decisions);
    assert!(signoff.size_summary.contains("1 implementation task"));

    let caller = pair_ios_caller(&runtime);
    let base_request = || ClientMergeWhenReadyRequest {
        work_item_id: seeded.task_id.clone(),
        client_request_id: "plan-consent".into(),
        expected_head_sha: seeded.head.clone(),
        design_plan_consent: None,
    };
    let missing = runtime.merge_when_ready(caller.clone(), base_request()).await.unwrap();
    assert_eq!(missing.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(
        missing.refusal_reason,
        i32::from(ClientMergeRefusalReason::PlanApprovalRequired)
    );
    assert!(missing.detail.contains("did not include the plan disclosures"));

    let mut mismatched = base_request();
    mismatched.client_request_id = "plan-consent-mismatch".into();
    mismatched.design_plan_consent = Some(boss_protocol_client::v1::DesignPlanMergeConsent {
        proposal_id: "prp_wrong".into(),
        pr_url: seeded.pr_url.clone(),
        reviewed_head_sha: seeded.head.clone(),
    });
    let mismatch = runtime.merge_when_ready(caller.clone(), mismatched).await.unwrap();
    assert_eq!(mismatch.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(
        mismatch.refusal_reason,
        i32::from(ClientMergeRefusalReason::PlanApprovalRequired)
    );
    assert!(mismatch.detail.contains("no longer matches"));

    let mut accepted = base_request();
    accepted.client_request_id = "plan-consent-accepted".into();
    accepted.design_plan_consent = Some(boss_protocol_client::v1::DesignPlanMergeConsent {
        proposal_id: seeded.proposal_id.clone(),
        pr_url: seeded.pr_url.clone(),
        reviewed_head_sha: seeded.head.clone(),
    });
    let response = runtime.merge_when_ready(caller.clone(), accepted).await.unwrap();
    assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Accepted));
    assert_eq!(executor.call_count(), 1);
}

#[tokio::test]
async fn phone_merge_stale_plan_disclosures_refuse_with_recheck_copy() {
    let executor = ScriptedDirectMergeExecutor::new();
    let (state, runtime, _dir) = setup_runtime_with_executor(executor);
    state.feature_flags.set("background_coordinator", true).unwrap();
    let product = create_test_product_with_repo(&state.work_db, "plan-stale", Some("git@github.com:spinyfin/mono.git"));
    let seeded = seed_design_plan_awaiting_signoff(
        &state,
        &product.id,
        602,
        "sha-plan-602-old",
        vec!["Decision S1: Keep the old plan.".to_owned()],
    );
    state
        .work_db
        .update_task_pr_poll_state(
            &seeded.task_id,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("sha-plan-602-new"),
                ..Default::default()
            },
        )
        .unwrap();
    let item = runtime.get_work_item(&seeded.task_id).await.unwrap();
    let projected_merge = item.card.as_ref().and_then(|card| card.merge.as_ref()).unwrap();
    assert!(!projected_merge.can_merge);
    assert!(projected_merge.refusal_detail.contains("re-checked on the new commit"));
    assert!(!projected_merge.refusal_detail.contains("Mac"));
    let projected_signoff = item.design_plan_signoff.as_ref().unwrap();
    assert_eq!(
        projected_signoff.state,
        i32::from(boss_protocol_client::v1::DesignPlanMergeSignoffState::StaleHead)
    );

    let caller = pair_ios_caller(&runtime);
    let mut request = ClientMergeWhenReadyRequest {
        work_item_id: seeded.task_id,
        client_request_id: "plan-stale".into(),
        expected_head_sha: "sha-plan-602-new".into(),
        design_plan_consent: None,
    };
    request.design_plan_consent = Some(boss_protocol_client::v1::DesignPlanMergeConsent {
        proposal_id: seeded.proposal_id,
        pr_url: seeded.pr_url,
        reviewed_head_sha: seeded.head,
    });
    let response = runtime.merge_when_ready(caller, request).await.unwrap();
    assert_eq!(response.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(
        response.refusal_reason,
        i32::from(ClientMergeRefusalReason::PlanApprovalRequired)
    );
    assert!(response.detail.contains("re-checked on the new commit"));
    assert!(!response.detail.contains("Mac"));
}
