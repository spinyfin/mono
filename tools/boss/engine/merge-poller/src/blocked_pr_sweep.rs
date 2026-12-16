//! Blocked-PR sweep: for every open Boss-tracked PR, say *why* it is not
//! progressing, re-kick the one engine path that has no other owner, and
//! store the answer where the Review column renders it.
//!
//! Runs at the end of every merge-poller pass (`merge_poller::run_one_pass_observed`),
//! i.e. on the poller's 60s cadence, after that pass has written the
//! lifecycle state (CI, mergeability, conflict / CI-fix attempts, reaped
//! review batches) the diagnosis reads. It makes no GitHub or Buildkite
//! calls of its own: the facts come from the work database
//! (`WorkDb::blocked_pr_facts`), the rules from
//! `boss_blocked_pr_diagnosis::diagnose`.
//!
//! Remediation here is deliberately limited to the gap no existing sweep
//! covers — a `todo` revision whose last execution ended terminal with no
//! successor (the orphan sweep handles `active` work items, the todo
//! promoter handles `waiting_dependency` ones). Transient CI retries happen
//! inside `ci_watch` via `crate::ci_infra_triage`; conflict resolution,
//! CI-fix revisions and review re-admission already have owners, so for
//! those the sweep only renders their state. Every re-dispatch is a
//! `pr_blocked_remediations` row, and
//! `boss_blocked_pr_diagnosis::DEAD_REVISION_REDISPATCH_BUDGET` is counted
//! from that table, per PR head.
//!
//! Gated by the default-ON `blocked_pr_sweep` runtime kill switch.

use boss_blocked_pr_diagnosis::{Action, diagnose};
use boss_protocol::RequestExecutionInput;

use crate::work::{
    BlockedPrRemediationInput, PendingMergeCheck, REMEDIATION_CATEGORY_REVISION_REDISPATCH,
    REMEDIATION_OUTCOME_PENDING, REMEDIATION_OUTCOME_REQUEST_FAILED, REMEDIATION_OUTCOME_REQUESTED, WorkDb,
};
use boss_execution_contracts::ExecutionPublisher;

/// Per-pass counters, folded into the merge poller's `SweepOutcome`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlockedPrSweepOutcome {
    /// Review-lane cards examined.
    pub examined: usize,
    /// Cards whose stored diagnosis was created or changed.
    pub diagnosed: usize,
    /// Cards whose stored diagnosis was removed because they are healthy.
    pub cleared: usize,
    /// Dead revisions re-dispatched.
    pub redispatched: usize,
    /// Cards whose diagnosis needs a human.
    pub needs_human: usize,
}

/// Diagnose every Review-lane card with a bound PR.
pub async fn run_one_pass(work_db: &WorkDb, publisher: &dyn ExecutionPublisher) -> BlockedPrSweepOutcome {
    let mut outcome = BlockedPrSweepOutcome::default();
    // Disabling the sweep restores the prior card projection and publishes
    // removal of any diagnoses written while it was enabled.
    let candidates = if !publisher.feature_flag_enabled(boss_feature_flags::BLOCKED_PR_SWEEP_FLAG) {
        Vec::new()
    } else {
        match work_db.list_blocked_pr_sweep_candidates() {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(?err, "blocked-pr sweep: failed to list candidates");
                return outcome;
            }
        }
    };
    for candidate in &candidates {
        diagnose_one(work_db, publisher, candidate, &mut outcome).await;
    }
    // A diagnosis only describes a card the sweep still examines; one that
    // left review ownership (a fix run resumed it, it merged, it was
    // blocked elsewhere) must not keep its reason.
    let current: Vec<String> = candidates.iter().map(|c| c.work_item_id.clone()).collect();
    match work_db.prune_pr_blocked_diagnoses(&current) {
        Ok(removed) => {
            for (work_item_id, product_id) in removed {
                outcome.cleared += 1;
                if !product_id.is_empty() {
                    publisher
                        .publish_work_item_changed(&product_id, &work_item_id, "blocked_pr_cleared")
                        .await;
                }
            }
        }
        Err(err) => tracing::warn!(?err, "blocked-pr sweep: failed to prune stale diagnoses"),
    }
    if outcome.diagnosed + outcome.cleared + outcome.redispatched > 0 {
        tracing::info!(
            examined = outcome.examined,
            diagnosed = outcome.diagnosed,
            cleared = outcome.cleared,
            redispatched = outcome.redispatched,
            needs_human = outcome.needs_human,
            "blocked-pr sweep: pass complete",
        );
    }
    outcome
}

/// Diagnose one card, apply its action, and store or clear its reason.
pub async fn diagnose_one(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    outcome: &mut BlockedPrSweepOutcome,
) {
    outcome.examined += 1;
    let (facts, head_sha) = match work_db.blocked_pr_facts(&candidate.work_item_id) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "blocked-pr sweep: failed to gather facts");
            return;
        }
    };
    let Some(diagnosis) = diagnose(&facts) else {
        match work_db.clear_pr_blocked_diagnosis(&candidate.work_item_id) {
            Ok(true) => {
                outcome.cleared += 1;
                publisher
                    .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "blocked_pr_cleared")
                    .await;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "blocked-pr sweep: failed to clear diagnosis")
            }
        }
        return;
    };

    let action_label = match &diagnosis.action {
        Action::None => "none",
        Action::NeedsHuman => "needs_human",
        Action::RedispatchRevision { .. } => "redispatch_revision",
    };
    if let Action::RedispatchRevision { revision_id } = &diagnosis.action {
        let redispatched = redispatch_revision(work_db, publisher, candidate, head_sha.as_deref(), revision_id).await;
        if redispatched {
            outcome.redispatched += 1;
        }
    }
    if diagnosis.action == Action::NeedsHuman {
        outcome.needs_human += 1;
    }
    match work_db.upsert_pr_blocked_diagnosis(
        &candidate.work_item_id,
        diagnosis.category.key(),
        &diagnosis.reason,
        action_label,
    ) {
        Ok(true) => {
            outcome.diagnosed += 1;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                category = diagnosis.category.key(),
                reason = %diagnosis.reason,
                action = action_label,
                "blocked-pr sweep: diagnosis",
            );
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "blocked_pr_diagnosed")
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "blocked-pr sweep: failed to store diagnosis")
        }
    }
}

