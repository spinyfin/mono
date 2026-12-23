// Behaviour tests for the worker proposal RPC surface: `SubmitProposal`
// and `ListProposals` dispatched into `app::proposals`.
//
// Every assertion goes request-in / response-out: a `FrontendRequest` is
// handed to its handler and the `FrontendEvent` it sends back is what gets
// checked. Nothing asserts which `WorkDb` method a handler called — the
// storage layer has its own direct coverage in `work/proposals.rs`, and the
// payload schemas in the `proposal-validation` crate. What is unique to this
// layer, and therefore what is tested here, is the join of the three:
// attribution from the socket peer, validation refusals reaching the caller
// as typed errors, and idempotency/rate-cap outcomes rendered as events.
//
// Attribution is exercised with the test process's own pid registered as a
// worker: `is_descendant_of_any` / `lookup_with_ancestor_walk` both treat a
// pid as its own ancestor, so registering `std::process::id()` makes this
// process look exactly like a worker session to the handler — the same trick
// `t03` and `trust_authorization` use.

use super::*;

use boss_protocol::{ProposalErrorCode, ProposalKind, ProposalState};
use serde_json::{Value, json};

use boss_protocol::{PROPOSAL_CAP_PER_KIND_PER_EXECUTION, ReviewBatchPhase};

mod agy_review_loop;
mod agy_tool_outcomes;
mod effort_escalation;
mod major_deferred_scope;
mod pr_created_seam;
mod review_guide_loop;
mod review_outcomes;
mod worker_terminal_protocol;

/// Build one live batch leaf against a fake app runtime. Returning the same
/// data a real proposal RPC sees keeps the acceptance test below on the
/// complete attributed request → apply → teardown path.
fn live_batch_leaf() -> (Arc<ServerState>, tempfile::TempDir, String, String, String) {
    let (server_state, dir) = test_server_state_with_fakes();
    let (_ordinary_execution_id, work_item_id) = new_execution(&server_state, "Review target");
    let dispatch = server_state
        .work_db
        .create_pre_merge_review_batch(
            boss_work_db::ReviewBatchCreateInput::builder()
                .cycle_root_id(work_item_id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap();
    let (batch_id, leaf_execution_id) = match dispatch {
        boss_work_db::ReviewBatchDispatch::Created { batch, executions } => (batch.id, executions[0].id.clone()),
        other => panic!("expected a fresh review batch, got {other:?}"),
    };
    server_state
        .work_db
        .start_execution_run(
            &leaf_execution_id,
            "reviewer",
            "repo",
            "lease-reviewer",
            "workspace-reviewer",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    server_state
        .worker_registry
        .register(std::process::id() as libc::pid_t, leaf_execution_id.clone());
    (server_state, dir, work_item_id, batch_id, leaf_execution_id)
}

fn verdict_payload(batch_id: &str, target_sha: &str) -> Value {
    json!({
        "batch_id": batch_id,
        "verdict": {
            "batch_id": batch_id,
            "pr_url": "https://github.com/example/repo/pull/42",
            "target_sha": target_sha,
            "phase": "pre_merge",
            "summary": "Clean.",
            "revision_warranted": false,
            "findings": [],
            "contradictions": []
        }
    })
}

/// Build one live batch consolidator (the `Supervisor`-role member) against a
/// fake app runtime, mirroring [`live_batch_leaf`] but for the role a
/// `review_verdict` submission targets. The batch is forced straight to
/// `supervising` — the state `apply_review_verdict` requires — the same
/// shortcut `work/tests/review_batches_tests.rs::force_batch_supervising`
/// uses, since standing up three leaf reports first is not the point of
/// these tests.
fn live_batch_supervisor() -> (Arc<ServerState>, tempfile::TempDir, String, String, String) {
    use boss_protocol::{ExecutionKind, ReviewBatchMemberRole, ReviewBatchMemberStatus};
    use boss_work_db::{CreateExecutionInput, ReviewBatchCreateInput, ReviewBatchMemberCreateInput};

    let (server_state, dir) = test_server_state_with_fakes();
    let (_ordinary_execution_id, work_item_id) = new_execution(&server_state, "Review target");
    let execution = server_state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (batch, _members) = server_state
        .work_db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(work_item_id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            &[ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("medium")
                .requested_driver("claude")
                .resolved_model("test-model")
                .role(ReviewBatchMemberRole::Supervisor)
                .status(ReviewBatchMemberStatus::Pending)
                .maybe_execution_id(Some(execution.id.clone()))
                .build()],
        )
        .unwrap();
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
    server_state
        .work_db
        .start_execution_run(
            &execution.id,
            "supervisor",
            "repo",
            "lease-supervisor",
            "workspace-supervisor",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    server_state
        .worker_registry
        .register(std::process::id() as libc::pid_t, execution.id.clone());
    (server_state, dir, work_item_id, batch.id, execution.id)
}

// ── Response accessors ───────────────────────────────────────────────────────

/// The `(proposal, already_submitted)` pair from a successful submission, or
/// a panic naming what came back instead — so a refusal reads as its own
/// error text rather than a bare pattern-match failure.
/// An accepted review report is terminal on its own. This is the full app
/// seam, including PID attribution and RPC response: it must not depend on a
/// later driver Stop/turn-completed event to release the reviewer pane.
#[tokio::test]
async fn accepted_review_report_immediately_terminalizes_its_live_leaf() {
    let (server_state, _dir, _work_item_id, batch_id, execution_id) = live_batch_leaf();
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, already_submitted) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::ReviewReport,
                review_report_payload(&batch_id, "head-sha"),
            ),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_terminal(),
        "report acceptance must complete the leaf before the RPC returns"
    );
    let member = server_state
        .work_db
        .review_batch_member_for_execution(&execution_id)
        .unwrap()
        .expect("leaf must remain addressable through its persisted member row");
    assert_eq!(member.status, boss_protocol::ReviewBatchMemberStatus::Reported);
}

/// A rejected report does not masquerade as completion. Once the worker's
/// turn ends, the existing batch finalizer records the missing accepted report
/// as a member failure and releases the pane, making the error observable and
/// retryable instead of leaving a zombie leaf.
#[tokio::test]
async fn rejected_review_report_becomes_a_visible_member_failure_on_stop() {
    let (server_state, _dir, _work_item_id, batch_id, execution_id) = live_batch_leaf();
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, already_submitted) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::ReviewReport,
                review_report_payload(&batch_id, "wrong-head"),
            ),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Rejected);
    let outcome = server_state.completion_handler.on_stop(&execution_id).await;
    assert!(matches!(
        outcome,
        boss_engine_completion::StopOutcome::ReviewPassCompleted { .. }
    ));
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_terminal(),
        "a rejected report must end as an explicit member failure, not a live pane"
    );
    assert_eq!(
        server_state
            .work_db
            .review_batch_member_for_execution(&execution_id)
            .unwrap()
            .unwrap()
            .status,
        boss_protocol::ReviewBatchMemberStatus::Failed,
    );
}

