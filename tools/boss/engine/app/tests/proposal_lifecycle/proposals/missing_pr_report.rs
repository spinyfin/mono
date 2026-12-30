//! Synchronous refusal of `done --outcome delivered` when no `pr-created`
//! proposal has been applied, plus the corrected retry and every exempt case.
use super::*;
use boss_engine_completion::MISSING_PR_CREATED_REPORT_REFUSAL;

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/42";

struct SocketServer(tokio::task::JoinHandle<()>);

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn listen(state: Arc<ServerState>, path: &std::path::Path) -> SocketServer {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    SocketServer(tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let peer = peer_pid(&stream).unwrap();
            let state = state.clone();
            tokio::spawn(async move {
                handle_frontend_connection(stream, (*state).clone(), Some(peer))
                    .await
                    .unwrap();
            });
        }
    }))
}

async fn cli(socket: &std::path::Path, execution: &str, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(std::fs::canonicalize(std::env::var("BOSS_PROTOCOL_TEST_BINARY").unwrap()).unwrap())
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("BOSS_RUN_ID", execution)
        .args(["--json", "--no-engine-autostart", "--no-retry", "--socket-path"])
        .arg(socket)
        .arg("propose")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .unwrap()
}

fn verified_fixture() -> (WorkerFixture, Arc<SettableHeadRefVerifier>) {
    let verifier = Arc::new(SettableHeadRefVerifier::default());
    let fx = WorkerFixture::with_state(test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(boss_engine_app_fixtures::always_succeeds_cube())
            .execution_runner(boss_engine_app_fixtures::always_succeeds_runner())
            .branch_verifier(verifier.clone())
            .merge_probe(Arc::new(boss_engine_completion::tests::FixedStateProbe(
                boss_observation_contracts::PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus::clean()),
            )))
            .pr_detector(Arc::new(FixedPrDetector(boss_engine_completion::PrStatus::None)))
            .pr_state_checker(Arc::new(
                boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                    .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
            ))
            .workspace_diff_verifier(Arc::new(EmptyProposalWorkspace))
            .build(),
    ));
    fx.server_state
        .work_db
        .start_execution_run(
            &fx.execution_id,
            "worker",
            "repo",
            "lease",
            "workspace",
            fx._dir.path().to_str().unwrap(),
        )
        .unwrap();
    prepare_workspace_teardown(&fx.server_state, &fx.execution_id);
    verifier.set_head_ref(&format!("boss/{}", fx.execution_id));
    (fx, verifier)
}

