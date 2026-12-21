//! A merge-queue eviction for a merge conflict starts conflict remediation on
//! the queue's own evidence, whatever GitHub says about the PR head.

use boss_engine_merge_poller::QueueConflictHandoff;

use super::helpers::*;

/// The probe of a PR GitHub calls `MERGEABLE` with green CI — the state the
/// queue evicts from when the conflict is with a change just ahead of it.
fn mergeable_probe(pr: &str) -> PrLifecycleProbe {
    probe(pr, PrLifecycleState::Open(OpenPrStatus::clean()))
}

async fn evict(
    db: &WorkDb,
    publisher: &RecordingPublisher,
    product: &str,
    chore: &str,
    pr: &str,
) -> QueueConflictHandoff {
    on_queue_conflict_eviction(
        db,
        publisher,
        &open_checker(),
        &candidate(product, chore, pr),
        &mergeable_probe(pr),
        None,
    )
    .await
}

fn conflict_revisions(db: &WorkDb, chore: &str) -> Vec<String> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id FROM tasks
              WHERE kind = 'revision' AND parent_task_id = ?1 AND created_via LIKE 'merge-conflict:%'
              ORDER BY created_at, id",
        )
        .unwrap();
    stmt.query_map([chore], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn attempts(db: &WorkDb, chore: &str) -> Vec<crate::work::ConflictResolution> {
    db.list_conflict_resolutions(None, &[], Some(chore), None).unwrap()
}

#[tokio::test]
async fn an_eviction_on_a_mergeable_pr_spawns_one_conflict_revision() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2082";
    let (product, chore) = make_in_review(&db, "C-queue-evict", pr);
    let publisher = RecordingPublisher::default();

    let handoff = evict(&db, &publisher, &product, &chore, pr).await;
    assert_eq!(handoff, QueueConflictHandoff::RevisionSpawned);

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("the eviction opens a conflict attempt");
    assert_eq!(attempt.status, "pending");
    assert_eq!(
        attempt.event_source,
        crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION
    );
    let revisions = conflict_revisions(&db, &chore);
    assert_eq!(revisions.len(), 1, "exactly one merge-conflict revision");
    assert_eq!(attempt.revision_task_id.as_deref(), Some(revisions[0].as_str()));
    let revision = task(&db, &revisions[0]);
    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.created_via, format!("merge-conflict:{}", attempt.id));
    assert_eq!(revision.description, "Resolve merge conflict against main");

    // The card stays in Review: GitHub does not call this PR conflicting, so
    // it is not blocked on a conflict GitHub would have to clear.
    assert_eq!(chore_status(&db, &chore), (TaskStatus::InReview, None));
}

#[tokio::test]
async fn a_mergeable_probe_does_not_close_the_revision_before_it_has_run() {
    // GitHub reads the head as mergeable from the moment of the eviction, so
    // the very next sweep sees a "clean" PR. That must not be taken as the
    // conflict having gone away.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2083";
    let (product, chore) = make_in_review(&db, "C-queue-evict-clean-sweep", pr);
    let publisher = RecordingPublisher::default();
    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned
    );
    let revision = conflict_revisions(&db, &chore).remove(0);

    for _ in 0..3 {
        let retired = on_resolved(
            &db,
            &publisher,
            None,
            &candidate(&product, &chore, pr),
            &[],
            "MERGEABLE",
            "BLOCKED",
        )
        .await;
        assert!(!retired, "a mergeable head is not evidence the queue conflict is gone");
        assert_eq!(
            retire_moot_conflict_revisions(&db, &candidate(&product, &chore, pr), &[]),
            0
        );
    }

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("the attempt is still open");
    assert_eq!(attempt.status, "pending");
    assert_eq!(task(&db, &revision).status, TaskStatus::Todo);
    assert!(task(&db, &revision).deleted_at.is_none());
}

#[tokio::test]
async fn a_repeat_eviction_adds_nothing_while_the_revision_is_live() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2084";
    let (product, chore) = make_in_review(&db, "C-queue-evict-repeat", pr);
    let publisher = RecordingPublisher::default();

    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned
    );
    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::AlreadyInFlight
    );

    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
    assert_eq!(attempts(&db, &chore).len(), 1);
}

