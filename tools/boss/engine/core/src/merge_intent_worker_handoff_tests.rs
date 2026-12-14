//! End-to-end tests that worker-side merge-queue repairs route through the
//! engine's standing merge-request path (`DirectMergeExecutor` /
//! `merge_when_ready`), record merge-intent history, and respect
//! `merge_mutation_rate_limit_guard` backoff.

use std::sync::Mutex;

use async_trait::async_trait;
use boss_engine_merge_intent_review::{Decision, RepairReview, TransientFailure};
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput, CreateProductInput, CreateRevisionInput,
    ExecutionKind, ExecutionStatus, ProposalKind, ProposalState, QueueCiEvidence, QueueCiRun, RunDoneOutcome,
    RunDoneProposalPayload, WorkItemPatch,
};
use boss_work_db::{
    CiRemediationInsertInput, FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState, PrPollStateInput,
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, ReviewVerdictInput, SubmitWorkerProposalInput, WorkDb,
};

use super::*;
use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeNotAnswered};

const PR: &str = "https://github.com/spinyfin/mono/pull/4820";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const QUEUE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Default)]
struct RecordingExecutor {
    merges: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectMergeExecutor for RecordingExecutor {
    async fn execute(&self, _: &str) -> anyhow::Result<DirectMergeSuccess> {
        unreachable!("remerge pins head")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> anyhow::Result<DirectMergeSuccess> {
        let head = head.expect("remerge pins head").to_owned();
        self.merges.lock().unwrap().push(head.clone());
        Ok(DirectMergeSuccess { head_sha: head })
    }

    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct EquivalentReview;

#[async_trait]
impl RepairReview for EquivalentReview {
    async fn assess(&self, _: &str, _: &str, _: &str) -> Result<Decision, TransientFailure> {
        Ok(Decision::Equivalent("equivalent".into()))
    }
}

fn setup_in_review_chore(head: &str) -> (WorkDb, PendingMergeCheck) {
    let db = WorkDb::open(":memory:".into()).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Fix queue CI")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.update_task_pr_poll_state(
        &chore.id,
        PrPollStateInput {
            caller: "merge_intent_worker_handoff_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some(head),
            ..Default::default()
        },
    )
    .unwrap();
    let review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&review_exec.id],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &review_exec.id,
        &chore.id,
        &ReviewVerdictInput {
            head_sha: Some(head.to_owned()),
            gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            findings_count: 0,
            revision_warranted: false,
        },
    )
    .unwrap();
    drop(conn);
    let candidate = PendingMergeCheck {
        work_item_id: chore.id,
        product_id: product.id,
        pr_url: PR.into(),
    };
    (db, candidate)
}

#[tokio::test]
async fn legacy_merge_queue_rebounce_delivery_routes_through_engine_merge_path_without_worker_enqueue() {
    let (db, candidate) = setup_in_review_chore(HEAD);
    let id = &candidate.work_item_id;
    let attempt = db
        .insert_ci_remediation_with_queue_base(
            CiRemediationInsertInput::builder()
                .product_id(&candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(4820)
                .head_branch("feature")
                .head_sha_at_trigger(format!("mq:{HEAD}"))
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha(QUEUE)
                .build(),
            Some(&"d".repeat(40)),
        )
        .unwrap()
        .unwrap();
    // Simulate a legacy attempt created before merge_intents existed.
    db.connect()
        .unwrap()
        .execute("DELETE FROM merge_intents WHERE work_item_id = ?1", [id])
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(id)
                .description("Fix queue CI")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    let execution = crate::test_support::create_ready_chore_execution(&db, revision.id.clone());
    let payload = RunDoneProposalPayload {
        outcome: RunDoneOutcome::Delivered,
        summary: "Verified on rebased main; handing off to engine".into(),
        question: None,
        queue_ci_evidence: Some(
            QueueCiEvidence::builder()
                .main_sha("c".repeat(40))
                .verified_head_sha(HEAD)
                .queue_sha(QUEUE)
                .queue_base_sha("d".repeat(40))
                .runs(vec![QueueCiRun {
                    check_name: "bazel-build-test".into(),
                    source_url: "https://buildkite.com/example/1".into(),
                    command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                    exit_code: 0,
                    output: "passed".into(),
                    coverage: "all failed targets".into(),
                }])
                .build(),
        ),
        superseded_by: None,
    };
    let applied = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &revision.id,
            kind: ProposalKind::RunDone,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "legacy-handoff",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        applied.state,
        ProposalState::Applied,
        "legacy queue delivery must succeed without a worker enqueuePullRequest receipt: {:?}",
        applied.decision_reason
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&revision.id])
        .unwrap();

    // Settling routes the merge through DirectMergeExecutor (the engine's
    // merge_when_ready path) and records merge-intent history.
    let executor = RecordingExecutor::default();
    let settled = settle(&db, &candidate, &executor, &EquivalentReview).await.unwrap();
    assert!(matches!(settled, Some(Settled::Remerged { .. })), "{settled:?}");
    assert_eq!(*executor.merges.lock().unwrap(), [HEAD]);
    assert_eq!(
        db.get_active_github_merge_intent(id, PR)
            .unwrap()
            .map(|row| row.head_sha)
            .as_deref(),
        Some(HEAD)
    );
    let events: Vec<String> = db
        .list_task_field_audit(id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .filter_map(|row| {
            row.new_value
                .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
                .and_then(|v| v["event"].as_str().map(str::to_owned))
        })
        .collect();
    assert!(
        events.iter().any(|e| e == "accepted"),
        "expected accepted in {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "merge_attempted"),
        "expected merge_attempted in {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "enqueued"),
        "expected enqueued in {events:?}"
    );
}