async fn await_terminal(state: &ServerState, execution: &str) -> boss_protocol::ExecutionStatus {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let status = state.work_db.get_execution(execution).unwrap().status;
        if status.is_terminal() {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "declaration never finalized {execution}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn cli_delivered_without_pr_report_is_refused_and_exact_retry_after_reporting_finishes() {
    let (fx, _verifier) = verified_fixture();
    let state = &fx.server_state;
    let socket = fx._dir.path().join("engine.sock");
    let _server = listen(state.clone(), &socket);

    let done_args = ["done", "--outcome", "delivered", "--summary", "Published PR"];
    let refused = cli(&socket, &fx.execution_id, &done_args).await;
    assert!(
        !refused.status.success(),
        "must exit non-zero when pr-created is absent"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("boss propose pr-created --url <PR URL>"),
        "refusal must tell the worker the exact pr-created command: {stderr}"
    );
    assert!(
        stderr.contains("boss propose done --outcome delivered"),
        "refusal must tell the worker to repeat done: {stderr}"
    );

    // Nothing terminal, nothing stamped, no run_done row, no flagged attention.
    assert!(
        state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live(),
        "run must stay live after refusal"
    );
    assert_eq!(
        state.work_db.execution_run_done_outcome(&fx.execution_id).unwrap(),
        None
    );
    assert!(
        state
            .work_db
            .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::RunDone)
            .unwrap()
            .is_empty(),
        "refusal must not persist a rejected run_done row that blocks retry"
    );
    assert!(
        state
            .work_db
            .list_attention_items(&fx.execution_id)
            .unwrap()
            .iter()
            .all(|i| i.kind != boss_engine_completion::RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND)
    );

    // Report the PR, then repeat the exact same `done` command.
    let pr_out = cli(&socket, &fx.execution_id, &["pr-created", "--url", PR_URL]).await;
    assert!(pr_out.status.success(), "{}", String::from_utf8_lossy(&pr_out.stderr));
    let pr_json: Value = serde_json::from_slice(&pr_out.stdout).unwrap();
    assert_eq!(pr_json["proposal"]["state"], "applied", "{pr_json}");

    let retry = cli(&socket, &fx.execution_id, &done_args).await;
    assert!(retry.status.success(), "{}", String::from_utf8_lossy(&retry.stderr));
    let retry_json: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(retry_json["proposal"]["state"], "applied", "{retry_json}");
    assert_eq!(retry_json["already_submitted"], false, "{retry_json}");

    assert_eq!(
        await_terminal(state, &fx.execution_id).await,
        boss_protocol::ExecutionStatus::Completed
    );
    assert_eq!(
        state.work_db.task_pr_url(&fx.work_item_id).unwrap().as_deref(),
        Some(PR_URL)
    );
    assert_eq!(
        task_status(&state.work_db, &fx.work_item_id),
        boss_protocol::TaskStatus::Active,
        "item must enter review (active + bound PR) rather than blocking"
    );
}

#[tokio::test]
async fn rejected_or_malformed_pr_created_report_still_refuses_delivered() {
    for invalid in ["rejected", "malformed"] {
        let (fx, _verifier) = verified_fixture();
        let state = &fx.server_state;
        boss_engine_completion::tests::report_pr_created(&state.work_db, &fx.execution_id, PR_URL);
        if invalid == "rejected" {
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE worker_proposals SET state = 'rejected' WHERE execution_id = ?1 AND kind = 'pr_created'",
                    [&fx.execution_id],
                )
                .unwrap();
        } else {
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE worker_proposals SET payload_json = '{}' WHERE execution_id = ?1 AND kind = 'pr_created'",
                    [&fx.execution_id],
                )
                .unwrap();
        }

        let err = rejected(
            call_with_peer(
                state,
                Some(fx.peer_pid),
                submit_request(
                    &fx.execution_id,
                    ProposalKind::RunDone,
                    json!({"outcome": "delivered", "summary": "Shipped"}),
                ),
            )
            .await,
        );
        assert_eq!(err.code, ProposalErrorCode::NotAccepted, "{invalid}");
        assert_eq!(err.message, MISSING_PR_CREATED_REPORT_REFUSAL, "{invalid}");
        assert!(state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live());
        assert!(
            state
                .work_db
                .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::RunDone)
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn exempt_outcomes_proceed_without_pr_report() {
    // no-changes-needed stays live waiting for the Stop boundary.
    {
        let (fx, _verifier) = verified_fixture();
        let (proposal, _) = submitted(
            call_with_peer(
                &fx.server_state,
                Some(fx.peer_pid),
                submit_request(
                    &fx.execution_id,
                    ProposalKind::RunDone,
                    json!({"outcome": "no_changes_needed", "summary": "Already landed"}),
                ),
            )
            .await,
        );
        assert_eq!(proposal.state, ProposalState::Applied);
        assert!(
            fx.server_state
                .work_db
                .get_execution(&fx.execution_id)
                .unwrap()
                .status
                .is_live()
        );
    }
    // blocked terminalizes as Failed.
    {
        let (fx, _verifier) = verified_fixture();
        let (proposal, _) = submitted(
            call_with_peer(
                &fx.server_state,
                Some(fx.peer_pid),
                submit_request(
                    &fx.execution_id,
                    ProposalKind::RunDone,
                    json!({"outcome": "blocked", "summary": "External blocker"}),
                ),
            )
            .await,
        );
        assert_eq!(proposal.state, ProposalState::Applied);
        assert_eq!(
            await_terminal(&fx.server_state, &fx.execution_id).await,
            boss_protocol::ExecutionStatus::Failed
        );
    }
    // waiting-prerequisites is never refused by the missing-pr-created gate
    // (it reaches prerequisite validation directly).
    {
        let (fx, _verifier) = verified_fixture();
        let (proposal, _) = submitted(
            call_with_peer(
                &fx.server_state,
                Some(fx.peer_pid),
                submit_request(
                    &fx.execution_id,
                    ProposalKind::RunDone,
                    json!({"outcome": "waiting_prerequisites", "summary": "Waiting on upstream PR"}),
                ),
            )
            .await,
        );
        assert_ne!(
            proposal.decision_reason.as_deref(),
            Some(MISSING_PR_CREATED_REPORT_REFUSAL),
            "waiting-prerequisites must not be refused for missing pr-created"
        );
    }
}

