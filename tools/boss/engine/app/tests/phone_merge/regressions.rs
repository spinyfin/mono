use super::*;
use boss_execution_contracts::{CubeRepoHandle, CubeWorkspaceLease, RebaseOutcome};
use boss_protocol_client::v1::{MergeDropReason, MergeState, MergeWaitReason};
use std::path::Path;

struct FailingRebase {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

boss_engine_runtime::stub_cube_client! { [boss_execution_contracts] FailingRebase {
    async fn ensure_repo(&self, _origin: &str) -> anyhow::Result<CubeRepoHandle> {
        Ok(CubeRepoHandle { repo_id: "test-repo".into() })
    }
    async fn lease_workspace(&self, _repo_id: &str, _task: &str, _prefer: Option<&str>, _allow_dirty: bool, _exclude: &[&str]) -> anyhow::Result<CubeWorkspaceLease> {
        Ok(CubeWorkspaceLease {
            lease_id: "test-lease".into(), workspace_id: "test-workspace".into(),
            workspace_path: "/tmp/phone-merge-test".into(), dirty_verified: None,
        })
    }
    async fn goto_workspace(&self, _path: &Path, _pr: u64) -> anyhow::Result<()> { Ok(()) }
    async fn rebase_workspace(&self, _path: &Path, _pr: u64) -> anyhow::Result<RebaseOutcome> {
        self.entered.notify_one();
        self.release.notified().await;
        anyhow::bail!("private rebase diagnostic")
    }
    async fn release_workspace(&self, _lease: &str) -> anyhow::Result<()> { Ok(()) }
} }

fn request(root: &str, token: &str, head: &str) -> ClientMergeWhenReadyRequest {
    ClientMergeWhenReadyRequest {
        work_item_id: root.into(),
        client_request_id: token.into(),
        expected_head_sha: head.into(),
        design_plan_consent: None,
    }
}

#[tokio::test]
async fn accepted_ci_rebase_is_durable_waiting_then_dropped_out_on_failure() {
    let cube = Arc::new(FailingRebase {
        entered: Default::default(),
        release: Default::default(),
    });
    let (state, _dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(cube.clone())
            .merge_probe(Arc::new(PhoneHeadProbe { head: Some("head") }))
            .build(),
    );
    let runtime = state.board_runtime();
    let product = create_test_product_with_repo(&state.work_db, "rebase", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 601, Some("head"));
    let pr = "https://github.com/spinyfin/mono/pull/601";
    state.work_db.mark_chore_blocked_ci_failure(&root, pr, None).unwrap();
    state
        .work_db
        .begin_merge_preparation(&root, pr, "Earlier request")
        .unwrap();
    state
        .work_db
        .fail_merge_preparation(
            &root,
            pr,
            boss_work_db::MergePreparationFailure::BaseUpdate,
            "Earlier request stopped.",
        )
        .unwrap();
    let old = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();

    let reply = runtime
        .merge_when_ready(pair_ios_caller(&runtime), request(&root, "rebase-request", "head"))
        .await
        .unwrap();
    assert_eq!(reply.outcome, i32::from(ClientMergeOutcome::Accepted));
    tokio::time::timeout(std::time::Duration::from_secs(5), cube.entered.notified())
        .await
        .unwrap();
    let waiting = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
    assert_eq!(waiting.state, i32::from(MergeState::Waiting));
    assert_eq!(waiting.waiting_on, i32::from(MergeWaitReason::BaseUpdate));
    assert_ne!(waiting.attempt_id, old.attempt_id);
    assert!(!waiting.can_merge);
    // A second adapter represents another device/reopened sheet.
    let other = state
        .board_runtime()
        .get_work_item(&root)
        .await
        .unwrap()
        .card
        .unwrap()
        .merge
        .unwrap();
    assert_eq!(waiting, other);
    cube.release.notify_one();
    let dropped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let current = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
            if current.state == i32::from(MergeState::DroppedOut) {
                break current;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(dropped.attempt_id, waiting.attempt_id);
    assert_eq!(dropped.drop_reason, i32::from(MergeDropReason::Blocked));
    assert!(dropped.detail.contains("could not be updated"));
    assert!(!dropped.detail.contains("private rebase diagnostic"));
}

#[tokio::test]
async fn unavailable_merge_facts_leave_the_board_readable() {
    let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let product = create_test_product_with_repo(&state.work_db, "board", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 602, Some("head"));
    assert!(
        runtime
            .load_navigator_snapshot(&product.id)
            .await
            .unwrap()
            .cards
            .iter()
            .any(|c| c.root_id == root && c.merge.is_some())
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("DROP TABLE merge_preparations")
        .unwrap();
    let snapshot = runtime.load_navigator_snapshot(&product.id).await.unwrap();
    let card = snapshot
        .cards
        .iter()
        .find(|c| c.root_id == root)
        .expect("card survives optional query failure");
    assert!(card.merge.is_none());
}

#[tokio::test]
async fn conflict_storage_error_is_internal_and_plain() {
    let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let product = create_test_product_with_repo(&state.work_db, "storage", Some("git@github.com:spinyfin/mono.git"));
    state
        .work_db
        .set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let root = seed_ready_chore(&state.work_db, &product.id, 603, Some("sha-repair"));
    state
        .work_db
        .update_task_pr_poll_state(
            &root,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("sha-repair"),
                ..Default::default()
            },
        )
        .unwrap();
    state.work_db.connect().unwrap().execute_batch(
        "CREATE TRIGGER fail_trunk_insert BEFORE INSERT ON trunk_merge_intents BEGIN SELECT RAISE(ABORT, 'private database diagnostic'); END;"
    ).unwrap();
    let error = runtime
        .merge_when_ready(
            pair_ios_caller(&runtime),
            request(&root, "storage-failure", "sha-repair"),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.message().contains("could not be saved"));
    assert!(!error.message().contains("private database diagnostic"));
}

#[tokio::test]
async fn parked_conflict_revision_is_retryable_on_card_and_both_transports() {
    for phone in [false, true] {
        let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
        let product =
            create_test_product_with_repo(&state.work_db, "conflict", Some("git@github.com:spinyfin/mono.git"));
        let root = seed_ready_chore(&state.work_db, &product.id, 604, Some("sha-repair"));
        let pr = "https://github.com/spinyfin/mono/pull/604";
        let revision = state
            .work_db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .description("repair conflict")
                    .created_via("merge-conflict:test")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let attempt = state
            .work_db
            .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
                product_id: product.id.clone(),
                work_item_id: root.clone(),
                pr_url: pr.into(),
                pr_number: 604,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base".into()),
                head_sha_before: Some("sha-repair".into()),
            })
            .unwrap()
            .unwrap();
        state
            .work_db
            .set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        state
            .work_db
            .mark_conflict_resolution_failed(&attempt.id, "repair stopped")
            .unwrap();
        for execution in state.work_db.list_executions(Some(&revision.id)).unwrap() {
            state.work_db.cancel_execution(&execution.id).unwrap();
        }
        state
            .work_db
            .update_work_item(
                &revision.id,
                WorkItemPatch {
                    status: Some("blocked".into()),
                    blocked_reason: Some("worker_failed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!state.work_db.has_live_conflict_revision_for_pr(pr).unwrap());
        let prior_executions = state.work_db.list_executions(Some(&revision.id)).unwrap();
        // A failed worker is retryable only while the PR still conflicts.
        // Once it is mergeable, Mac must include that open revision in its confirmation.
        state
            .work_db
            .clear_chore_blocked_merge_conflict(&root, pr)
            .unwrap()
            .expect("return the parent PR to review");
        let reply = mac_merge(&state, &root).await;
        let FrontendEvent::MergeConfirmationRequired { revisions, .. } = reply else {
            panic!("an open revision on a mergeable PR needs confirmation: {reply:?}");
        };
        assert!(revisions.iter().any(|open| open.id == revision.id));
        state
            .work_db
            .begin_merge_preparation(&root, pr, "Earlier base update")
            .unwrap();
        state
            .work_db
            .fail_merge_preparation(
                &root,
                pr,
                boss_work_db::MergePreparationFailure::BaseUpdate,
                "Earlier base update stopped.",
            )
            .unwrap();
        state
            .work_db
            .update_task_pr_poll_state(
                &root,
                PrPollStateInput {
                    caller: "test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "conflicting",
                    pr_head_sha: Some("sha-repair"),
                    ..Default::default()
                },
            )
            .unwrap();
        let card = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
        assert!(card.can_merge, "{}", card.refusal_detail);
        if phone {
            let reply = runtime
                .merge_when_ready(pair_ios_caller(&runtime), request(&root, "retry", "sha-repair"))
                .await
                .unwrap();
            assert_eq!(
                reply.outcome,
                i32::from(ClientMergeOutcome::Accepted),
                "{}",
                reply.detail
            );
        } else {
            assert!(matches!(
                mac_merge(&state, &root).await,
                FrontendEvent::MergeWhenReadyAccepted { .. }
            ));
        }
        let retried = state
            .work_db
            .latest_execution_for_work_item(&revision.id)
            .unwrap()
            .expect("accepting the retry must queue work for the parked revision");
        assert_eq!(retried.work_item_id, revision.id);
        assert!(!prior_executions.iter().any(|old| old.id == retried.id));
        assert!(state.work_db.has_live_conflict_revision_for_pr(pr).unwrap());
        let progress = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
        assert_eq!(progress.state, i32::from(MergeState::Waiting));
        assert_eq!(progress.waiting_on, i32::from(MergeWaitReason::ConflictResolution));
    }
}

#[tokio::test]
async fn failed_head_wait_retry_is_refused_until_github_observes_the_push() {
    let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let product = create_test_product_with_repo(&state.work_db, "head-wait", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 605, Some("sha-repair"));
    let pr = "https://github.com/spinyfin/mono/pull/605";
    state.work_db.mark_chore_blocked_ci_failure(&root, pr, None).unwrap();
    state
        .work_db
        .record_ci_merge_rebase(&root, pr, "main", Some("sha-repair"), None)
        .unwrap();
    state
        .work_db
        .begin_merge_preparation(&root, pr, "Updating the PR.")
        .unwrap();
    state
        .work_db
        .fail_merge_preparation(
            &root,
            pr,
            boss_work_db::MergePreparationFailure::HeadWait,
            "GitHub has not picked up the updated PR yet.",
        )
        .unwrap();
    let before = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
    let reply = runtime
        .merge_when_ready(
            pair_ios_caller(&runtime),
            request(&root, "retry-head-wait", "sha-repair"),
        )
        .await
        .unwrap();
    assert_eq!(reply.outcome, i32::from(ClientMergeOutcome::Refused));
    assert_eq!(reply.refusal_reason, i32::from(ClientMergeRefusalReason::GithubRefused));
    assert!(reply.detail.contains("previous PR commit"));
    let after = runtime.get_work_item(&root).await.unwrap().card.unwrap().merge.unwrap();
    assert_eq!(after.state, i32::from(MergeState::DroppedOut));
    assert_eq!(after.attempt_id, before.attempt_id);
}

#[tokio::test]
async fn disabling_mac_shared_merge_gates_restores_admission_without_preparations() {
    let (state, _runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let product = create_test_product_with_repo(&state.work_db, "legacy-mac", Some("git@github.com:spinyfin/mono.git"));
    let root = seed_ready_chore(&state.work_db, &product.id, 606, Some("sha-legacy"));
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("DROP TABLE merge_preparations")
        .unwrap();

    // With mac_shared_merge_gates enabled (default), reading merge_preparations fails Mac admission.
    let refused = mac_merge(&state, &root).await;
    assert!(
        matches!(refused, FrontendEvent::WorkError { .. }),
        "expected storage error when mac_shared_merge_gates is enabled, got {refused:?}"
    );

    // With mac_shared_merge_gates disabled, Mac admission succeeds without reading merge_preparations.
    state
        .feature_flags
        .set(boss_feature_flags::MAC_SHARED_MERGE_GATES_FLAG, false)
        .unwrap();
    let accepted = mac_merge(&state, &root).await;
    assert!(
        matches!(accepted, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "expected Mac merge acceptance when mac_shared_merge_gates is disabled, got {accepted:?}"
    );
}