#[tokio::test]
async fn an_eviction_defers_to_a_conflict_revision_github_already_started() {
    // GitHub saw the conflict first and conflict watch is already fixing it:
    // the queue's eviction of the same PR must not mint a competitor.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2085";
    let (product, chore) = make_in_review(&db, "C-queue-evict-existing", pr);
    let publisher = RecordingPublisher::default();
    assert!(
        on_conflict_detected(
            &db,
            &publisher,
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );
    assert_eq!(conflict_revisions(&db, &chore).len(), 1);

    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::AlreadyInFlight
    );

    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
    assert_eq!(attempts(&db, &chore).len(), 1);
}

#[tokio::test]
async fn a_second_eviction_of_the_same_head_gets_a_fresh_revision_once_the_first_rested() {
    // The first rebase found nothing to move (the conflicting change was
    // still queued, not merged), so the head is unchanged when the queue
    // evicts it again. The finished attempt must not block a new one.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2086";
    let (product, chore) = make_in_review(&db, "C-queue-evict-again", pr);
    let publisher = RecordingPublisher::default();
    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned
    );
    let first = conflict_revisions(&db, &chore).remove(0);
    db.update_work_item(
        &first,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    assert!(
        on_resolved(
            &db,
            &publisher,
            None,
            &candidate(&product, &chore, pr),
            &[],
            "MERGEABLE",
            "CLEAN",
        )
        .await,
        "a rested revision lets the clean probe retire the attempt",
    );
    assert!(db.active_conflict_resolution_for_work_item(&chore).unwrap().is_none());

    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned
    );

    let revisions = conflict_revisions(&db, &chore);
    assert_eq!(revisions.len(), 2);
    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("a fresh attempt for the second eviction");
    assert_eq!(attempt.revision_task_id.as_deref(), Some(revisions[1].as_str()));
}

#[tokio::test]
async fn an_eviction_starts_nothing_when_pr_maintenance_is_turned_off() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/2087";
    let (product, chore) = make_in_review(&db, "C-queue-evict-opt-out", pr);
    set_product_auto_pr_maintenance(&db_path, &product, false);
    let publisher = RecordingPublisher::default();

    let handoff = evict(&db, &publisher, &product, &chore, pr).await;

    assert!(
        matches!(handoff, QueueConflictHandoff::NotStarted { .. }),
        "got {handoff:?}"
    );
    assert!(attempts(&db, &chore).is_empty());
    assert!(conflict_revisions(&db, &chore).is_empty());
}

#[tokio::test]
async fn a_sibling_conflict_eviction_names_the_colliding_pr_in_the_revision() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2088";
    let (product, chore) = make_in_review(&db, "C-queue-evict-sibling", pr);
    let publisher = RecordingPublisher::default();

    let handoff = on_queue_conflict_eviction(
        &db,
        &publisher,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &mergeable_probe(pr),
        Some(2080),
    )
    .await;

    assert_eq!(handoff, QueueConflictHandoff::RevisionSpawned);
    let revisions = conflict_revisions(&db, &chore);
    assert_eq!(revisions.len(), 1);
    assert_eq!(
        task(&db, &revisions[0]).description,
        "Resolve merge conflict against main (conflicted with queued PR #2080)",
    );
}

struct FailingPrChecker;

impl crate::work::PrStateChecker for FailingPrChecker {
    fn check(&self, _pr_url: &str) -> anyhow::Result<crate::work::PrOpenState> {
        anyhow::bail!("simulated transient gh error")
    }
}

#[tokio::test]
async fn a_transient_spawn_failure_returns_retryable_and_succeeds_on_retry() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2089";
    let (product, chore) = make_in_review(&db, "C-queue-evict-retryable", pr);
    let publisher = RecordingPublisher::default();

    let first = on_queue_conflict_eviction(
        &db,
        &publisher,
        &FailingPrChecker,
        &candidate(&product, &chore, pr),
        &mergeable_probe(pr),
        None,
    )
    .await;
    assert!(
        matches!(first, QueueConflictHandoff::RetryableFailure { .. }),
        "transient spawn failure must be retryable, got {first:?}",
    );
    assert!(conflict_revisions(&db, &chore).is_empty());

    let second = evict(&db, &publisher, &product, &chore, pr).await;
    assert_eq!(second, QueueConflictHandoff::RevisionSpawned);
    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
}