#[tokio::test]
async fn non_publishing_ci_retrigger_is_exempt_without_pr_report() {
    let (fx, _verifier) = verified_fixture();
    let db = &fx.server_state.work_db;
    let product_id = match db.get_work_item(&fx.work_item_id).unwrap() {
        boss_work_db::WorkItem::Task(t) | boss_work_db::WorkItem::Chore(t) => t.product_id,
        other => panic!("expected task/chore, got {other:?}"),
    };
    db.update_work_item(
        &fx.work_item_id,
        boss_work_db::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..boss_work_db::WorkItemPatch::default()
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
            product_id,
            work_item_id: fx.work_item_id.clone(),
            pr_url: PR_URL.into(),
            pr_number: 42,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "retrigger".into(),
            consumes_budget: 0,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_chore_blocked_ci_failure(&fx.work_item_id, PR_URL, Some(&attempt.id))
        .unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", "worker-1")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'ci_remediation' WHERE id = ?1",
            [&fx.execution_id],
        )
        .unwrap();

    let (proposal, _) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request(
                &fx.execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Retriggered flaky CI"}),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    assert_eq!(
        await_terminal(&fx.server_state, &fx.execution_id).await,
        boss_protocol::ExecutionStatus::Completed
    );
}

#[tokio::test]
async fn progression_and_description_only_followup_are_exempt_without_pr_report() {
    // Progression runs hold no checkout and open no PR.
    {
        let (fx, _verifier) = verified_fixture();
        fx.server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
                [&fx.execution_id],
            )
            .unwrap();
        assert_eq!(
            fx.server_state
                .completion_handler
                .delivered_without_pr_report_refusal(&fx.execution_id, boss_protocol::RunDoneOutcome::Delivered),
            None
        );
    }
    // Description-only post-merge PR metadata follow-up edits the origin PR text
    // rather than opening a new PR.
    {
        let (fx, _verifier) = verified_fixture();
        fx.server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET created_via = ?2, origin_pr_number = 42, description = ?3 WHERE id = ?1",
                rusqlite::params![
                    fx.work_item_id,
                    format!("{}42", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX),
                    "**Provenance:** post-merge review of #42.\n\n\
                     ### [low] PR body narrates owner decisions\n\
                     **File:** `PR description`\n\
                     **Category:** agent_isms",
                ],
            )
            .unwrap();
        assert_eq!(
            fx.server_state
                .completion_handler
                .delivered_without_pr_report_refusal(&fx.execution_id, boss_protocol::RunDoneOutcome::Delivered),
            None
        );
    }
    // Dedicated refusal flag off restores legacy behavior while keeping
    // `proposal_only_pr_reports` enabled.
    {
        let (fx, _verifier) = verified_fixture();
        fx.server_state
            .feature_flags
            .set(boss_feature_flags::REFUSE_DELIVERED_WITHOUT_PR_REPORT_FLAG, false)
            .unwrap();
        assert!(
            fx.server_state
                .feature_flags
                .worker_terminal_policy()
                .proposal_only_pr_reports
        );
        assert_eq!(
            fx.server_state
                .completion_handler
                .delivered_without_pr_report_refusal(&fx.execution_id, boss_protocol::RunDoneOutcome::Delivered),
            None
        );
    }
    // `proposal_only_pr_reports` off also disables the refusal.
    {
        let (fx, _verifier) = verified_fixture();
        fx.server_state
            .feature_flags
            .set("proposal_only_pr_reports", false)
            .unwrap();
        assert_eq!(
            fx.server_state
                .completion_handler
                .delivered_without_pr_report_refusal(&fx.execution_id, boss_protocol::RunDoneOutcome::Delivered),
            None
        );
    }
}