/// The consolidating supervisor must be torn down the same way a leaf is. A
/// `review_verdict` acceptance stages the member `reported` and moves the
/// batch to `applying` synchronously, exactly like a `review_report`
/// acceptance does for a leaf — so it must reach the same finalize/teardown
/// path, not just the leaf's own `ReviewReport` branch.
#[tokio::test]
async fn accepted_review_verdict_immediately_terminalizes_its_live_supervisor() {
    let (server_state, _dir, _work_item_id, batch_id, execution_id) = live_batch_supervisor();
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, already_submitted) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::ReviewVerdict,
                verdict_payload(&batch_id, "head-sha"),
            ),
        )
        .await,
    );
    assert!(!already_submitted);
    // `review_verdict` applies asynchronously — the RPC response reports the
    // synchronous staging outcome (`Proposed`), not the reconciler's later
    // materialisation.
    assert_eq!(proposal.state, ProposalState::Proposed);
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_terminal(),
        "verdict acceptance must complete the consolidator before the RPC returns, exactly as \
         report acceptance does for a leaf"
    );
    let member = server_state
        .work_db
        .review_batch_member_for_execution(&execution_id)
        .unwrap()
        .expect("supervisor must remain addressable through its persisted member row");
    assert_eq!(member.status, boss_protocol::ReviewBatchMemberStatus::Reported);
}

/// A replayed acceptance (the same idempotency key resubmitted, e.g. by a
/// worker retrying after a crash between apply and this handler's own
/// teardown call) must still reach the finalizer. The finalizer itself is
/// idempotent — it no-ops on an execution that is already terminal — so the
/// only way a replay can leave a pane stuck open is if the caller never
/// calls it a second time.
#[tokio::test]
async fn a_replayed_review_report_acceptance_still_reaches_the_finalizer() {
    let (server_state, _dir, work_item_id, batch_id, execution_id) = live_batch_leaf();
    let peer_pid = std::process::id() as libc::pid_t;
    let payload = review_report_payload(&batch_id, "head-sha");

    // Simulate the crash after persistence and before the RPC handler calls
    // the finalizer. This retry must still finish the live execution.
    let persisted = server_state
        .work_db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &work_item_id,
            kind: ProposalKind::ReviewReport,
            payload_json: &payload.to_string(),
            idempotency_key: "replay-key",
        })
        .unwrap()
        .unwrap();
    assert!(!persisted.already_submitted);
    let first = persisted.proposal;
    assert_eq!(first.state, ProposalState::Applied);
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_live(),
        "persistence alone must leave the crash window before finalization"
    );

    // Replay: same idempotency key, same execution — the shape a crashed
    // worker's retry takes. It must return the original row and complete the
    // finalizer that the first handler never reached.
    let (replay, replay_already_submitted) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request_keyed(&execution_id, ProposalKind::ReviewReport, payload, "replay-key"),
        )
        .await,
    );
    assert!(replay_already_submitted);
    assert_eq!(replay.id, first.id);
    assert_eq!(replay.state, ProposalState::Applied);
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_terminal()
    );
    let (late, already) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request_keyed(
                &execution_id,
                ProposalKind::ReviewReport,
                review_report_payload(&batch_id, "head-sha"),
                "replay-key",
            ),
        )
        .await,
    );
    assert!(already);
    assert_eq!(late.id, first.id);
}

/// A leaf with a real durable `shell_pid` must be genuinely reaped by the
/// pane releaser on report acceptance. `live_batch_leaf`'s execution has no durable
/// `work_runs.shell_pid`, so `release_worker_pane` finds nothing to signal
/// and the reap is a no-op. Give the leaf a real OS process as its
/// durable pid (the same fixture `worker_process_reaping.rs` uses for its
/// own "genuinely reaps a real process" coverage), submit an accepted
/// report through the real RPC handler, and confirm the process actually
/// dies — proving this is a genuine kill, not a simulated one.
///
/// The handler waits for the session writer to flush the acknowledgement
/// before it calls the finalizer, so the reap cannot kill a client still
/// blocked waiting for this response.
#[tokio::test]
async fn accepted_review_report_reaps_a_real_worker_process() {
    let (server_state, _dir, _work_item_id, batch_id, execution_id) = live_batch_leaf();
    let peer_pid = std::process::id() as libc::pid_t;

    let mut child = boss_engine_runtime::test_support::spawn_group_leader_sleeper();
    let pid = child.id() as i64;
    super::tmux_stub::install_teardown(&server_state, &execution_id, pid);
    assert!(
        server_state
            .work_db
            .set_run_shell_pid_for_execution(&execution_id, pid)
            .unwrap(),
        "live_batch_leaf's start_execution_run must have left a run row to record the pid against"
    );

    let (proposal, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::ReviewReport,
                review_report_payload(&batch_id, "head-sha"),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);

    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .expect("join wait task")
        .expect("wait on child");
    assert!(
        !status.success(),
        "the live pane releaser must have actually reaped the leaf's real worker process — a \
         no-op releaser (or one that only ever ran against a fake) would leave it running"
    );
}

/// This is the fix's central claim, exercised end to end through the real
/// RPC handler: an accepted `delivered` declaration with a resolvable PR
/// terminalizes its execution and takes the `PendingReview` hold (active +
/// bound PR) before the RPC even returns — no later Stop boundary required.
/// The hold itself is released asynchronously once the reviewer-admission
/// decision is made; see `completion::tests::t14` for direct coverage of
/// that release. Mirrors `accepted_review_report_immediately_terminalizes_its_live_leaf`
/// for the whole-execution (not batch-member) finalize path.
#[tokio::test]
async fn accepted_run_done_delivered_immediately_terminalizes_a_resolved_pr() {
    let (server_state, _dir, execution_id, work_item_id) =
        live_chore_execution_with_pr_status(boss_engine_completion::PrStatus::Fresh {
            url: "https://github.com/example/repo/pull/9".into(),
        });
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, already_submitted) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Shipped it"}),
            ),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_terminal(),
        "a `delivered` declaration with a resolvable PR must terminalize before the RPC returns"
    );
    assert_eq!(
        task_status(&server_state.work_db, &work_item_id),
        // PendingReview is represented by active plus the bound PR while
        // the asynchronous reviewer-admission path is still deciding.
        boss_protocol::TaskStatus::Active
    );
}

/// With `refuse_delivered_without_pr_report` turned off (rollback mode while
/// keeping `proposal_only_pr_reports` enabled), a worker can declare
/// `delivered` without the engine being able to resolve any PR (no bound
/// `pr_url`, nothing staged, no artifact) — the declaration is still
/// definitive: the run ends and its resources are released. The task records
/// a visible failure and a flagged attention records the mismatch.
#[tokio::test]
async fn accepted_run_done_delivered_without_a_resolvable_pr_still_terminalizes() {
    let (server_state, _dir, execution_id, work_item_id) = live_chore_execution();
    server_state
        .feature_flags
        .set(boss_feature_flags::REFUSE_DELIVERED_WITHOUT_PR_REPORT_FLAG, false)
        .unwrap();
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Shipped it, I think"}),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    let execution = server_state.work_db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        boss_protocol::ExecutionStatus::Failed,
        "still terminalizes — a declaration is definitive even when the engine cannot verify it"
    );
    assert_eq!(
        task_status(&server_state.work_db, &work_item_id),
        boss_protocol::TaskStatus::Blocked,
        "an unverifiable delivery is a visible failure"
    );
    let items = server_state.work_db.list_attention_items(&execution_id).unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.kind == boss_engine_completion::RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND),
        "the unresolved PR must be flagged for a human: {items:?}"
    );
}