#[tokio::test]
async fn rate_limited_remerge_backs_off_under_merge_mutation_rate_limit_guard() {
    struct RateLimitedExecutor {
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl DirectMergeExecutor for RateLimitedExecutor {
        async fn execute(&self, _: &str) -> anyhow::Result<DirectMergeSuccess> {
            unreachable!("remerge pins head")
        }

        async fn execute_matching_head(&self, _: &str, _: Option<&str>) -> anyhow::Result<DirectMergeSuccess> {
            *self.calls.lock().unwrap() += 1;
            Err(anyhow::Error::new(MergeNotAnswered::new(
                "gh pr merge failed: API rate limit already exceeded",
            )))
        }

        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let (db, candidate) = setup_in_review_chore(HEAD);
    let id = &candidate.work_item_id;
    let intent = db.record_merge_intent(id, PR, Some(HEAD)).unwrap();
    db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(id)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    db.retire_github_merge_intent(id, PR, "dequeued").unwrap();

    let executor = RateLimitedExecutor { calls: Mutex::new(0) };
    let cooldown = boss_engine_merge_poller::Cooldown::new();

    // First attempt hits GitHub, receives rate limit, activates cooldown,
    // schedules a persisted retry no earlier than the cooldown end, and keeps
    // the standing merge request intact without lapsing it.
    let now_before = boss_engine_utils::epoch_time::now_epoch_secs();
    let first = remerge_with_guard(
        &db,
        &candidate,
        &executor,
        &intent,
        HEAD.to_owned(),
        RemergeBasis::Unchanged,
        RateLimitGuard {
            cooldown: &cooldown,
            enabled: true,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(first, Some(Settled::RetryScheduled)),
        "rate-limited remerge must schedule a persisted retry, got {first:?}"
    );
    assert_eq!(*executor.calls.lock().unwrap(), 1);
    assert!(cooldown.active(std::time::Instant::now()));
    let active = db
        .active_merge_intent(id, PR)
        .unwrap()
        .expect("rate limit must not cancel the standing request");
    let cooldown_secs = boss_engine_merge_poller::MERGE_DISARM_COOLDOWN.as_secs() as i64;
    assert!(
        !db.merge_retry_due(&active.id, now_before + cooldown_secs - 1).unwrap(),
        "scheduled retry must not be due before the rate-limit cooldown ends"
    );
    let detail = active
        .detail
        .as_deref()
        .expect("scheduled retry must populate card detail");
    assert!(
        detail.starts_with("GitHub rate limit; Boss will retry at "),
        "unexpected card detail: {detail}"
    );

    // Subsequent attempts while the guard is on and cooling down stand down
    // without calling GitHub again.
    for _ in 0..6 {
        let skipped = remerge_with_guard(
            &db,
            &candidate,
            &executor,
            &intent,
            HEAD.to_owned(),
            RemergeBasis::Unchanged,
            RateLimitGuard {
                cooldown: &cooldown,
                enabled: true,
            },
        )
        .await
        .unwrap();
        assert!(skipped.is_none());
    }
    assert_eq!(
        *executor.calls.lock().unwrap(),
        1,
        "guard must suppress retries during rate-limit cooldown"
    );
    assert!(db.active_merge_intent(id, PR).unwrap().is_some());

    // Turning the guard off (and with transient retry disabled so its persisted
    // backoff does not hold the call) bypasses the in-memory cooldown.
    let _ = crate::merge_when_ready::with_merge_transient_retry_enabled(
        false,
        remerge_with_guard(
            &db,
            &candidate,
            &executor,
            &intent,
            HEAD.to_owned(),
            RemergeBasis::Unchanged,
            RateLimitGuard {
                cooldown: &cooldown,
                enabled: false,
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(*executor.calls.lock().unwrap(), 2);
}
