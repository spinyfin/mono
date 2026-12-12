//! Publication recovery before review outcomes must not block a complete
//! non-fixed set, and lookup failures must not become Internal refusals.

use super::*;
use boss_protocol::{ExecutionKind, ExecutionStatus};
use boss_work_db::{CreateExecutionInput, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, ReviewVerdictInput};
use std::sync::atomic::{AtomicUsize, Ordering};

struct FailingPrDetector {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FailingPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("github unavailable");
    }
}

fn assign_followup_without_pr(fx: &WorkerFixture, finding_id: &str) {
    let db = &fx.server_state.work_db;
    let product_id = db.get_work_item(&fx.work_item_id).unwrap().product_id().to_owned();
    let origin = boss_engine_runtime::test_support::create_test_chore(db, product_id, "Review target");
    let reviewer = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&origin.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let payload = json!({"batch_id":"unused", "verdict":{
        "batch_id":"unused", "pr_url":"https://github.com/example/repo/pull/42",
        "target_sha":"reviewed", "phase":"pre_merge", "summary":"One issue",
        "revision_warranted":true, "contradictions":[],
        "findings":[{
            "id": finding_id, "severity":"high", "category":"correctness", "confidence":"high",
            "file":"src/lib.rs", "title":"Handle the error", "detail":"Return the error",
            "sources":["codex-1"]
        }]
    }});
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
             VALUES ('verdict-proposal', ?1, ?2, 'review_verdict', ?3, 'verdict', 'applied', '2026-01-01T00:00:00Z')",
            rusqlite::params![reviewer.id, origin.id, payload.to_string()],
        )
        .unwrap();
        boss_work_db::WorkDb::insert_review_verdict_in_tx(
            &conn,
            &reviewer.id,
            &origin.id,
            &ReviewVerdictInput {
                head_sha: Some("reviewed".into()),
                findings_count: 1,
                revision_warranted: true,
                gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts SET proposal_id = 'verdict-proposal', revision_task_id = ?1 WHERE execution_id = ?2",
            rusqlite::params![fx.work_item_id, reviewer.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'followup', pr_url = NULL WHERE id = ?1",
            rusqlite::params![fx.work_item_id],
        )
        .unwrap();
    }
    assert!(
        db.review_remediation_needs_pr(&fx.execution_id).unwrap(),
        "the assigned follow-up must be missing a PR so recovery would otherwise run"
    );
}

fn failing_fixture() -> (WorkerFixture, Arc<FailingPrDetector>) {
    let detector = Arc::new(FailingPrDetector {
        calls: AtomicUsize::new(0),
    });
    let fx = WorkerFixture::with_state(test_server_state_with_fakes_and_pr_detector(detector.clone(), None));
    (fx, detector)
}

#[tokio::test]
async fn all_non_fixed_outcomes_are_accepted_without_publication_lookup() {
    let (fx, detector) = failing_fixture();
    assign_followup_without_pr(&fx, "C1");

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::ReviewOutcomes,
            json!({"outcomes":[{
                "finding_id":"C1",
                "outcome":"not_fixed",
                "reason":"The branch no longer uses this path"
            }]}),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    assert_eq!(detector.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn publication_lookup_failure_does_not_block_fixed_outcomes_as_internal() {
    let (fx, detector) = failing_fixture();
    assign_followup_without_pr(&fx, "C1");

    let error = rejected(
        submit(
            &fx,
            ProposalKind::ReviewOutcomes,
            json!({"outcomes":[{
                "finding_id":"C1",
                "outcome":"fixed",
                "commit_sha":"a".repeat(40)
            }]}),
        )
        .await,
    );
    assert_eq!(error.code, ProposalErrorCode::NotAccepted);
    assert!(
        error.message.contains("publish the remediation PR"),
        "{}",
        error.message
    );
    assert!(detector.calls.load(Ordering::SeqCst) >= 1);
}