mod missing_pr_report;

mod no_op_declarations;

mod run_done_finalize_retry;

mod unobserved_proposals;

/// A mandated stop fails visibly, without bypassing a check or cycling workers.
#[tokio::test]
async fn mandated_check_approval_stop_fails_visibly_without_replacement_workers() {
    let (server_state, _dir, execution_id, work_item_id) = live_chore_execution();
    prepare_workspace_teardown(&server_state, &execution_id);
    let peer_pid = std::process::id() as libc::pid_t;
    let reason = "Repository check requires an exclusion to proceed; AGENTS.md forbids relaxing it without approval";
    submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(&execution_id, ProposalKind::Blocked, json!({"reason": reason})),
        )
        .await,
    );
    let (proposal, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "blocked", "summary": "Check policy decision required; no bypass applied"}),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    let db = &server_state.work_db;
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.workspace_path.is_none());
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let question = task
        .operator_question
        .as_ref()
        .expect("the policy stop must be answerable");
    assert!(question.explanation.contains(reason));
    assert_eq!(
        question.run_summary.as_deref(),
        Some("Check policy decision required; no bypass applied")
    );
    let detail = task.blocked_detail.as_deref().unwrap();
    assert!(detail.contains(reason));
    assert!(detail.contains("no bypass applied"));
    assert!(detail.contains(&execution_id));
    assert!(!db.dispatch_admission_facts(&work_item_id).unwrap().deliberate_parked);
    // Repeated automatic passes must not consume churn strikes or mint anything.
    for _ in 0..4 {
        assert!(
            !db.list_orphan_active_candidates(0)
                .unwrap()
                .iter()
                .any(|candidate| candidate == &work_item_id)
        );
        assert!(!db.rescan_active_dispatch().unwrap().contains(&work_item_id));
        db.reconcile_product_executions(&task.product_id).unwrap();
        assert_eq!(
            db.latest_execution_for_work_item(&work_item_id).unwrap().unwrap().id,
            execution_id
        );
    }
    // This is the task-show/board wire representation, not execution-only attention.
    let response = call_with_peer(
        &server_state,
        None,
        FrontendRequest::GetWorkItem {
            id: work_item_id.clone(),
        },
    )
    .await;
    let FrontendEvent::WorkItemResult {
        item: boss_protocol::WorkItem::Chore(shown),
    } = response
    else {
        panic!("task show must return the failed chore");
    };
    let shown = serde_json::to_value(shown).unwrap();
    assert!(shown["blocked_detail"].as_str().unwrap().contains(reason));
}

/// Submitting delivered reaps a real worker process immediately after the
/// association verifier identifies its reported PR. GitHub reads are stubbed;
/// the process teardown and the submission path remain real.
/// Mirrors `accepted_review_report_reaps_a_real_worker_process`.
#[tokio::test]
async fn accepted_run_done_delivered_reaps_a_real_worker_process_without_network() {
    let (server_state, _dir, execution_id, _work_item_id) =
        live_chore_execution_with_pr_status(boss_engine_completion::PrStatus::Fresh {
            url: "https://github.com/example/repo/pull/9".into(),
        });
    let peer_pid = std::process::id() as libc::pid_t;

    let mut child = boss_engine_runtime::test_support::spawn_group_leader_sleeper();
    let pid = child.id() as i64;
    super::tmux_stub::install_teardown(&server_state, &execution_id, pid);
    assert!(
        server_state
            .work_db
            .set_run_shell_pid_for_execution(&execution_id, pid)
            .unwrap(),
        "live_chore_execution's start_execution_run must have left a run row to record the pid against"
    );

    let (proposal, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Shipped it"}),
            ),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);

    assert_eq!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .pr_url
            .as_deref(),
        Some("https://github.com/example/repo/pull/9")
    );

    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .expect("join wait task")
        .expect("wait on child");
    assert!(
        !status.success(),
        "the run_done finalize must have actually reaped the worker's real process — a no-op \
         releaser (or one that only ever ran against a fake) would leave it running"
    );
}

/// With the `run_done_proposals_seam` kill switch off, an accepted
/// `run_done` proposal must still apply (the durable stamp is
/// unconditional — see `apply_run_done`'s doc comment) but must NOT tear
/// the worker down or advance the task synchronously: that decision
/// belongs to the legacy health-alone read inside the Stop-boundary
/// satisfied-deliverable gate, not to this RPC path. Without this gate the
/// flag is not actually a kill switch, contrary to its documented purpose
/// and to every other `worker_proposals`-gated read site.
#[tokio::test]
async fn accepted_run_done_delivered_does_not_finalize_with_the_seam_off() {
    let (server_state, _dir, execution_id, work_item_id) = live_chore_execution();
    server_state
        .feature_flags
        .set("worker_terminal_protocol", false)
        .unwrap();
    server_state
        .feature_flags
        .set("run_done_proposals_seam", false)
        .unwrap();
    set_task_pr_url(&server_state, &work_item_id, "https://github.com/example/repo/pull/9");
    let peer_pid = std::process::id() as libc::pid_t;

    let (proposal, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "delivered", "summary": "Shipped it"}),
            ),
        )
        .await,
    );
    assert_eq!(
        proposal.state,
        ProposalState::Applied,
        "the stamp itself is unconditional regardless of the seam flag"
    );
    assert!(
        server_state
            .work_db
            .get_execution(&execution_id)
            .unwrap()
            .status
            .is_live(),
        "with the seam off, the RPC path must not terminalize the execution — that decision is \
         still the legacy Stop-boundary gate's to make"
    );
    assert_eq!(
        server_state.work_db.execution_run_done_outcome(&execution_id).unwrap(),
        Some(boss_protocol::RunDoneOutcome::Delivered),
        "the declaration must still be readable by the legacy gate"
    );
}

// ── Happy path ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn submission_persists_a_proposed_row_attributed_to_the_caller() {
    let fx = WorkerFixture::new();

    let (proposal, already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);

    assert!(!already);
    assert!(proposal.id.starts_with("prp_"), "{}", proposal.id);
    assert_eq!(proposal.execution_id, fx.execution_id);
    assert_eq!(proposal.work_item_id.as_deref(), Some(fx.work_item_id.as_str()));
    // `blocked` auto-applies (boss_work_db::proposal_apply::apply_policy) —
    // the apply pipeline runs inside the same submission transaction.
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(proposal.applied_ref.as_deref().is_some_and(|r| r.starts_with("attn_")));
    assert_eq!(proposal.decided_by, Some(boss_protocol::ProposalDecider::Policy));
    assert!(proposal.decided_at.is_some());
}