/// Revisions of `chore` minted by the CI-fix lane.
fn ci_fix_revisions(db: &WorkDb, chore: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks
              WHERE kind = 'revision' AND parent_task_id = ?1 AND created_via LIKE 'ci-fix:%'",
            [chore],
            |row| row.get(0),
        )
        .unwrap()
}

fn ci_remediation_rows(db: &WorkDb, chore: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM ci_remediations WHERE work_item_id = ?1",
            [chore],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn repeated_transient_spawn_failures_do_not_exhaust_the_churn_budget() {
    use crate::work::{TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput};

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2091";
    let (product, chore) = make_in_review(&db, "C-queue-evict-repeat-fail", pr);
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(chore.as_str())
            .pr_url(pr)
            .pr_number(2091)
            .repo("foo/bar")
            .target_branch("main")
            .initial_trunk_state("failed")
            .build(),
    )
    .unwrap()
    .expect("no prior intent");
    let publisher = RecordingPublisher::default();

    for round in 0..4 {
        let handoff = on_queue_conflict_eviction(
            &db,
            &publisher,
            &FailingPrChecker,
            &candidate(&product, &chore, pr),
            &mergeable_probe(pr),
            None,
        )
        .await;
        assert!(
            matches!(handoff, QueueConflictHandoff::RetryableFailure { .. }),
            "round {round}: got {handoff:?}",
        );
        // A retryable answer leaves the eviction owed: the lane writes no
        // dedup sentinel and starts no CI remediation of its own.
        assert_ne!(
            db.get_active_trunk_merge_intent(&chore)
                .unwrap()
                .unwrap()
                .last_trunk_state
                .as_deref(),
            Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
            "round {round}: no sentinel while the failure is retryable",
        );
        assert_eq!(ci_fix_revisions(&db, &chore), 0, "round {round}");
        assert_eq!(ci_remediation_rows(&db, &chore), 0, "round {round}");
        assert!(conflict_revisions(&db, &chore).is_empty(), "round {round}");
    }

    let recovered = evict(&db, &publisher, &product, &chore, pr).await;
    assert_eq!(recovered, QueueConflictHandoff::RevisionSpawned);
    assert_eq!(conflict_revisions(&db, &chore).len(), 1, "exactly one revision");
    assert!(
        !attempts(&db, &chore)
            .iter()
            .any(|a| a.failure_reason.as_deref() == Some(crate::work::CHURN_GUARD_REASON)),
        "no attempt may be stopped by the churn guard",
    );

    // A later sweep of the same eviction adds nothing.
    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::AlreadyInFlight
    );
    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
    assert_eq!(ci_fix_revisions(&db, &chore), 0);
    assert_eq!(ci_remediation_rows(&db, &chore), 0);
}

#[tokio::test]
async fn the_request_resolution_limit_is_not_reported_as_an_hourly_one() {
    use crate::work::{MERGE_REQUEST_LIMIT_REASON, TrunkMergeIntentInsertInput};

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2092";
    let (product, chore) = make_in_review(&db, "C-queue-evict-limit", pr);
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(chore.as_str())
            .pr_url(pr)
            .pr_number(2092)
            .repo("foo/bar")
            .target_branch("main")
            .initial_trunk_state("failed")
            .build(),
    )
    .unwrap()
    .expect("no prior intent");
    db.record_merge_intent(&chore, pr, Some("head-0")).unwrap();
    // Ten resolutions that each moved the head, all for this request.
    for round in 0..10 {
        let attempt = db
            .insert_conflict_resolution(
                crate::work::ConflictResolutionInsertInput::builder()
                    .product_id(&product)
                    .work_item_id(&chore)
                    .pr_url(pr)
                    .pr_number(2092)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger(format!("base-{round}"))
                    .head_sha_before(format!("head-{round}"))
                    .build(),
            )
            .unwrap()
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET status = 'succeeded', head_sha_after = ?2 WHERE id = ?1",
                [attempt.id, format!("head-{}", round + 1)],
            )
            .unwrap();
    }

    let handoff = evict(&db, &RecordingPublisher::default(), &product, &chore, pr).await;

    assert_eq!(
        handoff,
        QueueConflictHandoff::NotStarted {
            reason: "Boss resolved conflicts ten times for this request; request the merge again".to_owned()
        },
    );
    assert!(
        attempts(&db, &chore)
            .iter()
            .any(|a| a.failure_reason.as_deref() == Some(MERGE_REQUEST_LIMIT_REASON)),
    );
}