/// Re-request an execution for a revision whose last run died with no
/// successor — the same path `bossctl work start` uses. The diagnosis has
/// already checked the per-head budget. The ledger row is written as
/// `pending` before the request and finished afterwards, so the budget
/// holds across a crash in between, and a ledger that cannot be written
/// means no re-dispatch.
async fn redispatch_revision(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    head_sha: Option<&str>,
    revision_id: &str,
) -> bool {
    let reservation = BlockedPrRemediationInput::builder()
        .work_item_id(candidate.work_item_id.clone())
        .maybe_head_sha(head_sha)
        .category(REMEDIATION_CATEGORY_REVISION_REDISPATCH)
        .signal("dead_revision")
        .target(revision_id)
        .action("request_execution")
        .outcome(REMEDIATION_OUTCOME_PENDING)
        .build();
    let row_id = match work_db.record_pr_blocked_remediation(reservation) {
        Ok(id) => id,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                revision_id,
                ?err,
                "blocked-pr sweep: could not reserve a re-dispatch in the ledger; not re-dispatching",
            );
            return false;
        }
    };
    // Any still-live execution row means another path got here first; the
    // guard returns it and we must not stack a second one.
    let result = work_db.request_execution_with_live_check(
        RequestExecutionInput::builder()
            .work_item_id(revision_id.to_owned())
            .build(),
        |_| true,
    );
    let (outcome, detail) = match &result {
        Ok(exec) => (REMEDIATION_OUTCOME_REQUESTED, format!("execution {}", exec.id)),
        Err(err) => (REMEDIATION_OUTCOME_REQUEST_FAILED, format!("{err:#}")),
    };
    if let Err(err) = work_db.update_pr_blocked_remediation(row_id, outcome, &detail) {
        tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "blocked-pr sweep: failed to finish re-dispatch ledger row");
    }
    match result {
        Ok(_) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                revision_id,
                detail = %detail,
                "blocked-pr sweep: re-dispatched dead revision",
            );
            publisher.kick_scheduler();
            true
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                revision_id,
                error = %format!("{err:#}"),
                "blocked-pr sweep: re-dispatch of dead revision refused",
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use boss_protocol::{CreateRevisionInput, FrontendEvent};

    use super::*;
    use crate::test_support::*;
    use crate::work::{FakePrStateChecker, PrOpenState, REMEDIATION_OUTCOME_RETRIED, WorkItem, WorkItemPatch};

    /// Wraps [`RecordingPublisher`] with an explicit `blocked_pr_sweep` flag
    /// value so sweep tests exercise both the enabled path and the kill switch.
    struct SweepPublisher {
        inner: RecordingPublisher,
        sweep_enabled: bool,
        infra_retry_enabled: bool,
    }

    impl SweepPublisher {
        fn enabled() -> Arc<Self> {
            Arc::new(Self {
                inner: RecordingPublisher::default(),
                sweep_enabled: true,
                infra_retry_enabled: false,
            })
        }

        fn disabled() -> Arc<Self> {
            Arc::new(Self {
                inner: RecordingPublisher::default(),
                sweep_enabled: false,
                infra_retry_enabled: false,
            })
        }

        fn with_flags(sweep_enabled: bool, infra_retry_enabled: bool) -> Arc<Self> {
            Arc::new(Self {
                inner: RecordingPublisher::default(),
                sweep_enabled,
                infra_retry_enabled,
            })
        }

        async fn lifecycle_reasons(&self) -> Vec<String> {
            self.inner.lifecycle_reasons().await
        }
    }

    #[async_trait]
    impl ExecutionPublisher for SweepPublisher {
        async fn publish(&self, product_id: &str, work_item_id: &str, execution_id: &str, status: &str) {
            self.inner.publish(product_id, work_item_id, execution_id, status).await;
        }
        async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
            self.inner
                .publish_work_item_changed(product_id, work_item_id, reason)
                .await;
        }
        async fn publish_frontend_event_on_product(&self, product_id: &str, event: FrontendEvent) {
            self.inner.publish_frontend_event_on_product(product_id, event).await;
        }
        fn feature_flag_enabled(&self, flag_name: &str) -> bool {
            match flag_name {
                boss_feature_flags::BLOCKED_PR_SWEEP_FLAG => self.sweep_enabled,
                boss_feature_flags::CI_INFRA_FAILURE_RETRY_FLAG => self.infra_retry_enabled,
                _ => false,
            }
        }
    }

    fn in_review_chore(db: &WorkDb, name: &str) -> PendingMergeCheck {
        let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(db, product.id.clone(), name);
        let pr_url = format!("https://github.com/foo/bar/pull/{}", name.len());
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.clone()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable', pr_head_sha = 'head-1'
                 WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        PendingMergeCheck {
            work_item_id: chore.id,
            product_id: product.id,
            pr_url,
        }
    }

    fn set_ci_failing(db: &WorkDb, chore: &str) {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_state = 'fail',
                        ci_required_detail = '[{\"name\":\"buildkite/mono/checks\",\"conclusion\":\"FAILURE\"}]'
                 WHERE id = ?1",
                [chore],
            )
            .unwrap();
    }

    fn task(db: &WorkDb, id: &str) -> boss_protocol::Task {
        match db.get_work_item(id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected a chore, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn healthy_card_has_no_reason_and_a_failing_one_gets_one_then_loses_it() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "healthy");

        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.examined, 1);
        assert_eq!(outcome.diagnosed, 0);
        assert!(task(&db, &c.work_item_id).review_blocked_reason.is_none());

        set_ci_failing(&db, &c.work_item_id);
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.diagnosed, 1);
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("ci_failing_no_remediation"));
        assert_eq!(
            t.review_blocked_reason.as_deref(),
            Some("CI failing on buildkite/mono/checks; no fix revision is running (attempts 0/3)")
        );
        assert!(
            publisher
                .lifecycle_reasons()
                .await
                .contains(&"blocked_pr_diagnosed".to_owned())
        );

        // The stored reason is a board input: a reader following only the
        // board-change journal sees the card change.
        let journaled = |db: &WorkDb| -> i64 {
            db.connect()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM board_changes WHERE item_id = ?1 AND source = 'pr_blocked_diagnoses'",
                    [&c.work_item_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(journaled(&db), 1);

        // Unchanged facts: no second publish, and nothing journaled.
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.diagnosed, 0);
        assert_eq!(journaled(&db), 1);

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1",
                [&c.work_item_id],
            )
            .unwrap();
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.cleared, 1);
        assert_eq!(journaled(&db), 2, "clearing the reason is journaled too");
        assert!(task(&db, &c.work_item_id).review_blocked_reason.is_none());
        assert!(
            publisher
                .lifecycle_reasons()
                .await
                .contains(&"blocked_pr_cleared".to_owned())
        );
    }

    #[tokio::test]
    async fn diagnosis_names_only_failed_required_pr_checks() {
        let (_dir, db) = open_db();
        let c = in_review_chore(&db, "mixed-checks");
        set_ci_failing(&db, &c.work_item_id);
        let detail = serde_json::json!([
            {"name":"red", "state":"failed", "is_required":true},
            {"name":"green", "state":"passed", "is_required":true},
            {"name":"waiting", "state":"pending", "is_required":true},
            {"name":"optional", "state":"failed", "is_required":false},
            {"name":"queue", "state":"failed", "surface":"merge_queue"},
            {"name":"legacy-red", "conclusion":"FAILURE"},
            {"name":"legacy-green", "conclusion":"SUCCESS"}
        ])
        .to_string();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_detail = ?2 WHERE id = ?1",
                rusqlite::params![c.work_item_id, detail],
            )
            .unwrap();
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_eq!(facts.ci.failing_checks, vec!["red", "legacy-red"]);
        let diagnosis = diagnose(&facts).unwrap();
        assert!(diagnosis.reason.contains("CI failing on red, legacy-red"));
    }

    #[tokio::test]
    async fn classification_retry_facts_track_head_budget_and_newer_fix_decisions() {
        let (_dir, db) = open_db();
        let c = in_review_chore(&db, "retry-facts");
        set_ci_failing(&db, &c.work_item_id);
        let record = |job: &str, head: &str, check: &str, decision: &str, requested: bool| {
            db.record_ci_failure_classification(
                crate::work::CiFailureClassificationInsertInput::builder()
                    .product_id(&c.product_id)
                    .work_item_id(&c.work_item_id)
                    .pr_url(&c.pr_url)
                    .head_sha(head)
                    .check_name(check)
                    .job_id(job)
                    .verdict("infra")
                    .decision(decision)
                    .retry_requested(requested)
                    .build(),
            )
            .unwrap();
        };
        record("other-head", "old", "buildkite/mono/checks", "retried", true);
        assert_eq!(db.count_infra_retries_for_head(&c.work_item_id, "head-1").unwrap(), 0);
        record("first", "head-1", "buildkite/mono/checks", "retried", true);
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_eq!(facts.ci.last_transient_retry.unwrap().attempt, 1);
        record(
            "lineage",
            "head-1",
            "buildkite/mono/checks",
            "fallback_job_retry_limit",
            false,
        );
        let (mut facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert!(facts.ci.last_transient_retry.is_none());
        facts.ci.attempts_used = facts.ci.budget;
        assert_eq!(
            diagnose(&facts).unwrap().category,
            boss_blocked_pr_diagnosis::Category::CiFixExhausted
        );
        record("second", "head-1", "buildkite/mono/checks", "retried", true);
        record(
            "head-limit",
            "head-1",
            "buildkite/mono/checks",
            "fallback_retry_limit",
            false,
        );
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        let retry = facts.ci.last_transient_retry.unwrap();
        assert_eq!(retry.outcome, "budget_exhausted");
        assert_eq!(retry.attempt, retry.budget);
        record("fix", "head-1", "buildkite/mono/checks", "dispatch_fix", false);
        assert!(
            db.blocked_pr_facts(&c.work_item_id)
                .unwrap()
                .0
                .ci
                .last_transient_retry
                .is_none()
        );
        record("green-retry", "head-1", "now-green", "retried", true);
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_ne!(
            diagnose(&facts).unwrap().category,
            boss_blocked_pr_diagnosis::Category::CiTransientRetrying
        );
    }

    #[tokio::test]
    async fn dead_todo_revision_is_redispatched_once_and_the_card_says_so() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "dead-rev");
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(c.work_item_id.clone())
                    .description("Fix failing CI: checks")
                    .created_via("ci-fix:crm_test")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        // The worker died: its only execution ended `orphaned` long ago.
        let conn = db.connect().unwrap();
        let changed = conn
            .execute(
                "UPDATE work_executions SET status = 'orphaned', created_at = CAST(CAST(created_at AS INTEGER) - 3600 AS TEXT)
                 WHERE work_item_id = ?1",
                [&revision.id],
            )
            .unwrap();
        assert!(changed >= 1, "create_revision minted an initial execution");
        conn.execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&revision.id])
            .unwrap();
        drop(conn);

        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.redispatched, 1, "{outcome:?}");
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("revision_dead"));
        assert!(
            t.review_blocked_reason
                .as_deref()
                .unwrap()
                .contains("has no running worker (last run orphaned); re-dispatching (1/2 on this PR head)"),
            "{:?}",
            t.review_blocked_reason
        );
        let live: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1
                 AND status NOT IN ('completed','failed','abandoned','cancelled','orphaned')",
                [&revision.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 1, "a fresh execution was requested");
        let ledger = db
            .list_pr_blocked_remediations(
                &c.work_item_id,
                crate::work::REMEDIATION_CATEGORY_REVISION_REDISPATCH,
                Some("head-1"),
                None,
            )
            .unwrap();
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0].outcome, REMEDIATION_OUTCOME_REQUESTED);

        // With a live execution the revision is no longer dead: the card
        // moves to In Revision and the reason is cleared.
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.redispatched, 0);
        assert_eq!(outcome.cleared, 1);
        assert!(task(&db, &c.work_item_id).review_blocked_reason.is_none());
    }

    fn insert_batch(db: &WorkDb, id: &str, root: &str, target_sha: &str, status: &str, generation: i64) {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_batches
                     (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url,
                      status, target_sha, updated_at, generation, explicit)
                 VALUES (?1, ?2, 'base', '{}', ?3, 'pre_merge', 1, 'https://github.com/foo/bar/pull/1', ?4, ?5, ?3, ?6, 0)",
                rusqlite::params![id, root, format!("{generation}"), status, target_sha, generation],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn review_batch_diagnosis_is_scoped_to_the_current_head() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "batch-head");
        insert_batch(&db, "b-old", &c.work_item_id, "head-0", "failed", 2);
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert!(
            facts.review.latest_pre_merge_batch.is_none(),
            "a failed batch for an earlier head is not the current head's batch"
        );
        run_one_pass(&db, publisher.as_ref()).await;
        assert!(task(&db, &c.work_item_id).review_blocked_reason.is_none());

        insert_batch(&db, "b-new", &c.work_item_id, "head-1", "failed", 1);
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        let batch = facts.review.latest_pre_merge_batch.unwrap();
        assert_eq!((batch.status.as_str(), batch.generation), ("failed", 1));
        run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(
            task(&db, &c.work_item_id).review_blocked_category.as_deref(),
            Some("review_readmission_pending")
        );
        run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(
            task(&db, &c.work_item_id).review_blocked_category.as_deref(),
            Some("review_readmission_pending"),
            "batch admission remains available on subsequent passes"
        );
    }

    #[tokio::test]
    async fn dead_active_revision_grace_counts_from_when_the_run_ended() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "dead-active");
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(c.work_item_id.clone())
                    .description("Address review findings")
                    .created_via("review:test")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        // A run that started an hour ago and ended `ended_secs_ago` ago.
        let end_run = |ended_secs_ago: i64| {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'orphaned',
                        created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 3600 AS TEXT),
                        finished_at = CAST(CAST(strftime('%s','now') AS INTEGER) - ?2 AS TEXT)
                 WHERE work_item_id = ?1",
                rusqlite::params![&revision.id, ended_secs_ago],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
                .unwrap();
        };
        end_run(60);
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.redispatched, 0, "{outcome:?}");
        let reason = task(&db, &c.work_item_id).review_blocked_reason.unwrap_or_default();
        assert!(reason.contains("waiting for orphan recovery"), "{reason}");

        end_run(3600);
        run_one_pass(&db, publisher.as_ref()).await;
        let reason = task(&db, &c.work_item_id).review_blocked_reason.unwrap_or_default();
        assert!(reason.contains("orphan recovery did not re-dispatch"), "{reason}");
    }

    #[tokio::test]
    async fn redispatch_budget_counts_per_head_across_revisions_and_resets_on_a_new_head() {
        let (_dir, db) = open_db();
        let c = in_review_chore(&db, "head-budget");
        let ledger_row = |head: &str, revision: &str, outcome: &str| {
            db.record_pr_blocked_remediation(
                BlockedPrRemediationInput::builder()
                    .work_item_id(c.work_item_id.clone())
                    .head_sha(head)
                    .category(REMEDIATION_CATEGORY_REVISION_REDISPATCH)
                    .signal("dead_revision")
                    .target(revision)
                    .action("request_execution")
                    .outcome(outcome)
                    .build(),
            )
            .unwrap()
        };
        // Two different revisions, one head: shared allowance. A pending
        // reservation counts like a finished request.
        ledger_row("head-1", "rev_a", REMEDIATION_OUTCOME_REQUESTED);
        ledger_row("head-1", "rev_b", REMEDIATION_OUTCOME_PENDING);
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_eq!(facts.head_redispatches_used, 2);
        // A different head starts over.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1",
                [&c.work_item_id],
            )
            .unwrap();
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_eq!(facts.head_redispatches_used, 0);
    }

    #[tokio::test]
    async fn review_verdicts_are_read_for_the_current_head_only() {
        let (_dir, db) = open_db();
        let c = in_review_chore(&db, "verdict-head");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET review_required_state = 'required' WHERE id = ?1",
                [&c.work_item_id],
            )
            .unwrap();
        insert_execution(&db, "review-old", &c.work_item_id, "pr_review", "completed", 300);
        insert_execution(&db, "review-current", &c.work_item_id, "pr_review", "completed", 200);
        for (id, execution, head, gate, created) in [
            ("verdict-old", "review-old", "head-old", "skipped_cycle_cap", "30"),
            ("verdict-current", "review-current", "head-1", "skipped_noop", "20"),
        ] {
            db.connect().unwrap().execute(
                "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, created_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6)",
                rusqlite::params![id, execution, c.work_item_id, head, gate, created],
            ).unwrap();
        }
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert_eq!(facts.review.review_required_state.as_deref(), Some("required"));
        assert!(facts.review.head_known);
        assert_eq!(facts.review.head_verdict.unwrap().gate_outcome, "skipped_noop");
    }

    fn insert_execution(db: &WorkDb, id: &str, work_item: &str, kind: &str, status: &str, age_secs: i64) {
        let created = boss_engine_utils::epoch_time::now_epoch_secs() - age_secs;
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, dispatch_wait_reason)
                 VALUES (?1, ?2, ?3, ?4, 'git@github.com:foo/bar.git', ?5, 'cube_workspace_lease')",
                rusqlite::params![id, work_item, kind, status, created.to_string()],
            )
            .unwrap();
    }

    fn insert_member(db: &WorkDb, id: &str, batch: &str, execution: &str, attempt: i64) {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_batch_members
                     (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role,
                      status, updated_at, execution_id)
                 VALUES (?1, ?2, ?4, '1', 'high', 'claude', 'm', 'claude_reviewer', 'pending', '1', ?3)",
                rusqlite::params![id, batch, execution, attempt],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn a_batch_reviewer_stuck_in_dispatch_gets_a_reason_even_on_a_pending_review_root() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "reviewer-stuck");
        insert_batch(&db, "b-live", &c.work_item_id, "head-1", "collecting", 1);
        for (attempt, (stage, age)) in [
            ("claimed", 45 * 60),
            ("workspace_recovery", 45 * 60),
            ("cube_workspace_lease_attempted", 3 * 60),
        ]
        .into_iter()
        .enumerate()
        {
            let exec_id = format!("pr_review_{stage}");
            insert_execution(&db, &exec_id, &c.work_item_id, "pr_review", stage, age);
            insert_member(&db, &format!("m_{stage}"), "b-live", &exec_id, attempt as i64 + 1);
        }
        // Held `active` (PendingReview) while its reviewers dispatch.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&c.work_item_id])
            .unwrap();
        let candidates = db.list_blocked_pr_sweep_candidates().unwrap();
        assert!(
            candidates.iter().any(|x| x.work_item_id == c.work_item_id),
            "an active root with a live reviewer is swept"
        );
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("review_reviewer_stalled"));
        let reason = t.review_blocked_reason.unwrap();
        assert!(
            reason.contains("45m") && reason.contains("waiting on cube_workspace_lease"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn an_owed_review_with_no_batch_is_reported_whatever_the_human_gate_says() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "owed-review");
        for human in ["approved", "unknown", "required"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET review_required_state = ?2 WHERE id = ?1",
                    rusqlite::params![c.work_item_id, human],
                )
                .unwrap();
            run_one_pass(&db, publisher.as_ref()).await;
            let reason = task(&db, &c.work_item_id).review_blocked_category;
            // Nothing owes this card a review yet, so only the human gate speaks.
            assert_eq!(
                reason.as_deref(),
                (human == "required").then_some("review_awaiting_approval")
            );
        }
        // The admission path now owes it one (a deferral is on file).
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items (id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('att1', ?1, 'pr_review_admission_deferred', 'open', 't', 'b', '1')",
                [&c.work_item_id],
            )
            .unwrap();
        for human in ["approved", "unknown", "required"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET review_required_state = ?2 WHERE id = ?1",
                    rusqlite::params![c.work_item_id, human],
                )
                .unwrap();
            run_one_pass(&db, publisher.as_ref()).await;
            assert_eq!(
                task(&db, &c.work_item_id).review_blocked_category.as_deref(),
                Some("review_not_admitted"),
                "{human}"
            );
        }
    }

    #[tokio::test]
    async fn an_archived_undelivered_findings_revision_does_not_hide_the_unaddressed_findings() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "archived-successor");
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(c.work_item_id.clone())
                    .description("Address review findings")
                    .created_via("review:test")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        insert_execution(&db, "pr_review_v", &c.work_item_id, "pr_review", "completed", 600);
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_verdicts
                     (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome,
                      revision_task_id, created_at)
                 VALUES ('v1', 'pr_review_v', ?1, 'head-1', 2, 1, 'completed_with_findings', ?2, '1')",
                rusqlite::params![c.work_item_id, revision.id],
            )
            .unwrap();
        // Live successor: the revision owns the findings.
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert!(facts.review.head_verdict.unwrap().has_successor_revision);
        // Archived without delivering: nothing owns them any more.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&revision.id])
            .unwrap();
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert!(!facts.review.head_verdict.unwrap().has_successor_revision);
        run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(
            task(&db, &c.work_item_id).review_blocked_category.as_deref(),
            Some("review_findings_unaddressed")
        );
    }

    #[tokio::test]
    async fn blocked_rule_matches_classify_review_section() {
        // Parity between the pure crate's Blocked rule and the engine's
        // section classifier, over the inputs both read.
        use boss_blocked_pr_diagnosis::{BlockedFacts, RevisionFacts, is_review_blocked};
        use boss_protocol::{ReviewSection, TaskKind, TaskStatus};
        // (status, blocked_reason, ci_required_state, pr_mergeable_state, open revision status)
        type Case = (
            &'static str,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: [Case; 6] = [
            ("in_review", None, Some("success"), Some("mergeable"), None),
            ("in_review", None, Some("fail"), Some("mergeable"), None),
            ("in_review", None, Some("success"), Some("conflicting"), None),
            ("blocked", Some("ci_failure"), Some("fail"), Some("mergeable"), None),
            ("in_review", None, Some("in_progress"), Some("unknown"), Some("blocked")),
            ("in_review", None, Some("in_progress"), Some("unknown"), Some("active")),
        ];
        for (status, reason, ci, mergeable, revision_status) in cases {
            let mut t = boss_protocol::Task::builder()
                .id("t1")
                .product_id("p")
                .kind(TaskKind::Chore)
                .name("n")
                .description("")
                .status(if status == "blocked" {
                    TaskStatus::Blocked
                } else {
                    TaskStatus::InReview
                })
                .created_at("")
                .updated_at("")
                .pr_url("https://github.com/o/r/pull/1")
                .build();
            t.blocked_reason = reason.map(str::to_owned);
            t.ci_required_state = ci.map(str::to_owned);
            t.pr_mergeable_state = mergeable.map(str::to_owned);
            if let Some(rs) = revision_status {
                t.has_in_progress_revision = true;
                t.in_revision_blocked_only = rs == "blocked";
            }
            let engine_blocked = crate::work::classify_review_section(&t) == Some(ReviewSection::Blocked);
            let facts = BlockedFacts {
                status: status.into(),
                blocked_reason: reason.map(str::to_owned),
                ci_required_state: ci.map(str::to_owned),
                pr_mergeable_state: mergeable.map(str::to_owned),
                revisions: revision_status
                    .map(|rs| {
                        vec![RevisionFacts {
                            id: "r".into(),
                            status: rs.into(),
                            ..Default::default()
                        }]
                    })
                    .unwrap_or_default(),
                ..Default::default()
            };
            assert_eq!(
                is_review_blocked(&facts),
                engine_blocked,
                "{status} {reason:?} {ci:?} {mergeable:?} {revision_status:?}"
            );
        }
    }

    fn hold_active(db: &WorkDb, id: &str) {
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [id])
            .unwrap();
    }

    #[tokio::test]
    async fn an_active_root_with_an_admission_hold_and_no_reviewer_gets_a_reason() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "held-admission");
        hold_active(&db, &c.work_item_id);
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items (id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('att-held', ?1, 'pr_review_admission_deferred', 'open', 't', 'b', '1')",
                [&c.work_item_id],
            )
            .unwrap();
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("review_not_admitted"));
        assert!(
            t.review_blocked_reason
                .unwrap()
                .contains("no automated review has been admitted")
        );
    }

    #[tokio::test]
    async fn an_active_root_whose_capped_batch_died_gets_a_reason_without_a_live_reviewer() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "held-reaped");
        hold_active(&db, &c.work_item_id);
        insert_batch(&db, "b-dead", &c.work_item_id, "head-1", "failed", 2);
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(
            t.review_blocked_category.as_deref(),
            Some("review_unreviewed_after_reap")
        );
        assert!(t.review_blocked_reason.unwrap().contains("failed 2 times"));
    }

    #[tokio::test]
    async fn a_stalled_reviewer_is_reported_before_any_pr_head_was_polled() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "no-head");
        hold_active(&db, &c.work_item_id);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = NULL WHERE id = ?1", [&c.work_item_id])
            .unwrap();
        insert_batch(&db, "b-first", &c.work_item_id, "head-1", "collecting", 1);
        insert_execution(&db, "pr_review_first", &c.work_item_id, "pr_review", "claimed", 45 * 60);
        insert_member(&db, "m_first", "b-first", "pr_review_first", 1);
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("review_reviewer_stalled"));
        assert!(t.review_blocked_reason.unwrap().contains("45m"));
    }

    #[tokio::test]
    async fn a_diagnosis_is_dropped_when_the_card_leaves_review_ownership_and_kept_while_it_stalls() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();
        let c = in_review_chore(&db, "leaves-review");
        hold_active(&db, &c.work_item_id);
        insert_batch(&db, "b-live", &c.work_item_id, "head-1", "collecting", 1);
        insert_execution(&db, "pr_review_stuck", &c.work_item_id, "pr_review", "claimed", 45 * 60);
        insert_member(&db, "m_stuck", "b-live", "pr_review_stuck", 1);

        run_one_pass(&db, publisher.as_ref()).await;
        run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(
            task(&db, &c.work_item_id).review_blocked_category.as_deref(),
            Some("review_reviewer_stalled"),
            "a genuinely stalled reviewer keeps its reason across passes"
        );

        // A CI-fix / implementation run resumes the root: no longer held for review.
        insert_execution(&db, "impl_resume", &c.work_item_id, "implementation", "running", 60);
        assert!(
            task(&db, &c.work_item_id).review_blocked_reason.is_none(),
            "the Doing card stops showing the review reason immediately"
        );
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.cleared, 1);
        assert!(db.pr_blocked_diagnosis(&c.work_item_id).unwrap().is_none());
        assert!(
            publisher
                .lifecycle_reasons()
                .await
                .contains(&"blocked_pr_cleared".to_owned())
        );
    }

    #[tokio::test]
    async fn sweep_is_a_noop_when_kill_switch_is_off() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::disabled();
        let c = in_review_chore(&db, "flag-off");
        set_ci_failing(&db, &c.work_item_id);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(c.work_item_id.clone())
                    .description("Fix CI")
                    .created_via("ci-fix:test")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        insert_execution(
            &db,
            "dead_flag_off",
            &revision.id,
            "revision_implementation",
            "failed",
            600,
        );

        let initial_exec_count: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
                [&revision.id],
                |row| row.get(0),
            )
            .unwrap();

        db.upsert_pr_blocked_diagnosis(&c.work_item_id, "ci_fix_revision_dead", "stale diagnosis", "none")
            .unwrap();
        let outcome = run_one_pass(&db, publisher.as_ref()).await;
        assert_eq!(outcome.cleared, 1);
        assert_eq!(outcome.redispatched, 0);
        assert!(task(&db, &c.work_item_id).review_blocked_category.is_none());
        assert!(db.pr_blocked_diagnosis(&c.work_item_id).unwrap().is_none());
        assert!(
            db.list_pr_blocked_remediations(&c.work_item_id, REMEDIATION_CATEGORY_REVISION_REDISPATCH, None, None)
                .unwrap()
                .is_empty()
        );
        let exec_count: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
                [&revision.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            exec_count, initial_exec_count,
            "dead revision must not be re-dispatched while flag is off"
        );
        assert_eq!(publisher.lifecycle_reasons().await, vec!["blocked_pr_cleared"]);
    }

    #[tokio::test]
    async fn skip_review_gate_outcomes_are_loaded_and_diagnosed() {
        let (_dir, db) = open_db();
        let publisher = SweepPublisher::enabled();

        for (name, gate_outcome, expected_category, expected_needle) in [
            ("cycle-cap", "skipped_cycle_cap", "review_gave_up", "cycle limit"),
            ("noop-skip", "skipped_noop", "review_gave_up", "no-op"),
        ] {
            let c = in_review_chore(&db, name);
            let exec_id = format!("pr_review_{name}");
            insert_execution(&db, &exec_id, &c.work_item_id, "pr_review", "completed", 300);
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO pr_review_verdicts
                         (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, created_at)
                     VALUES (?1, ?2, ?3, 'head-1', 0, 0, ?4, '10')",
                    rusqlite::params![format!("v_{name}"), exec_id, c.work_item_id, gate_outcome],
                )
                .unwrap();

            let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
            assert_eq!(
                facts.review.head_verdict.as_ref().map(|v| v.gate_outcome.as_str()),
                Some(gate_outcome)
            );
            run_one_pass(&db, publisher.as_ref()).await;
            let t = task(&db, &c.work_item_id);
            assert_eq!(t.review_blocked_category.as_deref(), Some(expected_category));
            assert!(
                t.review_blocked_reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains(expected_needle),
                "expected {expected_needle:?} in {:?}",
                t.review_blocked_reason
            );
        }

        // `skipped_noop_clean` with GitHub human approval required is diagnosed
        // as awaiting approval (and never falls through to review_not_admitted).
        let c = in_review_chore(&db, "noop-clean");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET review_required_state = 'required' WHERE id = ?1",
                [&c.work_item_id],
            )
            .unwrap();
        insert_execution(
            &db,
            "pr_review_noop_clean",
            &c.work_item_id,
            "pr_review",
            "completed",
            300,
        );
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_verdicts
                     (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, created_at)
                 VALUES ('v_noop_clean', 'pr_review_noop_clean', ?1, 'head-1', 0, 0, 'skipped_noop_clean', '10')",
                [&c.work_item_id],
            )
            .unwrap();
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("review_awaiting_approval"));
    }

    #[tokio::test]
    async fn infra_triage_retries_job_a_then_falls_back_on_failed_retry_b_and_updates_card_facts() {
        use std::sync::Mutex;

        use boss_ci_log_reader::{BuildkiteBuild, BuildkiteJob, CiLogReader, JobOutcome, JobRetry};

        use crate::ci_watch::{on_ci_failure_detected, with_poller_ci_overrides};
        use crate::{
            CiProvider, OpenPrCiStatus, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, RequiredCheckFailure,
        };

        struct FakeInfraReader {
            build: Arc<Mutex<BuildkiteBuild>>,
            retries: Arc<Mutex<Vec<String>>>,
            fetches: Arc<Mutex<(u32, u32)>>,
        }

        #[async_trait]
        impl CiLogReader for FakeInfraReader {
            async fn retrigger(&self, _job_id: &str) -> anyhow::Result<String> {
                panic!("must retry individual jobs")
            }
            fn worker_cli_invocation_hint(&self, _job_id: &str) -> String {
                String::new()
            }
            async fn read_log_tail(&self, _job_id: &str, n_lines: usize) -> anyhow::Result<String> {
                if n_lines == boss_ci_log_reader::transient::LOG_TAIL_LINES {
                    self.fetches.lock().unwrap().1 += 1;
                }
                Ok("fatal: No space left on device (ENOSPC)".to_owned())
            }
            async fn read_log_full(&self, _job_id: &str) -> anyhow::Result<String> {
                self.fetches.lock().unwrap().1 += 1;
                Ok("fatal: No space left on device (ENOSPC)".to_owned())
            }
            async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
                self.fetches.lock().unwrap().0 += 1;
                Ok(Some(self.build.lock().unwrap().clone()))
            }
            async fn retry_job(&self, job_id: &str) -> anyhow::Result<String> {
                self.retries.lock().unwrap().push(job_id.to_owned());
                Ok("https://buildkite.com/org/mono/builds/42#job-b".to_owned())
            }
        }

        let (_dir, db) = open_db();
        let publisher = SweepPublisher::with_flags(true, true);
        let c = in_review_chore(&db, "infra-chain");
        set_ci_failing(&db, &c.work_item_id);

        let build_state = Arc::new(Mutex::new(BuildkiteBuild {
            number: 42,
            state: "failed".into(),
            branch: "feature/infra-chain".into(),
            commit: "head-1".into(),
            web_url: "https://buildkite.com/org/mono/builds/42".into(),
            jobs: vec![
                BuildkiteJob::builder()
                    .id("job-a")
                    .name("checks")
                    .step_key("checks")
                    .agent_name("mac-mini-1")
                    .outcome(JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    })
                    .retry(JobRetry {
                        superseded: false,
                        source_job_id: None,
                    })
                    .build(),
            ],
        }));
        let retries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let build_for_factory = Arc::clone(&build_state);
        let retries_for_factory = Arc::clone(&retries);
        let fetches = Arc::new(Mutex::new((0, 0)));
        let fetches_for_factory = Arc::clone(&fetches);
        let factory: crate::ci_watch::SharedCiLogReaderFactory = Arc::new(move |_provider, _url| {
            Box::new(FakeInfraReader {
                build: Arc::clone(&build_for_factory),
                retries: Arc::clone(&retries_for_factory),
                fetches: Arc::clone(&fetches_for_factory),
            })
        });

        let failures = vec![RequiredCheckFailure {
            name: "buildkite/mono/checks".into(),
            target_url: "https://buildkite.com/org/mono/builds/42#job-a".into(),
            conclusion: "FAILURE".into(),
            provider: CiProvider::Buildkite,
            provider_job_id: Some("job-a".into()),
            job_key: Some("checks".into()),
        }];
        let probe = PrLifecycleProbe::builder()
            .url(c.pr_url.clone())
            .state(PrLifecycleState::Open(OpenPrStatus {
                ci: OpenPrCiStatus::Failing {
                    failures: failures.clone(),
                },
                ..OpenPrStatus::clean()
            }))
            .head_ref_oid("head-1")
            .head_ref_name("feature/infra-chain")
            .labels(Vec::new())
            .review(crate::PrReviewState::Unknown)
            .build();

        // Pass 1: job-a fails transiently -> ci_infra_triage retries job-a once
        // and does not spawn a CI-fix revision.
        let dispatched = with_poller_ci_overrides(
            Some(Arc::clone(&factory)),
            None,
            on_ci_failure_detected(
                &db,
                publisher.as_ref(),
                &FakePrStateChecker::always(PrOpenState::Open),
                &c,
                &probe,
                &failures,
            ),
        )
        .await;
        assert_eq!(
            *fetches.lock().unwrap(),
            (1, 1),
            "fetch the build and classifier log once in the first pass"
        );
        assert!(!dispatched, "pass 1 must be handled by infra retry, not fix dispatch");
        assert_eq!(*retries.lock().unwrap(), vec!["job-a".to_owned()]);
        assert_eq!(db.count_infra_retries_for_head(&c.work_item_id, "head-1").unwrap(), 1);

        // Card facts and sweep diagnosis reflect the active infra retry immediately.
        let (facts, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        let retry_facts = facts.ci.last_transient_retry.expect("active retry facts");
        assert_eq!(retry_facts.outcome, REMEDIATION_OUTCOME_RETRIED);
        assert_eq!(retry_facts.attempt, 1);
        run_one_pass(&db, publisher.as_ref()).await;
        let t = task(&db, &c.work_item_id);
        assert_eq!(t.review_blocked_category.as_deref(), Some("ci_transient_retrying"));
        assert_eq!(t.review_card_summary.as_deref(), Some("CI retrying (1/2)"));

        // Pass 2: retry child job-b also fails transiently. Triage follows
        // job-a -> job-b, enforces the 1-retry bound, records fallback_job_retry_limit,
        // does NOT retry job-b again, and falls through to normal CI-fix dispatch.
        {
            let mut b = build_state.lock().unwrap();
            b.jobs[0].retry.superseded = true;
            b.jobs.push(
                BuildkiteJob::builder()
                    .id("job-b")
                    .name("checks")
                    .step_key("checks")
                    .agent_name("mac-mini-2")
                    .outcome(JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    })
                    .retry(JobRetry {
                        superseded: false,
                        source_job_id: Some("job-a".into()),
                    })
                    .build(),
            );
        }
        let dispatched_pass_2 = with_poller_ci_overrides(
            Some(factory),
            None,
            on_ci_failure_detected(
                &db,
                publisher.as_ref(),
                &FakePrStateChecker::always(PrOpenState::Open),
                &c,
                &probe,
                &failures,
            ),
        )
        .await;
        assert_eq!(
            *fetches.lock().unwrap(),
            (2, 2),
            "fetch the build and classifier log once per pass across the retry lineage"
        );
        assert!(dispatched_pass_2, "pass 2 must fall back to CI-fix dispatch");
        assert_eq!(
            *retries.lock().unwrap(),
            vec!["job-a".to_owned()],
            "job-b must not be retried by a second retrier"
        );
        assert_eq!(
            db.count_infra_retries_for_head(&c.work_item_id, "head-1").unwrap(),
            1,
            "head retry count stays 1 after lineage fallback"
        );
        let row_b = db
            .find_ci_failure_classification_by_job(&c.work_item_id, "head-1", "job-b")
            .unwrap()
            .expect("job-b classification");
        assert_eq!(row_b.decision, "fallback_job_retry_limit");

        let (facts_after, _) = db.blocked_pr_facts(&c.work_item_id).unwrap();
        assert!(
            facts_after.ci.last_transient_retry.is_none(),
            "lineage fallback is not head budget exhaustion"
        );
        run_one_pass(&db, publisher.as_ref()).await;
        assert_ne!(
            task(&db, &c.work_item_id).review_blocked_category.as_deref(),
            Some("ci_transient_exhausted")
        );
    }

    #[tokio::test]
    async fn infra_retry_flag_off_makes_no_buildkite_calls_and_dispatches_fix() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use boss_ci_log_reader::{BuildkiteBuild, CiLogReader};

        use crate::ci_watch::{on_ci_failure_detected, with_poller_ci_overrides};
        use crate::{
            CiProvider, OpenPrCiStatus, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, RequiredCheckFailure,
        };

        struct CountingReader {
            triage_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl CiLogReader for CountingReader {
            async fn retrigger(&self, _job_id: &str) -> anyhow::Result<String> {
                panic!("infra flag off must not retrigger")
            }
            fn worker_cli_invocation_hint(&self, _job_id: &str) -> String {
                String::new()
            }
            async fn read_log_tail(&self, _job_id: &str, _n_lines: usize) -> anyhow::Result<String> {
                Ok("fatal: No space left on device (ENOSPC)".to_owned())
            }
            async fn read_log_full(&self, _job_id: &str) -> anyhow::Result<String> {
                self.triage_calls.fetch_add(1, Ordering::SeqCst);
                Ok("fatal: No space left on device (ENOSPC)".to_owned())
            }
            async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
                self.triage_calls.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }
            async fn retry_job(&self, _job_id: &str) -> anyhow::Result<String> {
                self.triage_calls.fetch_add(1, Ordering::SeqCst);
                Ok(String::new())
            }
        }

        let (_dir, db) = open_db();
        let publisher = SweepPublisher::with_flags(true, false);
        let c = in_review_chore(&db, "infra-flag-off");
        set_ci_failing(&db, &c.work_item_id);
        let triage_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_factory = Arc::clone(&triage_calls);
        let factory: crate::ci_watch::SharedCiLogReaderFactory = Arc::new(move |_provider, _url| {
            Box::new(CountingReader {
                triage_calls: Arc::clone(&calls_for_factory),
            })
        });

        let failures = vec![RequiredCheckFailure {
            name: "buildkite/mono/checks".into(),
            target_url: "https://buildkite.com/org/mono/builds/42#job-a".into(),
            conclusion: "FAILURE".into(),
            provider: CiProvider::Buildkite,
            provider_job_id: Some("job-a".into()),
            job_key: Some("checks".into()),
        }];
        let probe = PrLifecycleProbe::builder()
            .url(c.pr_url.clone())
            .state(PrLifecycleState::Open(OpenPrStatus {
                ci: OpenPrCiStatus::Failing {
                    failures: failures.clone(),
                },
                ..OpenPrStatus::clean()
            }))
            .head_ref_oid("head-1")
            .head_ref_name("feature/infra-flag-off")
            .labels(Vec::new())
            .review(crate::PrReviewState::Unknown)
            .build();

        // Note: pre-spawn log excerpt reader may still call `read_log_tail` once
        // for the CI-fix worker brief, so assert zero retries and zero
        // classifications recorded (and that ci_infra_triage did not intercept).
        let dispatched = with_poller_ci_overrides(
            Some(factory),
            None,
            on_ci_failure_detected(
                &db,
                publisher.as_ref(),
                &FakePrStateChecker::always(PrOpenState::Open),
                &c,
                &probe,
                &failures,
            ),
        )
        .await;
        assert!(dispatched, "flag off must fall straight through to CI-fix dispatch");
        assert_eq!(
            triage_calls.load(Ordering::SeqCst),
            0,
            "flag off must make zero Buildkite build/retry calls"
        );
        assert_eq!(db.count_infra_retries_for_head(&c.work_item_id, "head-1").unwrap(), 0);
        assert!(
            db.list_ci_failure_classifications_for_work_item(&c.work_item_id, 10)
                .unwrap()
                .is_empty(),
            "flag off must record no infra classifications"
        );
    }
}