/// The macOS app's deferred-scope badge and Notifications window only
/// re-fetch on `AttentionItemCreated` (`ChatViewModel+DeferredScope.swift`) —
/// same as the legacy marker-detector paths in `completion.rs`. A proposal
/// that auto-applies to a fresh (not replayed) attention item must publish
/// that event on the work item's product topic, exactly like the legacy
/// paths do, or the UI never live-updates.
#[tokio::test]
async fn a_fresh_auto_applied_proposal_publishes_attention_item_created() {
    let fx = WorkerFixture::new();
    let product_id = fx
        .server_state
        .work_db
        .get_work_item(&fx.work_item_id)
        .unwrap()
        .product_id()
        .to_owned();

    // Register and subscribe a session on the product topic so the topic
    // broker actually has somewhere to deliver the push — the same
    // subscribe-then-observe flow a real macOS session goes through via
    // `handle_subscribe`.
    let push_session = "push-listener";
    let push_sink = make_session_sink();
    fx.server_state
        .topic_broker
        .register_session(push_session, push_sink.clone())
        .await;
    fx.server_state
        .topic_broker
        .subscribe(push_session, &[boss_protocol::work_product_topic(&product_id)])
        .await;

    let (proposal, already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);
    assert!(!already);
    assert_eq!(proposal.state, ProposalState::Applied);
    let applied_ref = proposal.applied_ref.clone().unwrap();

    push_sink.close();
    let pushed = push_sink
        .next()
        .await
        .expect("an AttentionItemCreated push must have been queued for the subscribed session")
        .payload;
    match pushed {
        FrontendEvent::AttentionItemCreated { item } => assert_eq!(item.id, applied_ref),
        other => panic!("expected AttentionItemCreated, got {other:?}"),
    }
}

/// A replayed (`already_submitted`) proposal did not create a new row this
/// call, so it must not publish a second `AttentionItemCreated` for the same
/// item — that would look like a brand-new attention item to the UI.
#[tokio::test]
async fn a_replayed_proposal_does_not_republish_attention_item_created() {
    let fx = WorkerFixture::new();
    let product_id = fx
        .server_state
        .work_db
        .get_work_item(&fx.work_item_id)
        .unwrap()
        .product_id()
        .to_owned();

    let (first, _) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "stuck"}),
                "key-1",
            ),
        )
        .await,
    );
    assert_eq!(first.state, ProposalState::Applied);

    let push_session = "push-listener";
    let push_sink = make_session_sink();
    fx.server_state
        .topic_broker
        .register_session(push_session, push_sink.clone())
        .await;
    fx.server_state
        .topic_broker
        .subscribe(push_session, &[boss_protocol::work_product_topic(&product_id)])
        .await;

    let (replay, already) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "stuck"}),
                "key-1",
            ),
        )
        .await,
    );
    assert!(already);
    assert_eq!(replay.id, first.id);

    push_sink.close();
    assert!(
        push_sink.next().await.is_none(),
        "a replayed submission must not publish another AttentionItemCreated",
    );
}

/// `followup_task` is Gated — it awaits the human batch-accept gesture, so a
/// fresh submission must land untouched in `proposed`.
#[tokio::test]
async fn submission_of_a_gated_kind_stays_proposed() {
    let fx = WorkerFixture::new();

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::FollowupTask,
            json!({"proposed_name": "N", "proposed_description": "D", "rationale": "R"}),
        )
        .await,
    );

    assert_eq!(proposal.state, ProposalState::Proposed);
    assert_eq!(proposal.applied_ref, None);
    assert_eq!(proposal.decided_by, None);
    assert_eq!(proposal.decided_at, None);
}

/// A fresh (not replayed) `followup_task` submission stages a member into
/// the originating task's `followup` attention group at submission time,
/// regardless of the kind's `Gated` apply policy — so the card must be live
/// in the Notifications window from that moment, not only after some
/// unrelated refresh. Assert the same `AttentionCreated` event every other
/// attention-creating path publishes (`app/attentions.rs`) goes out on the
/// work item's product topic.
#[tokio::test]
async fn a_fresh_followup_task_submission_publishes_attention_created() {
    let fx = WorkerFixture::new();
    let product_id = fx
        .server_state
        .work_db
        .get_work_item(&fx.work_item_id)
        .unwrap()
        .product_id()
        .to_owned();

    let push_session = "push-listener";
    let push_sink = make_session_sink();
    fx.server_state
        .topic_broker
        .register_session(push_session, push_sink.clone())
        .await;
    fx.server_state
        .topic_broker
        .subscribe(push_session, &[boss_protocol::work_product_topic(&product_id)])
        .await;

    let (proposal, already) = submitted(
        submit(
            &fx,
            ProposalKind::FollowupTask,
            json!({"proposed_name": "N", "proposed_description": "D", "rationale": "R"}),
        )
        .await,
    );
    assert!(!already);
    assert_eq!(proposal.state, ProposalState::Proposed);

    push_sink.close();
    let pushed = push_sink
        .next()
        .await
        .expect("an AttentionCreated push must have been queued for the subscribed session")
        .payload;
    match pushed {
        FrontendEvent::AttentionCreated { attention, group } => {
            assert_eq!(attention.source_proposal_id.as_deref(), Some(proposal.id.as_str()));
            assert_eq!(group.product_id, product_id);
        }
        other => panic!("expected AttentionCreated, got {other:?}"),
    }
}

/// The stored payload is the validation layer's canonical form, not the raw
/// bytes the caller sent — so the apply pipeline can deserialise it directly.
#[tokio::test]
async fn stored_payload_is_canonicalised() {
    let fx = WorkerFixture::new();
    let (proposal, _) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "  padded  "})).await);
    assert_eq!(proposal.payload_json, r#"{"reason":"padded"}"#);
}

// ── Validation ───────────────────────────────────────────────────────────────

/// The property the whole design turns on: a malformed submission comes back
/// as a typed, field-scoped error *during the run*, so the worker can fix it
/// and retry — rather than failing a transcript scrape at Stop.
#[tokio::test]
async fn invalid_payload_is_refused_with_field_level_detail() {
    let fx = WorkerFixture::new();

    let error = rejected(submit(&fx, ProposalKind::Blocked, json!({"resaon": "typo"})).await);

    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
    let fields: Vec<&str> = error.field_errors.iter().map(|e| e.field.as_str()).collect();
    assert!(fields.contains(&"reason"), "{fields:?}");
    assert!(fields.contains(&"resaon"), "{fields:?}");
}

/// A refused submission must leave no trace: the worker retries the fixed
/// command, and a half-written row would make that retry look like a
/// duplicate.
#[tokio::test]
async fn a_refused_submission_stores_nothing() {
    let fx = WorkerFixture::new();
    rejected(submit(&fx, ProposalKind::Blocked, json!({"reason": ""})).await);

    let (_, proposals) = listed(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: fx.execution_id.clone(),
                kind: None,
                state: None,
            },
        )
        .await,
    );
    assert!(proposals.is_empty(), "a rejected submission must not persist a row");
}

// ── Idempotency ──────────────────────────────────────────────────────────────

/// Resubmitting identical content returns the existing row with
/// `already_submitted`, rather than erroring or duplicating.
#[tokio::test]
async fn identical_resubmission_is_idempotent() {
    let fx = WorkerFixture::new();
    let (first, first_already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);
    let (replay, replay_already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);

    assert!(!first_already);
    assert!(replay_already, "a replay must report already_submitted");
    assert_eq!(replay.id, first.id);
}

/// The derived key is content-addressed, so a *different* proposal of the
/// same kind is a new row — idempotency must not collapse distinct
/// submissions into one.
#[tokio::test]
async fn different_content_is_a_new_proposal() {
    let fx = WorkerFixture::new();
    let (first, _) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);
    let (second, already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "differently stuck"})).await);

    assert!(!already);
    assert_ne!(first.id, second.id);
}