#[tokio::test]
async fn unreadable_proposals_keep_existing_transient_handling() {
    let (fx, _verifier) = verified_fixture();
    let state = &fx.server_state;
    boss_engine_completion::tests::report_pr_created(&state.work_db, &fx.execution_id, PR_URL);
    // Corrupt the stored enum value so reading this execution's `pr_created`
    // proposals returns an error instead of an empty list.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE worker_proposals SET state = 'corrupt_state' WHERE execution_id = ?1 AND kind = 'pr_created'",
            [&fx.execution_id],
        )
        .unwrap();

    let (proposal, _) = submitted(
        call_with_peer(
            state,
            Some(fx.peer_pid),
            submit_request(
                &fx.execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Published"}),
            ),
        )
        .await,
    );
    assert_eq!(
        proposal.state,
        ProposalState::Applied,
        "a proposal-read error must not be turned into a hard refusal"
    );
    assert!(
        state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live(),
        "existing Transient handling must leave the execution live for retry"
    );
    assert_eq!(
        state.work_db.execution_run_done_outcome(&fx.execution_id).unwrap(),
        Some(boss_protocol::RunDoneOutcome::Delivered),
        "declaration must remain stamped so Stop/recheck can finalize once readable"
    );
}

/// The whole path a stranded worker took, through the real CLI: a refusal that
/// names no command the limit also refuses, then an end the owner can see
/// although the worker does nothing more.
#[tokio::test]
async fn a_worker_refused_at_the_report_limit_is_ended_with_an_owner_question() {
    let (fx, _verifier) = verified_fixture();
    let state = &fx.server_state;
    let socket = fx._dir.path().join("engine.sock");
    let _server = listen(state.clone(), &socket);
    state.work_db.use_up_run_reports_for_test(&fx.execution_id).unwrap();

    let refused = cli(
        &socket,
        &fx.execution_id,
        &["done", "--outcome", "delivered", "--summary", "Published PR"],
    )
    .await;
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("The engine is settling this run itself"), "{stderr}");
    assert!(!stderr.contains("propose done"), "{stderr}");

    await_terminal(state, &fx.execution_id).await;
    let work_item = state.work_db.get_execution(&fx.execution_id).unwrap().work_item_id;
    let open = state
        .work_db
        .list_operator_questions(&work_item)
        .unwrap()
        .into_iter()
        .filter(|question| question.status == boss_protocol::OperatorQuestionStatus::Open)
        .count();
    assert_eq!(open, 1);
}

#[tokio::test]
async fn a_worker_refused_at_the_report_limit_with_its_pull_request_reported_reaches_review() {
    let (fx, _verifier) = verified_fixture();
    let state = &fx.server_state;
    boss_engine_completion::tests::report_pr_created(&state.work_db, &fx.execution_id, PR_URL);
    state.work_db.use_up_run_reports_for_test(&fx.execution_id).unwrap();
    let error = rejected(
        submit(
            &fx,
            ProposalKind::RunDone,
            json!({"outcome": "delivered", "summary": "Done"}),
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::RateLimited);
    assert_eq!(
        await_terminal(state, &fx.execution_id).await,
        boss_protocol::ExecutionStatus::Completed
    );
}
