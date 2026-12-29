use super::*;
use crate::test_support::{create_test_chore, create_test_product};
use boss_protocol::{
    ExecutionStatus, PROPOSAL_CAP_PER_KIND_PER_EXECUTION, PROPOSAL_CAP_TOTAL_PER_EXECUTION, ProposalErrorCode,
};

/// A live run in a database that can be reopened, as an engine restart does.
struct Run {
    dir: tempfile::TempDir,
    db: WorkDb,
    execution_id: String,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Report limit");
        let execution = db
            .create_execution(
                crate::CreateExecutionInput::builder()
                    .work_item_id(chore.id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        Self {
            dir,
            db,
            execution_id: execution.id,
        }
    }

    fn restart_engine(&mut self) {
        self.db = WorkDb::open(self.dir.path().join("boss.db")).unwrap();
    }

    fn submit_with(
        &self,
        kind: ProposalKind,
        payload: &str,
        key: &str,
        flags: ProposalApplyFlags,
    ) -> std::result::Result<boss_protocol::WorkerProposal, ProposalSubmissionError> {
        self.db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &self.execution_id,
                    work_item_id: &self.db.get_execution(&self.execution_id).unwrap().work_item_id,
                    kind,
                    payload_json: payload,
                    idempotency_key: key,
                },
                flags,
            )
            .unwrap()
            .map(|submission| submission.proposal)
    }

    fn blocked_signal(&self, n: usize) -> std::result::Result<boss_protocol::WorkerProposal, ProposalSubmissionError> {
        self.submit_with(
            ProposalKind::Blocked,
            &serde_json::json!({"reason": format!("signal {n}")}).to_string(),
            &format!("signal-{n}"),
            ProposalApplyFlags::default(),
        )
    }

    fn report(&self, key: &str) -> std::result::Result<boss_protocol::WorkerProposal, ProposalSubmissionError> {
        self.submit_with(
            ProposalKind::RunDone,
            r#"{"outcome":"blocked","summary":"stuck"}"#,
            key,
            ProposalApplyFlags::default(),
        )
    }
}

#[test]
fn a_report_past_the_limit_is_refused_and_leaves_a_record_for_the_engine() {
    let mut run = Run::new();
    run.db.use_up_run_reports_for_test(&run.execution_id).unwrap();
    assert!(
        run.db
            .proposal_limit_reached(&run.execution_id, ProposalKind::RunDone)
            .unwrap()
    );

    let refusal = run.report("over").unwrap_err();
    assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
    // Every form of `propose done` shares the limit, so none may be suggested.
    assert!(!refusal.message.contains("propose done"), "{}", refusal.message);
    assert!(refusal.message.contains("Stop here"), "{}", refusal.message);

    run.restart_engine();
    let pending = run.db.pending_run_report_limit(&run.execution_id).unwrap().unwrap();
    assert_eq!(
        pending.report().unwrap().outcome,
        boss_protocol::RunDoneOutcome::Blocked
    );
}

#[test]
fn a_worker_that_keeps_trying_does_not_postpone_the_end_of_its_run() {
    let run = Run::new();
    run.db.use_up_run_reports_for_test(&run.execution_id).unwrap();
    run.report("first").unwrap_err();
    run.db
        .backdate_run_report_limit_for_test(&run.execution_id, 200)
        .unwrap();
    let first = run.db.pending_run_report_limit(&run.execution_id).unwrap().unwrap();
    run.report("second").unwrap_err();
    let second = run.db.pending_run_report_limit(&run.execution_id).unwrap().unwrap();
    assert_eq!(first.refused_at, second.refused_at);
}

#[test]
fn with_the_flag_off_the_refusal_records_nothing() {
    let run = Run::new();
    run.db.use_up_run_reports_for_test(&run.execution_id).unwrap();
    let refusal = run
        .submit_with(
            ProposalKind::RunDone,
            r#"{"outcome":"blocked","summary":"stuck"}"#,
            "over",
            ProposalApplyFlags {
                run_report_limit_resolution: false,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap_err();
    assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
    assert!(run.db.pending_run_report_limit(&run.execution_id).unwrap().is_none());
}

#[test]
fn an_engine_restart_neither_loses_nor_resets_the_count() {
    let mut run = Run::new();
    for n in 0..PROPOSAL_CAP_PER_KIND_PER_EXECUTION - 1 {
        run.blocked_signal(n).unwrap();
    }
    run.db.restart_run_report_allowance(&run.execution_id).unwrap();
    // The send-back is remembered across the restart...
    run.restart_engine();
    for n in 100..100 + PROPOSAL_CAP_PER_KIND_PER_EXECUTION - 1 {
        run.blocked_signal(n).unwrap();
    }
    // ...and a restart alone is not a send-back.
    run.restart_engine();
    run.blocked_signal(200).unwrap();
    assert_eq!(
        run.blocked_signal(201).unwrap_err().code,
        ProposalErrorCode::RateLimited
    );
}

#[test]
fn a_send_back_starts_the_total_limit_again() {
    let run = Run::new();
    let kinds = [
        (ProposalKind::Blocked, r#"{"reason":"r"}"#),
        (ProposalKind::Attention, r#"{"title":"t","body_markdown":"b"}"#),
        (
            ProposalKind::DeferredScope,
            r#"{"category":"later","summary":"s","reason":"r"}"#,
        ),
        (
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"n","proposed_description":"d","rationale":"r"}"#,
        ),
    ];
    for n in 0..PROPOSAL_CAP_TOTAL_PER_EXECUTION {
        let (kind, payload) = kinds[n % kinds.len()];
        run.submit_with(kind, payload, &format!("k-{n}"), ProposalApplyFlags::default())
            .unwrap();
    }
    let refusal = run.report("over").unwrap_err();
    assert!(refusal.message.contains("across all kinds"), "{}", refusal.message);
    run.db.restart_run_report_allowance(&run.execution_id).unwrap();
    assert!(run.db.pending_run_report_limit(&run.execution_id).unwrap().is_none());
    run.report("after").unwrap();
}