/// An explicit `--idempotency-key` overrides the derived one: two different
/// payloads under the same key collapse onto the first row. This is what
/// lets a caller declare "these are the same proposal" when the content
/// changes between retries.
#[tokio::test]
async fn an_explicit_key_overrides_content_addressing() {
    let fx = WorkerFixture::new();
    let (first, _) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "one"}),
                "my-key",
            ),
        )
        .await,
    );
    let (replay, already) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "two"}),
                "my-key",
            ),
        )
        .await,
    );

    assert!(already);
    assert_eq!(replay.id, first.id);
    assert_eq!(replay.payload_json, first.payload_json, "the stored row is unchanged");
    assert_eq!(first.idempotency_key, "my-key");
}

/// Reusing an explicit key across a *different* `kind` is not a replay — the
/// caller submitted an unrelated proposal under the same key by mistake, so
/// it must be refused rather than silently handed back the other kind's row
/// with `already_submitted: true`.
#[tokio::test]
async fn an_explicit_key_reused_with_a_different_kind_is_refused() {
    let fx = WorkerFixture::new();
    submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "stuck"}),
                "my-key",
            ),
        )
        .await,
    );

    let error = rejected(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::DeferredScope,
                json!({"category": "later", "summary": "S", "reason": "R"}),
                "my-key",
            ),
        )
        .await,
    );

    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
    assert_eq!(error.field_errors[0].field, "idempotency_key");
}

/// An unset shell variable expands to an empty string. Treating that as a
/// real key would make every keyless submission from a run collide on `""`
/// and silently return the first one forever.
#[tokio::test]
async fn a_blank_explicit_key_falls_back_to_the_derived_one() {
    let fx = WorkerFixture::new();
    let (first, _) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(&fx.execution_id, ProposalKind::Blocked, json!({"reason": "one"}), "   "),
        )
        .await,
    );
    let (second, already) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(&fx.execution_id, ProposalKind::Blocked, json!({"reason": "two"}), ""),
        )
        .await,
    );

    assert!(!already, "distinct content must not collide on a blank key");
    assert_ne!(first.id, second.id);
    assert!(first.idempotency_key.starts_with("auto:"), "{}", first.idempotency_key);
}

/// The column has no other bound, unlike every payload field, so an
/// over-length explicit key must be refused rather than stored.
#[tokio::test]
async fn an_overlong_explicit_key_is_refused() {
    let fx = WorkerFixture::new();
    let key = "k".repeat(boss_engine_proposal_validation::MAX_SHORT_FIELD_CHARS + 1);
    let error = rejected(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "stuck"}),
                &key,
            ),
        )
        .await,
    );

    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
    assert_eq!(error.field_errors[0].field, "idempotency_key");
}

/// The `auto:` prefix is reserved for keys the engine derives itself — a
/// caller cannot pre-claim one.
#[tokio::test]
async fn an_explicit_key_with_the_derived_prefix_is_refused() {
    let fx = WorkerFixture::new();
    let error = rejected(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::Blocked,
                json!({"reason": "stuck"}),
                "auto:blocked:deadbeef",
            ),
        )
        .await,
    );

    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
    assert_eq!(error.field_errors[0].field, "idempotency_key");
}

// ── Attribution ──────────────────────────────────────────────────────────────

/// The cross-check: `BOSS_RUN_ID` can only make a call fail, never grant it
/// anything. A worker claiming another run's id is refused rather than
/// filing against that run's work item.
#[tokio::test]
async fn a_run_id_that_disagrees_with_the_peer_is_refused() {
    let fx = WorkerFixture::new();
    let (other_execution, _) = new_execution(&fx.server_state, "Someone else's chore");

    let error = rejected(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request(&other_execution, ProposalKind::Blocked, json!({"reason": "stuck"})),
        )
        .await,
    );

    assert_eq!(error.code, ProposalErrorCode::AttributionMismatch);
    assert!(error.message.contains(&other_execution), "{}", error.message);
    assert!(error.message.contains(&fx.execution_id), "{}", error.message);

    // And nothing was written against the run it tried to claim.
    let stored = fx
        .server_state
        .work_db
        .count_worker_proposals_for_execution(&other_execution, ProposalKind::Blocked)
        .unwrap();
    assert_eq!(stored.total, 0);
}

/// The mismatch check must also guard the read verb — otherwise a worker
/// could enumerate another work item's proposals by passing its run id.
#[tokio::test]
async fn listing_with_a_mismatched_run_id_is_refused() {
    let fx = WorkerFixture::new();
    let (other_execution, _) = new_execution(&fx.server_state, "Someone else's chore");

    let error = rejected(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: other_execution,
                kind: None,
                state: None,
            },
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::AttributionMismatch);
}

/// v1 rejects remote workers outright: with no local peer pid there is no
/// verified identity to attribute a proposal to.
#[tokio::test]
async fn a_connection_with_no_peer_pid_is_refused() {
    let fx = WorkerFixture::new();

    let error = rejected(
        call_with_peer(
            &fx.server_state,
            None,
            submit_request(&fx.execution_id, ProposalKind::Blocked, json!({"reason": "stuck"})),
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::NoLocalPeer);
}

/// Attribution fails closed: a local caller that is not a worker (the human's
/// own shell, a stray script) cannot submit, even with a real run id.
#[tokio::test]
async fn a_peer_with_no_registered_worker_ancestry_is_refused() {
    let (server_state, _dir) = test_server_state();
    let (execution_id, _) = new_execution(&server_state, "Cleanup");
    // Register some *other* pid as the only worker, so the ancestor walk
    // from our peer finds nothing.
    server_state.worker_registry.register(i32::MAX, execution_id.clone());

    let error = rejected(
        call_with_peer(
            &server_state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution_id, ProposalKind::Blocked, json!({"reason": "stuck"})),
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::AttributionUnresolved);
}

/// A registry entry pointing at an execution the DB no longer has gets its
/// own code — the caller cannot fix it, so conflating it with a payload or
/// attribution problem would send the worker chasing the wrong thing.
#[tokio::test]
async fn a_peer_resolving_to_a_pruned_execution_is_refused() {
    let (server_state, _dir) = test_server_state();
    let peer_pid = std::process::id() as libc::pid_t;
    server_state.worker_registry.register(peer_pid, "exec_gone".to_owned());

    let error = rejected(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request("exec_gone", ProposalKind::Blocked, json!({"reason": "stuck"})),
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::UnknownExecution);
}

// ── Rate caps ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn terminal_execution_is_refused_and_its_peer_stays_confined() {
    let fx = WorkerFixture::new();
    fx.server_state
        .work_db
        .cancel_running_execution(&fx.execution_id)
        .unwrap();
    assert!(
        fx.server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_terminal()
    );
    let error = rejected(submit(&fx, ProposalKind::Blocked, json!({"reason": "late call"})).await);
    assert!(fx.server_state.classify_peer(Some(fx.peer_pid)).is_worker());
    assert_eq!(error.code, ProposalErrorCode::AttributionUnresolved);
    assert_eq!(
        fx.server_state.worker_registry.lookup_with_ancestor_walk(fx.peer_pid),
        Some(fx.execution_id.clone())
    );
}

