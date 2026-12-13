use super::*;
use crate::merge_when_ready::{DirectMergeSuccess, WaitingForBranchUpdate};
use crate::work::{CiRemediationInsertInput, PrPollStateInput, WorkItemPatch};
use boss_execution_contracts::NoopExecutionPublisher;
use boss_observation_contracts::{OpenPrCiStatus, OpenPrStatus};
use std::sync::Mutex;

#[derive(Default)]
struct Executor {
    updates: Mutex<Vec<String>>,
    merges: Mutex<Vec<String>>,
    conflict: bool,
    behind: bool,
}

#[async_trait::async_trait]
impl DirectMergeExecutor for Executor {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("must pin head")
    }
    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let head = head.unwrap().to_owned();
        if self.behind {
            return Err(WaitingForBranchUpdate { head_sha: head }.into());
        }
        self.merges.lock().unwrap().push(head.clone());
        Ok(DirectMergeSuccess { head_sha: head })
    }
    async fn disarm(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn update_branch(&self, _: &str, head: &str) -> Result<String> {
        self.updates.lock().unwrap().push(head.into());
        if self.conflict {
            return Err(MergeFailure::Conflict.into());
        }
        Ok(format!("{head}-updated"))
    }
}

fn fixture() -> (tempfile::TempDir, WorkDb, PendingMergeCheck, PrLifecycleProbe) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Branch updates");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id,
        pr_url: "https://github.com/example/repo/pull/42".into(),
    };
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(candidate.pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_waiting_merge_intent(&task.id, &candidate.pr_url, "head")
        .unwrap();
    let probe = PrLifecycleProbe::builder()
        .url(&candidate.pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .head_ref_oid("head")
        .base_ref_name("release")
        .labels(vec![])
        .review(PrReviewState::Unknown)
        .raw_merge_state_status("BEHIND")
        .build();
    (dir, db, candidate, probe)
}

#[tokio::test]
async fn behind_updates_once_waits_for_new_ci_then_merges() {
    let (_dir, db, candidate, mut probe) = fixture();
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(*executor.updates.lock().unwrap(), ["head"]);
    // A repeated cached probe cannot invalidate approval or issue a second update.
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    probe.head_ref_oid = Some("head-updated".into());
    probe.raw_merge_state_status = "BLOCKED".into();
    probe.state = PrLifecycleState::Open(OpenPrStatus {
        mergeability: OpenPrMergeability::Clean,
        ci: OpenPrCiStatus::InFlight,
    });
    assert!(!reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    crate::merge_when_ready::resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    assert!(executor.merges.lock().unwrap().is_empty());
    probe.state = PrLifecycleState::Open(OpenPrStatus::clean());
    probe.raw_merge_state_status = "CLEAN".into();
    crate::merge_when_ready::resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    assert_eq!(*executor.merges.lock().unwrap(), ["head-updated"]);
    db.retire_github_merge_intent(&candidate.work_item_id, &candidate.pr_url, "merged")
        .unwrap();
    assert!(!reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(*executor.updates.lock().unwrap(), ["head"]);
}

#[tokio::test]
async fn armed_auto_merge_also_updates_and_keeps_submission() {
    let (_dir, db, candidate, probe) = fixture();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&candidate.work_item_id)
            .pr_url(&candidate.pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(*executor.updates.lock().unwrap(), ["head"]);
    assert!(
        db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn conflict_observation_and_update_race_use_existing_resolution() {
    for observed in [true, false] {
        let (_dir, db, candidate, mut probe) = fixture();
        if observed {
            probe.state = PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Conflict,
                ci: OpenPrCiStatus::Clean,
            });
        }
        let executor = Executor {
            conflict: true,
            ..Default::default()
        };
        assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
        assert!(
            db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
        );
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_some()
        );
        assert_eq!(executor.updates.lock().unwrap().is_empty(), observed);
    }
}

#[tokio::test]
async fn moving_base_is_bounded_across_restart() {
    let (dir, mut db, candidate, mut probe) = fixture();
    let executor = Executor::default();
    for _ in 0..3 {
        assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
        probe.head_ref_oid = Some(format!("{}-updated", probe.head_ref_oid.unwrap()));
        drop(db);
        db = WorkDb::open(dir.path().join("state.db")).unwrap();
    }
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(executor.updates.lock().unwrap().len(), 3);
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn disabled_flag_and_no_merge_request_never_update() {
    let (_dir, db, candidate, probe) = fixture();
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, false).await);
    assert!(executor.updates.lock().unwrap().is_empty());
    assert!(!reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
}

#[tokio::test]
async fn reserved_head_cannot_be_reissued_after_restart() {
    let (dir, db, candidate, probe) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(
        db.reserve_merge_branch_update(&intent.id, "head", "Updating branch with release")
            .unwrap()
    );
    assert!(!db.reserve_merge_branch_update(&intent.id, "head", "duplicate").unwrap());
    drop(db);
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert!(executor.updates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn changed_authored_head_and_queue_membership_never_update() {
    for queued in [false, true] {
        let (_dir, db, candidate, mut probe) = fixture();
        probe.in_merge_queue = queued;
        probe.head_ref_oid = Some("authored-change".into());
        let executor = Executor::default();
        reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await;
        assert!(executor.updates.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn interrupted_update_expires_and_surfaces_attention() {
    let (dir, db, candidate, probe) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    db.reserve_merge_branch_update(&intent.id, "head", "Updating branch")
        .unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("state.db")).unwrap();
    conn.execute("UPDATE merge_branch_updates SET started_at = unixepoch() - 301", [])
        .unwrap();
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert!(executor.updates.lock().unwrap().is_empty());
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
    let reason: String = conn
        .query_row("SELECT reason FROM merge_intents WHERE id = ?1", [&intent.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(reason, "branch_update_stopped");
}

#[tokio::test]
async fn authorized_repair_keeps_the_original_update_limit() {
    let (_dir, db, candidate, mut probe) = fixture();
    let executor = Executor::default();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    // The existing repair gate approved a repaired head while the base moved again.
    db.wait_for_merge_branch_update(&intent.id, "reviewed-repair").unwrap();
    probe.head_ref_oid = Some("reviewed-repair".into());
    for _ in 0..2 {
        assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
        probe.head_ref_oid = Some(format!("{}-updated", probe.head_ref_oid.unwrap()));
    }
    assert_eq!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap()
            .id,
        intent.id
    );
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(
        *executor.updates.lock().unwrap(),
        ["head", "reviewed-repair", "reviewed-repair-updated"]
    );
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
}

struct EquivalentReview;
#[async_trait::async_trait]
impl boss_engine_merge_intent_review::RepairReview for EquivalentReview {
    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "Same behavior".into(),
        ))
    }
}

fn observe_head(db: &WorkDb, work_item_id: &str, head: &str) {
    db.update_task_pr_poll_state(
        work_item_id,
        PrPollStateInput {
            caller: "merge_branch_update_test",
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
async fn rearmed_repaired_head_updates_when_behind() {
    let (_dir, db, candidate, mut probe) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    db.record_merge_intent_rearm(&intent.id, "reviewed-repair").unwrap();
    probe.head_ref_oid = Some("reviewed-repair".into());
    let executor = Executor::default();
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(*executor.updates.lock().unwrap(), ["reviewed-repair"]);
    let standing = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(standing.id, intent.id);
    assert_eq!(standing.reason.as_deref(), Some("branch_update_ci"));
}

#[tokio::test]
async fn completed_repair_receipt_settles_then_updates_when_behind() {
    let (_dir, db, candidate, mut probe) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2 WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();
    let attempt = db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&candidate.product_id)
                .work_item_id(&candidate.work_item_id)
                .pr_url(&candidate.pr_url)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("head")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    db.mark_ci_remediation_succeeded(&attempt.id, Some("reviewed-repair"))
        .unwrap();
    observe_head(&db, &candidate.work_item_id, "reviewed-repair");
    probe.head_ref_oid = Some("reviewed-repair".into());
    let executor = Executor {
        behind: true,
        ..Default::default()
    };
    assert!(
        !reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await,
        "an accounted-for repaired head must not end the request"
    );
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    crate::merge_when_ready::resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    crate::merge_intent::settle_after_clean_probe(
        &db,
        &NoopExecutionPublisher,
        &candidate,
        &executor,
        &EquivalentReview,
    )
    .await;
    let waiting = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(waiting.id, intent.id);
    assert_eq!(waiting.reason.as_deref(), Some("waiting_for_branch_update"));
    assert_eq!(waiting.decided_head_sha.as_deref(), Some("reviewed-repair"));
    assert!(executor.updates.lock().unwrap().is_empty());
    assert!(reconcile(&db, &NoopExecutionPublisher, &candidate, &probe, &executor, true).await);
    assert_eq!(*executor.updates.lock().unwrap(), ["reviewed-repair"]);
}