#[tokio::test]
async fn a_transient_failure_that_never_clears_is_reported_after_a_bounded_number_of_tries() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2094";
    let (product, chore) = make_in_review(&db, "C-queue-evict-transient-cap", pr);
    let publisher = RecordingPublisher::default();
    let cand = candidate(&product, &chore, pr);
    let probe = mergeable_probe(pr);
    let sweep = || on_queue_conflict_eviction(&db, &publisher, &FailingPrChecker, &cand, &probe, None);

    for round in 0..5 {
        let handoff = sweep().await;
        assert!(
            matches!(handoff, QueueConflictHandoff::RetryableFailure { .. }),
            "round {round}: got {handoff:?}",
        );
    }
    let capped = sweep().await;
    assert!(
        matches!(capped, QueueConflictHandoff::NotStarted { .. }),
        "got {capped:?}"
    );
    let rows = attempts(&db, &chore).len();
    assert_eq!(rows, 5, "the capped sweep adds no further ledger row");
    assert!(conflict_revisions(&db, &chore).is_empty());
}

#[tokio::test]
async fn a_durable_gate_refusal_is_reported_once_and_adds_no_rows_on_later_sweeps() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2095";
    let (product, chore) = make_in_review(&db, "C-queue-evict-gate-refusal", pr);
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("done".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let publisher = RecordingPublisher::default();

    let first = evict(&db, &publisher, &product, &chore, pr).await;
    assert!(
        matches!(first, QueueConflictHandoff::NotStarted { .. }),
        "got {first:?}"
    );
    let rows = attempts(&db, &chore);
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0]
            .failure_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(crate::work::REVISION_CREATE_FAILED_REASON)),
        "a gate refusal is stamped durable, got {:?}",
        rows[0].failure_reason,
    );

    for _ in 0..3 {
        let again = evict(&db, &publisher, &product, &chore, pr).await;
        assert!(
            matches!(again, QueueConflictHandoff::NotStarted { .. }),
            "got {again:?}"
        );
    }
    assert_eq!(attempts(&db, &chore).len(), 1, "later sweeps add no ledger rows");
    assert!(conflict_revisions(&db, &chore).is_empty());
}

#[tokio::test]
async fn a_database_error_while_freeing_a_key_holder_is_retried_not_reported_as_durable() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2096";
    let (product, chore) = make_in_review(&db, "C-queue-evict-free-error", pr);
    let publisher = RecordingPublisher::default();
    let probe = mergeable_probe(pr);
    let seeded = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 2096,
            head_branch: probe.head_ref_name.clone().unwrap_or_default(),
            base_branch: probe.base_ref_name.clone().unwrap_or_default(),
            base_sha_at_trigger: probe.base_ref_oid.clone(),
            head_sha_before: probe.head_ref_oid.clone(),
        })
        .unwrap()
        .expect("seed attempt");
    db.mark_conflict_resolution_failed(&seeded.id, "earlier worker failed")
        .unwrap();

    // Writes that free the held key fail until the trigger is dropped.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER inject_release_failure BEFORE UPDATE ON conflict_resolutions
             BEGIN SELECT RAISE(ABORT, 'injected sqlite contention'); END;",
        )
        .unwrap();
    for round in 0..3 {
        let handoff = evict(&db, &publisher, &product, &chore, pr).await;
        assert!(
            matches!(handoff, QueueConflictHandoff::RetryableFailure { .. }),
            "round {round}: a failure to free the key is retryable, got {handoff:?}",
        );
        assert!(conflict_revisions(&db, &chore).is_empty());
    }

    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER inject_release_failure;")
        .unwrap();
    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned
    );
    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
}