#[tokio::test]
async fn the_per_kind_cap_is_enforced_with_a_typed_error() {
    let fx = WorkerFixture::new();
    for i in 0..PROPOSAL_CAP_PER_KIND_PER_EXECUTION {
        submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": format!("n{i}")})).await);
    }

    let error = rejected(submit(&fx, ProposalKind::Blocked, json!({"reason": "one too many"})).await);
    assert_eq!(error.code, ProposalErrorCode::RateLimited);

    // The cap is per kind, so another kind still has its own budget.
    submitted(
        submit(
            &fx,
            ProposalKind::DeferredScope,
            json!({"category": "later", "summary": "S", "reason": "R"}),
        )
        .await,
    );
}

/// A replay at an exhausted cap must still succeed — otherwise a worker that
/// spends its budget and then retries an earlier command (a dropped reply, a
/// resumed run re-running its script) is rate-limited for work already done.
#[tokio::test]
async fn a_replay_at_the_cap_still_succeeds() {
    let fx = WorkerFixture::new();
    let mut first_id = None;
    for i in 0..PROPOSAL_CAP_PER_KIND_PER_EXECUTION {
        let (proposal, _) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": format!("n{i}")})).await);
        first_id.get_or_insert(proposal.id);
    }
    rejected(submit(&fx, ProposalKind::Blocked, json!({"reason": "new content"})).await);

    let (replay, already) = submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "n0"})).await);
    assert!(already);
    assert_eq!(Some(replay.id), first_id);
}

/// A [`boss_engine_completion::PrDetector`] that always reports "no PR", so a test
/// can drive `on_stop` on a live execution without shelling out to `gh`.
struct NoPrDetector;

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for NoPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(boss_engine_completion::PrStatus::None)
    }
}

/// Like [`test_server_state_with_fakes`], but with a PR detector that finds no PR.
fn test_server_state_with_no_pr() -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(boss_engine_runtime::config::RuntimeConfig::from_parts(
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
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .pr_detector(Arc::new(NoPrDetector))
            .build(),
    )
    .unwrap();
    (state, temp)
}

// ── Worker wait ──────────────────────────────────────────────────────────────

fn wait_payload(reason: &str) -> Value {
    json!({"duration_secs": 60, "reason": reason})
}

/// The proposal handler and the completion handler must consult the same
/// registry: a wait declared over the proposal channel has to hold the
/// Stop-time nudge on a live, no-PR execution.
#[tokio::test]
async fn a_submitted_wait_holds_the_completion_handlers_stop_nudge() {
    let fx = WorkerFixture::with_state(test_server_state_with_no_pr());
    // A live execution with no PR: `start_execution_run` flips it to running.
    fx.server_state
        .work_db
        .start_execution_run(
            &fx.execution_id,
            "worker-1",
            "repo",
            "lease-1",
            "workspace-1",
            fx._dir.path().to_str().unwrap(),
        )
        .unwrap();
    submitted(submit(&fx, ProposalKind::Wait, wait_payload("bazel test")).await);

    for _ in 0..3 {
        let outcome = fx.server_state.completion_handler.on_stop(&fx.execution_id).await;
        assert!(
            matches!(outcome, boss_engine_completion::StopOutcome::WorkerWaitPending { .. }),
            "a wait declared over the proposal channel must hold Stop; got {outcome:?}",
        );
    }
}

/// A failed submit (the ledger insert errors) must answer with a failure and
/// leave no grant and no charged budget behind.
#[tokio::test]
async fn a_failed_wait_submit_grants_and_charges_nothing() {
    let fx = WorkerFixture::new();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute("DROP TABLE worker_proposals", [])
        .unwrap();

    let event = submit(&fx, ProposalKind::Wait, wait_payload("bazel test")).await;
    assert!(
        matches!(event, FrontendEvent::ProposalRejected { .. }),
        "a failed submit must not acknowledge the wait; got {event:?}",
    );

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(fx.server_state.wait_registry.active(&fx.execution_id, now).is_none());
    assert_eq!(fx.server_state.wait_registry.total_granted_secs(&fx.execution_id), 0);
}

/// A keyed replay of an accepted wait resolves to the original row even once
/// the cumulative budget is spent, without renewing or recharging.
#[tokio::test]
async fn replaying_an_accepted_wait_succeeds_after_the_budget_is_spent() {
    let fx = WorkerFixture::new();
    let long = |reason: &str| json!({"duration_secs": boss_protocol::WAIT_MAX_DURATION_SECS, "reason": reason});
    let keyed = |reason: &str, key: &str| submit_request_keyed(&fx.execution_id, ProposalKind::Wait, long(reason), key);
    let (first, _) = submitted(call_with_peer(&fx.server_state, Some(fx.peer_pid), keyed("a", "k1")).await);
    submitted(call_with_peer(&fx.server_state, Some(fx.peer_pid), keyed("b", "k2")).await);
    let total = fx.server_state.wait_registry.total_granted_secs(&fx.execution_id);
    assert_eq!(total, boss_protocol::WAIT_MAX_TOTAL_SECS_PER_EXECUTION);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let before = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();

    // A fresh declaration is refused: the budget is spent.
    let error = rejected(call_with_peer(&fx.server_state, Some(fx.peer_pid), keyed("c", "k3")).await);
    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);

    // Replaying either accepted key still returns the original row.
    let (replay, already) = submitted(call_with_peer(&fx.server_state, Some(fx.peer_pid), keyed("a", "k1")).await);
    assert!(already);
    assert_eq!(replay.id, first.id);

    let after = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();
    assert_eq!(after.expires_at_epoch, before.expires_at_epoch);
    assert_eq!(
        fx.server_state.wait_registry.total_granted_secs(&fx.execution_id),
        total
    );
}

/// Two concurrent distinct declarations against a budget that covers only one:
/// exactly one is granted and recorded, the other gets a typed refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_waits_over_a_budget_for_one_grant_exactly_one() {
    let fx = WorkerFixture::new();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let used = boss_protocol::WAIT_MAX_TOTAL_SECS_PER_EXECUTION - boss_protocol::WAIT_MAX_DURATION_SECS;
    fx.server_state
        .wait_registry
        .declare(
            &fx.execution_id,
            "earlier".to_owned(),
            None,
            used.min(boss_protocol::WAIT_MAX_DURATION_SECS),
            now,
        )
        .unwrap();
    if used > boss_protocol::WAIT_MAX_DURATION_SECS {
        fx.server_state
            .wait_registry
            .declare(
                &fx.execution_id,
                "earlier2".to_owned(),
                None,
                used - boss_protocol::WAIT_MAX_DURATION_SECS,
                now,
            )
            .unwrap();
    }
    let long = |reason: &str, key: &str| {
        submit_request_keyed(
            &fx.execution_id,
            ProposalKind::Wait,
            json!({"duration_secs": boss_protocol::WAIT_MAX_DURATION_SECS, "reason": reason}),
            key,
        )
    };
    let (a, b) = tokio::join!(
        call_with_peer(&fx.server_state, Some(fx.peer_pid), long("a", "ka")),
        call_with_peer(&fx.server_state, Some(fx.peer_pid), long("b", "kb")),
    );

    let accepted = [&a, &b]
        .iter()
        .filter(|e| matches!(e, FrontendEvent::ProposalSubmitted { .. }))
        .count();
    let refused: Vec<_> = [&a, &b]
        .iter()
        .filter_map(|e| match e {
            FrontendEvent::ProposalRejected { error } => Some(error.code),
            _ => None,
        })
        .collect();
    assert_eq!(accepted, 1, "exactly one declaration may be granted: {a:?} / {b:?}");
    assert_eq!(refused, [ProposalErrorCode::ValidationFailed]);
    assert_eq!(
        fx.server_state.wait_registry.total_granted_secs(&fx.execution_id),
        boss_protocol::WAIT_MAX_TOTAL_SECS_PER_EXECUTION
    );
    let rows: i64 = fx
        .server_state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM worker_proposals WHERE execution_id = ?1 AND kind = 'wait'",
            rusqlite::params![fx.execution_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "the refused declaration must leave no ledger row");
}

/// Replaying an explicit idempotency key returns the recorded row; it must not
/// renew the wait or charge the per-execution budget again.
#[tokio::test]
async fn replaying_a_keyed_wait_neither_renews_nor_recharges() {
    let fx = WorkerFixture::new();
    let request =
        |reason: &str| submit_request_keyed(&fx.execution_id, ProposalKind::Wait, wait_payload(reason), "wait-key");
    let (_, first_replay) = submitted(call_with_peer(&fx.server_state, Some(fx.peer_pid), request("bazel test")).await);
    assert!(!first_replay);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let before = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();

    let (_, replayed) = submitted(call_with_peer(&fx.server_state, Some(fx.peer_pid), request("bazel test")).await);
    assert!(replayed);

    let after = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();
    assert_eq!(after.expires_at_epoch, before.expires_at_epoch);
    assert_eq!(fx.server_state.wait_registry.total_granted_secs(&fx.execution_id), 60);
}

/// A refused submit (rate cap) must leave no grant behind.
#[tokio::test]
async fn a_rate_limited_wait_is_not_granted() {
    let fx = WorkerFixture::new();
    for i in 0..PROPOSAL_CAP_PER_KIND_PER_EXECUTION {
        submitted(submit(&fx, ProposalKind::Wait, wait_payload(&format!("w{i}"))).await);
    }
    let granted = fx.server_state.wait_registry.total_granted_secs(&fx.execution_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let active_before = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();

    let error = rejected(submit(&fx, ProposalKind::Wait, wait_payload("one too many")).await);
    assert_eq!(error.code, ProposalErrorCode::RateLimited);

    assert_eq!(
        fx.server_state.wait_registry.total_granted_secs(&fx.execution_id),
        granted
    );
    let active_after = fx.server_state.wait_registry.active(&fx.execution_id, now).unwrap();
    assert_eq!(
        active_after.reason, active_before.reason,
        "a refused wait must not replace the active one"
    );
}

// ── Listing ──────────────────────────────────────────────────────────────────

/// The read a successor run depends on: proposals from *every* execution of
/// the work item, with prior dispositions attached, so a resumed run sees
/// sees the predecessor's rejection reason and adjusts instead of re-proposing.
#[tokio::test]
async fn listing_spans_prior_executions_and_carries_dispositions() {
    let (server_state, _dir) = test_server_state();
    let db = server_state.work_db.clone();
    let product = boss_engine_runtime::test_support::create_test_product(&db);
    let chore = boss_engine_runtime::test_support::create_test_chore(&db, product.id, "Cleanup");
    let first = boss_engine_runtime::test_support::create_ready_chore_execution(&db, chore.id.clone());
    let second = boss_engine_runtime::test_support::create_ready_chore_execution(&db, chore.id.clone());
    let peer_pid = std::process::id() as libc::pid_t;

    // The predecessor run files a followup, which is later rejected.
    server_state.worker_registry.register(peer_pid, first.id.clone());
    let (old, _) = submitted(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            submit_request(
                &first.id,
                ProposalKind::FollowupTask,
                json!({"proposed_name": "N", "proposed_description": "D", "rationale": "R"}),
            ),
        )
        .await,
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_proposals SET state = 'rejected', decided_by = 'human',
             decision_reason = 'duplicate of an existing task', decided_at = '1747000000' WHERE id = ?1",
            rusqlite::params![old.id],
        )
        .unwrap();

    // The successor run takes over the same work item and lists.
    server_state.worker_registry.register(peer_pid, second.id.clone());
    let (work_item_id, proposals) = listed(
        call_with_peer(
            &server_state,
            Some(peer_pid),
            FrontendRequest::ListProposals {
                run_id: second.id.clone(),
                kind: None,
                state: None,
            },
        )
        .await,
    );

    assert_eq!(work_item_id, chore.id, "scope is the work item, not the execution");
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].execution_id, first.id, "the predecessor's row is visible");
    assert_eq!(proposals[0].state, ProposalState::Rejected);
    assert_eq!(
        proposals[0].decision_reason.as_deref(),
        Some("duplicate of an existing task")
    );
}

/// Another work item's proposals must never appear: the scope is derived
/// from the caller's attributed execution, so there is no field to widen it.
#[tokio::test]
async fn listing_never_leaks_another_work_items_proposals() {
    let fx = WorkerFixture::new();
    let (other_execution, other_item) = new_execution(&fx.server_state, "Someone else's chore");
    fx.server_state
        .work_db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &other_execution,
            work_item_id: &other_item,
            kind: ProposalKind::Blocked,
            payload_json: r#"{"reason":"theirs"}"#,
            idempotency_key: "theirs",
        })
        .unwrap()
        .unwrap();
    submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "mine"})).await);

    let (work_item_id, proposals) = listed(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: fx.execution_id.clone(),
                kind: None,
                state: None,
            },
        )
        .await,
    );

    assert_eq!(work_item_id, fx.work_item_id);
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].payload_json, r#"{"reason":"mine"}"#);
}

#[tokio::test]
async fn listing_honours_the_kind_and_state_filters() {
    let fx = WorkerFixture::new();
    // AutoApply — lands `applied`.
    submitted(submit(&fx, ProposalKind::Blocked, json!({"reason": "stuck"})).await);
    submitted(
        submit(
            &fx,
            ProposalKind::DeferredScope,
            json!({"category": "later", "summary": "S", "reason": "R"}),
        )
        .await,
    );
    // Gated — stays `proposed`.
    submitted(
        submit(
            &fx,
            ProposalKind::FollowupTask,
            json!({"proposed_name": "N", "proposed_description": "D", "rationale": "R"}),
        )
        .await,
    );

    let list = |kind, state| {
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: fx.execution_id.clone(),
                kind,
                state,
            },
        )
    };

    let (_, blocked) = listed(list(Some(ProposalKind::Blocked), None).await);
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].kind, ProposalKind::Blocked);

    let (_, applied) = listed(list(None, Some(ProposalState::Applied)).await);
    assert_eq!(applied.len(), 2, "blocked + deferred_scope auto-applied");

    let (_, proposed) = listed(list(None, Some(ProposalState::Proposed)).await);
    assert_eq!(proposed.len(), 1, "followup_task is gated");
}

#[tokio::test]
async fn listing_an_execution_with_no_proposals_is_empty_not_an_error() {
    let fx = WorkerFixture::new();
    let (_, proposals) = listed(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: fx.execution_id.clone(),
                kind: None,
                state: None,
            },
        )
        .await,
    );
    assert!(proposals.is_empty());
}