#[tokio::test]
async fn a_failed_attempt_holding_the_head_key_is_cleared_for_one_fresh_attempt() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2093";
    let (product, chore) = make_in_review(&db, "C-queue-evict-failed-key", pr);
    let publisher = RecordingPublisher::default();
    let probe = mergeable_probe(pr);
    let seeded = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 2093,
            head_branch: probe.head_ref_name.clone().unwrap_or_default(),
            base_branch: probe.base_ref_name.clone().unwrap_or_default(),
            base_sha_at_trigger: probe.base_ref_oid.clone(),
            head_sha_before: probe.head_ref_oid.clone(),
        })
        .unwrap()
        .expect("seed attempt");
    db.mark_conflict_resolution_failed(&seeded.id, "earlier worker failed")
        .unwrap();

    let handoff = evict(&db, &publisher, &product, &chore, pr).await;
    assert_eq!(handoff, QueueConflictHandoff::RevisionSpawned);
    assert_eq!(conflict_revisions(&db, &chore).len(), 1);
}

struct CleanSweepProbe {
    probe: PrLifecycleProbe,
}

#[async_trait::async_trait]
impl crate::merge_poller::MergeProbe for CleanSweepProbe {
    async fn probe(&self, _pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(self.probe.clone())
    }
}

/// End-to-end loop: queue eviction -> real conflict lane mints revision ->
/// clean merge-poller sweep while revision is still todo keeps attempt open ->
/// revision rests in `in_review` -> one real merge-poller sweep retires the
/// attempt as `succeeded` (not stale/moot) and moves the trunk intent to
/// `awaiting_resubmit`.
#[tokio::test]
async fn a_rested_queue_evicted_revision_is_retired_and_requeues_the_pr_on_a_clean_sweep() {
    use crate::merge_poller::run_one_pass;
    use crate::merge_poller_adapters::CoreSweepHost;
    use crate::work::{
        TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput,
    };

    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2090";
    let (product, chore) = make_in_review(&db, "C-queue-evict-e2e-requeue", pr);
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(chore.as_str())
            .pr_url(pr)
            .pr_number(2090)
            .repo("foo/bar")
            .target_branch("main")
            .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("parent has no prior intent");
    let publisher = RecordingPublisher::default();

    assert_eq!(
        evict(&db, &publisher, &product, &chore, pr).await,
        QueueConflictHandoff::RevisionSpawned,
    );
    let revision = conflict_revisions(&db, &chore).remove(0);
    let attempt_id = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("eviction opens an active attempt")
        .id;

    let clean_probe = CleanSweepProbe {
        probe: mergeable_probe(pr),
    };
    let host = CoreSweepHost::with_remediation(None);

    // Sweep while the revision is still `todo`: must NOT retire the attempt or
    // close the revision as moot, and must keep the intent superseded.
    run_one_pass(&db, &clean_probe, &publisher, None, None, Some(&host)).await;
    assert_eq!(
        db.get_conflict_resolution(&attempt_id).unwrap().unwrap().status,
        "pending",
        "a clean probe before the revision rests must leave the attempt pending",
    );
    assert_eq!(task(&db, &revision).status, TaskStatus::Todo);
    assert!(task(&db, &revision).deleted_at.is_none());
    assert_eq!(
        db.get_active_trunk_merge_intent(&chore)
            .unwrap()
            .unwrap()
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );

    // Revision finishes and rests in `in_review`.
    db.update_work_item(
        &revision,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // One real merge-poller sweep now retires the attempt as `succeeded` and
    // releases the trunk merge intent to `awaiting_resubmit`.
    run_one_pass(&db, &clean_probe, &publisher, None, None, Some(&host)).await;
    assert_eq!(
        db.get_conflict_resolution(&attempt_id).unwrap().unwrap().status,
        "succeeded",
        "the rested revision must retire the attempt as succeeded, not stale/abandoned",
    );
    assert_eq!(
        db.get_active_trunk_merge_intent(&chore)
            .unwrap()
            .expect("intent remains active for resubmission")
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_AWAITING_RESUBMIT),
        "the PR's trunk intent must advance to awaiting_resubmit",
    );
}