/// A declared wait must reach every consumer of the live-state snapshot
/// (`bossctl agents`, the app's agent status) with its reason and an ISO-8601
/// expiry, and the overlay must drop away once the wait has lapsed.
#[tokio::test]
async fn a_declared_wait_is_overlaid_on_the_live_worker_state_until_it_expires() {
    let fx = WorkerFixture::new();
    fx.server_state
        .live_worker_states
        .register_spawn(1, fx.execution_id.clone(), "claude-opus-4-7", 4242, None);

    let before = fx.server_state.live_worker_states_snapshot();
    assert_eq!(before.len(), 1);
    assert!(before[0].wait_reason.is_none() && before[0].wait_expires_at.is_none());

    submitted(submit(&fx, ProposalKind::Wait, wait_payload("bazel test")).await);

    let during = fx.server_state.live_worker_states_snapshot();
    assert_eq!(during[0].wait_reason.as_deref(), Some("bazel test"));
    let expiry = during[0].wait_expires_at.as_deref().expect("wait expiry is surfaced");
    assert!(
        expiry.len() == 20 && expiry.ends_with('Z') && expiry.as_bytes()[10] == b'T',
        "expiry must be ISO-8601 UTC; got {expiry}",
    );

    // Replace the grant with one that lapsed in the past.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    fx.server_state
        .wait_registry
        .declare(&fx.execution_id, "bazel test".to_owned(), None, 1, now - 100)
        .unwrap();
    let after = fx.server_state.live_worker_states_snapshot();
    assert!(after[0].wait_reason.is_none() && after[0].wait_expires_at.is_none());
}

/// Every v1 kind must be submittable — a kind the engine accepts on the wire
/// but cannot store would be a dead verb the CLI still advertises.
#[tokio::test]
async fn every_kind_can_be_submitted() {
    for &kind in ProposalKind::ALL {
        let fx = WorkerFixture::new();
        let payload = match kind {
            ProposalKind::Attention => json!({"title": "T", "body_markdown": "B"}),
            ProposalKind::EffortEscalation => json!({"requested_level": "large", "reason": "R"}),
            ProposalKind::Blocked => json!({"reason": "R"}),
            ProposalKind::DeferredScope => json!({"category": "later", "summary": "S", "reason": "R"}),
            ProposalKind::FollowupTask => {
                json!({"proposed_name": "N", "proposed_description": "D", "rationale": "R"})
            }
            ProposalKind::AutomationOutcome => json!({"outcome": "skip", "reason": "clean"}),
            ProposalKind::PrCreated => json!({"pr_url": "https://github.com/o/r/pull/1"}),
            ProposalKind::ProjectPlan => json!({
                "entries": [{
                    "title": "Add the storage contract", "kind": "project_task",
                    "deliverables": ["Persist the validated plan."], "likely_changed_files": ["src/storage.rs"],
                    "estimated_changed_files": 2, "estimated_changed_lines": 200,
                    "effort": "small", "reasoning": "One reviewable storage seam.",
                    "description": "Add the validated plan table.",
                }],
                "edges": [],
            }),
            ProposalKind::ReviewGuide => json!({"body_markdown": "# Guide"}),
            ProposalKind::ReviewOutcomes => json!({"outcomes":[]}),
            ProposalKind::FindingDisposition => json!({
                "finding_id": "f_1",
                "disposition": "rejected_premise",
                "evidence": "src/lib.rs:42 already guards null",
            }),
            ProposalKind::MergeIntentReview => json!({
                "approved_head": "approved",
                "repaired_head": "repaired",
                "comparison_digest": "digest",
                "decision": "equivalent",
                "verdict": "The approved behaviour is unchanged.",
                "differences": [],
                "primary_concern": "",
                "files": ["src/lib.rs"],
            }),
            ProposalKind::FindingDecision => json!({
                "question_id": "oq_1",
                "decisions": [{
                    "id": "confirmation",
                    "title": "Clean up?",
                    "asking": "PR changes order.",
                    "wants": "Apply to queued items.",
                    "increase": "Small cleanup.",
                    "drop": "Temporary order difference.",
                    "choice": "Accept",
                    "reason": "Low impact.",
                }],
            }),
            ProposalKind::ReviewReport => {
                json!({
                    "batch_id": "rvb_missing",
                    "target_sha": "head_missing",
                    "report": {
                        "batch_id": "rvb_missing",
                        "pr_url": "https://github.com/o/r/pull/1",
                        "target_sha": "head_missing",
                        "phase": "pre_merge",
                        "summary": "Clean.",
                        "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
                        "findings": [],
                    },
                })
            }
            ProposalKind::ReviewVerdict => json!({
                "batch_id": "rvb_missing",
                "verdict": {
                    "batch_id": "rvb_missing",
                    "pr_url": "https://github.com/o/r/pull/1",
                    "target_sha": "head_missing",
                    "phase": "pre_merge",
                    "summary": "Clean.",
                    "revision_warranted": false,
                    "findings": [],
                    "contradictions": [],
                },
            }),
            ProposalKind::RunDone => json!({"outcome": "blocked", "summary": "S"}),
            ProposalKind::Wait => json!({"reason": "bazel test", "duration_secs": 60}),
            ProposalKind::SupersedeRevision => json!({"revision":"task_revision","reason":"Unstarted recovery"}),
            ProposalKind::Revise => json!({"brief": "Fix it"}),
            ProposalKind::Precursor => json!({"name": "Fix it on main", "brief": "Stand-alone."}),
            ProposalKind::Depend | ProposalKind::Undepend => json!({"on": "task_x"}),
            ProposalKind::Redispatch | ProposalKind::Unblock => json!({}),
            ProposalKind::ClearSignal => json!({"reason": "merge_conflict"}),
            ProposalKind::ArchiveRevision => json!({"revision": "task_x", "reason": "dead"}),
        };
        let response = submit(&fx, kind, payload).await;
        if kind.is_progression_verb() {
            // The progression verbs are valid payloads the engine judges: a
            // plain worker run is not a progression run, so each is refused and
            // stores nothing, whether or not the worker tier is enforced.
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted, "{kind}");
            assert!(
                error.message.contains("only a live progression run"),
                "{kind}: {}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::ProjectPlan {
            // A plain chore run is refused: project plans require a design task.
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
            assert!(
                error.message.contains("require a design task execution"),
                "{kind}: {}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::ReviewOutcomes {
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted);
            assert!(
                error.message.contains("no assigned review finding ids"),
                "{}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::FindingDisposition {
            // The fixture is a plain chore run whose description lists no
            // review findings; an unknown finding id is refused synchronously
            // without storing a row.
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted);
            assert!(
                error.message.contains("not listed in this revision's description"),
                "{}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::FindingDecision {
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted);
            assert!(
                error.message.contains("not a finding-decision run"),
                "{}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::MergeIntentReview {
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted);
            assert!(
                error.message.contains("not a merge-intent review run"),
                "{}",
                error.message
            );
            continue;
        }
        if kind == ProposalKind::ReviewGuide {
            // The fixture is a plain chore run with no review-guide attempt,
            // and a guide is accepted atomically or refused without a row:
            // the kind reaches the engine and is judged, nothing is stored.
            let error = rejected(response);
            assert_eq!(error.code, ProposalErrorCode::NotAccepted);
            assert!(
                error.message.contains("no running review-guide attempt"),
                "{}",
                error.message
            );
            continue;
        }
        let (proposal, _) = submitted(response);
        assert_eq!(proposal.kind, kind);
    }
}
