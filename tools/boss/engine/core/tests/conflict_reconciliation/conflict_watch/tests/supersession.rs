use super::helpers::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db_fixtures::WorkDbFixtures;

#[tokio::test]
async fn stale_head_sha_supersedes_pending_crz() {
    // Regression test for a pending attempt whose revision is dead after
    // the PR head moved.
    //
    // Scenario: a crz is spawned for head SHA A.  The revision pushes a
    // commit (head moves to B) but doesn't resolve the conflict; then
    // the exec is abandoned by the orphan sweep (NudgeBreakerParked was
    // never the stop outcome), leaving the crz `pending` with
    // `revision_task_id` set and `head_sha_before = A`.
    //
    // On the next sweep the probe reports head SHA B.  conflict_watch
    // must detect the mismatch, abandon the stale crz, and spawn a
    // fresh resolution against B rather than returning false (no-op).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/40";
    let (product, chore) = make_in_review(&db, "C-stale-sha", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // First detection: probe reports head SHA "head-A".  crz spawned, revision
    // created, parent stays in_review.
    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-A"),
    )
    .await;
    assert!(first, "first detection must return true");

    let original_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("crz must exist after first detection");
    assert_eq!(original_crz.head_sha_before.as_deref(), Some("head-A"));
    let original_id = original_crz.id.clone();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1",
            rusqlite::params![original_crz.revision_task_id],
        )
        .unwrap();

    // Simulate: revision pushed (head moves to "head-B"), exec abandoned.
    // We leave the crz as `pending` with `revision_task_id` set (the orphan
    // sweep does not call finalize_conflict_resolution_attempt).

    // Second sweep: probe reports head SHA "head-B" (head moved).
    // This must abandon the stale crz and spawn a fresh one.
    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-B"),
    )
    .await;
    assert!(second, "second probe with new head SHA must re-detect (return true)");

    // Same base SHA (both probes use the default "abc123"): the stale crz
    // is abandoned (base_sha_at_trigger nullified) and a fresh row is
    // inserted with the current head SHA.  Two rows in total:
    // one abandoned (the original) and one pending (the fresh one).
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all.len(), 2, "stale crz abandoned, fresh crz created");
    let abandoned = all
        .iter()
        .find(|r| r.id == original_id)
        .expect("original crz must still exist");
    assert_eq!(abandoned.status, "abandoned", "original crz must be abandoned");
    assert_eq!(abandoned.failure_reason.as_deref(), Some("superseded_stale_head"));
    let fresh = all.iter().find(|r| r.id != original_id).expect("fresh crz must exist");
    assert_eq!(fresh.status, "pending", "fresh crz must be pending");
    assert_eq!(
        fresh.head_sha_before.as_deref(),
        Some("head-B"),
        "fresh crz carries the current head SHA"
    );
    assert!(
        fresh.revision_task_id.is_some(),
        "fresh revision must be stamped on the new crz"
    );

    // Parent stays in_review (fresh revision spawned).
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none());
}

#[tokio::test]
async fn terminal_revision_supersedes_pending_crz_even_without_head_move() {
    // Regression test for the terminal-revision case.
    //
    // Scenario: a crz is spawned for head SHA A.  The revision completes
    // (task moves to in_review) but the execution was abandoned before
    // NudgeBreakerParked fired, so finalize_conflict_resolution_attempt
    // was never called and the crz stays `pending` with `revision_task_id`
    // set.  The head SHA did NOT change.
    //
    // On the next sweep, conflict_watch must detect that the linked
    // revision task is terminal, abandon the stale crz ("revision_terminal"),
    // and spawn a fresh resolution.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/41";
    let (product, chore) = make_in_review(&db, "C-stale-terminal", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // First detection: crz spawned, revision created.
    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(first, "first detection must return true");

    let original_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("crz must exist after first detection");
    let original_id = original_crz.id.clone();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1",
            rusqlite::params![original_crz.revision_task_id],
        )
        .unwrap();
    let revision_id = original_crz.revision_task_id.clone().expect("revision must be spawned");

    // Simulate: revision task completed (e.g. moved to in_review) but the
    // crz was never finalised (exec abandoned outside NudgeBreakerParked).
    db.update_work_item(
        &revision_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Second sweep: same head SHA — but revision is terminal.
    // Must abandon stale crz and spawn fresh resolution.
    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        second,
        "second probe with terminal revision must re-detect (return true)"
    );

    // Same base SHA, terminal revision (head didn't move): the stale crz is
    // abandoned (base_sha_at_trigger nullified) and a fresh row inserted.
    // Two rows total: one abandoned (original) and one pending (fresh).
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all.len(), 2, "stale crz abandoned, fresh crz created");
    let abandoned = all
        .iter()
        .find(|r| r.id == original_id)
        .expect("original crz must still exist");
    assert_eq!(abandoned.status, "abandoned", "original crz must be abandoned");
    assert_eq!(abandoned.failure_reason.as_deref(), Some("superseded_stale_head"));
    let fresh = all.iter().find(|r| r.id != original_id).expect("fresh crz must exist");
    assert_eq!(fresh.status, "pending", "fresh crz must be pending");
    assert!(
        fresh.revision_task_id.is_some(),
        "fresh revision must be stamped on the new crz"
    );
    // revision_task_id must be different from the original stale revision.
    assert_ne!(
        fresh.revision_task_id.as_deref(),
        Some(revision_id.as_str()),
        "fresh revision must be a new task, not the old stale one",
    );

    // Parent stays in_review (fresh revision spawned).
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none());
}

#[tokio::test]
async fn stale_head_sha_and_base_advance_supersedes_pending_crz() {
    // Regression test for a pending attempt with a dead revision after
    // both head and base moved (crz pending for hours).
    //
    // Scenario: a crz is spawned for head SHA "head-A" / base SHA "base-1".
    // Over the next ~11 h main advances to "base-2" AND the PR author pushes
    // a new commit ("head-B") without resolving the conflict.  The exec is
    // abandoned by the orphan sweep, leaving the crz `pending` with
    // `revision_task_id` set.
    //
    // On the next sweep the probe reports head="head-B", base="base-2".
    // conflict_watch must:
    //   1. Detect that both head AND base moved.
    //   2. Abandon the stale crz (NOT leave it dangling as `pending`).
    //   3. Spawn a fresh crz+revision against the current (head-B, base-2).
    //   4. Exactly one active crz remaining; the stale row is terminal.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/43";
    let (product, chore) = make_in_review(&db, "C-base-advance", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // First detection: probe reports head="head-A", base="base-1".
    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head_and_base(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            "head-A",
            "base-1",
        ),
    )
    .await;
    assert!(first, "first detection must return true");

    let original_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("crz must exist after first detection");
    assert_eq!(original_crz.head_sha_before.as_deref(), Some("head-A"));
    assert_eq!(original_crz.base_sha_at_trigger.as_deref(), Some("base-1"));
    let original_id = original_crz.id.clone();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1",
            rusqlite::params![original_crz.revision_task_id],
        )
        .unwrap();

    // Simulate: revision pushed (head moves to "head-B"), exec abandoned;
    // meanwhile main advanced to "base-2".  The crz stays `pending` with
    // `revision_task_id` set — finalize_conflict_resolution_attempt was
    // never called by the orphan sweep.

    // Second sweep: both head AND base moved.
    // Must abandon the stale crz and spawn a fresh one.
    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head_and_base(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            "head-B",
            "base-2",
        ),
    )
    .await;
    assert!(
        second,
        "second probe with new head+base SHA must re-detect (return true)"
    );

    // Stale row abandoned; fresh row inserted with the new (work_item_id, base-2) key.
    // Exactly two rows: one terminal (the old one) and one pending (the new one).
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(
        all.len(),
        2,
        "stale crz abandoned, fresh crz inserted with new base SHA"
    );

    let abandoned = all
        .iter()
        .find(|r| r.id == original_id)
        .expect("original crz must still exist");
    assert_eq!(
        abandoned.status, "abandoned",
        "original crz must be abandoned, not left pending"
    );
    assert_eq!(abandoned.failure_reason.as_deref(), Some("superseded_stale_head"));
    // base_sha_at_trigger is untouched on a base-changed abandon (the row is
    // purely terminal; its key slot is not reused).
    assert_eq!(abandoned.base_sha_at_trigger.as_deref(), Some("base-1"));

    let fresh = all.iter().find(|r| r.id != original_id).expect("fresh crz must exist");
    assert_eq!(fresh.status, "pending", "fresh crz must be pending");
    assert_eq!(
        fresh.base_sha_at_trigger.as_deref(),
        Some("base-2"),
        "fresh crz uses the new base SHA"
    );
    assert_eq!(
        fresh.head_sha_before.as_deref(),
        Some("head-B"),
        "fresh crz uses the new head SHA"
    );
    assert!(fresh.revision_task_id.is_some(), "fresh revision must be spawned");

    // Parent stays in_review (fresh revision in flight).
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none());
}

#[tokio::test]
async fn stale_head_sha_supersede_tombstones_the_superseded_revision() {
    // Mode A regression ("merge-conflict/CI-fix rows should be tombstoned
    // automatically once their underlying PR merges" — the supersession
    // half): before this fix, superseding a stale crz abandoned the
    // *attempt* row but never touched the revision task it had spawned,
    // so every re-detection cycle on a still-conflicting PR left another
    // open revision behind (observed: 17 open rows piled up on a single
    // PR). Only the fresh attempt's revision should survive.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/44";
    let (product, chore) = make_in_review(&db, "C-supersede-tombstone", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-A"),
    )
    .await;
    assert!(first, "first detection must return true");

    let original_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("crz must exist after first detection");
    let original_revision_id = original_crz.revision_task_id.clone().expect("revision must be spawned");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1",
            rusqlite::params![original_revision_id],
        )
        .unwrap();

    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-B"),
    )
    .await;
    assert!(second, "second probe with new head SHA must re-detect (return true)");

    let old_revision = task(&db, &original_revision_id);
    assert_eq!(
        old_revision.status,
        TaskStatus::Archived,
        "the superseded revision must be archived, not left open"
    );
    assert!(
        old_revision.deleted_at.is_some(),
        "the superseded revision must be tombstoned so it disappears from the board"
    );

    // Exactly one live (non-tombstoned) revision remains for this chore.
    let fresh_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("fresh crz must exist");
    let fresh_revision_id = fresh_crz
        .revision_task_id
        .clone()
        .expect("fresh revision must be spawned");
    assert_ne!(
        fresh_revision_id, original_revision_id,
        "the fresh crz must own a new revision, not the superseded one"
    );
    let fresh_revision = task(&db, &fresh_revision_id);
    assert!(
        fresh_revision.deleted_at.is_none(),
        "the fresh revision must survive untouched"
    );
}

#[tokio::test]
async fn stale_head_sha_supersede_leaves_a_live_worker_alone() {
    // Head movement while the worker is running must neither supersede its
    // attempt nor spawn a competing resolution.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/45";
    let (product, chore) = make_in_review(&db, "C-supersede-live-worker", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-A"),
    )
    .await;
    assert!(first, "first detection must return true");

    let original_crz = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("crz must exist after first detection");
    let original_revision_id = original_crz.revision_task_id.clone().expect("revision must be spawned");

    // Simulate a genuinely live worker still driving the original revision.
    // A raw connection to the same file (not `db.connect()`'s internal
    // Mutex) so there is no guard to hold across the `.await` below.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO work_executions
             (id, work_item_id, kind, status, repo_remote_url, cube_lease_id,
              cube_workspace_id, workspace_path, priority, prefer_is_soft,
              created_at, started_at)
         VALUES (?1, ?2, 'revision_implementation', 'running',
                 'git@github.com:foo/bar.git', 'lease-live',
                 'ws-live', '/tmp/ws', 0, 0,
                 '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z')",
        rusqlite::params![crate::work::next_id("exec"), original_revision_id],
    )
    .unwrap();
    drop(conn);

    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-B"),
    )
    .await;
    assert!(!second, "head movement must not replace a live worker");
    assert_eq!(
        db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap().id,
        original_crz.id,
        "the original attempt must remain active"
    );
    assert_eq!(
        db.list_conflict_resolutions(None, &[], Some(&chore), None)
            .unwrap()
            .len(),
        1,
        "no competing attempt may be created"
    );

    let old_revision = task(&db, &original_revision_id);
    assert_ne!(
        old_revision.status,
        TaskStatus::Archived,
        "a revision with a live worker must not be tombstoned out from under it"
    );
    assert!(
        old_revision.deleted_at.is_none(),
        "a revision with a live worker must not be tombstoned"
    );
}

#[tokio::test]
async fn live_revision_same_head_sha_remains_no_op() {
    // Idempotency guard: if the crz's head SHA matches the current probe
    // and the revision task is still live, the pre-flight must NOT supersede.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/42";
    let (product, chore) = make_in_review(&db, "C-noop-live", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // First detection: crz + revision spawned.
    let first = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(first);

    // Second probe: same head SHA ("head456"), revision still live (todo/active).
    let second = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(!second, "same head + live revision must remain a no-op (false)");

    // Only the original crz exists — no supersede.
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(
        all.len(),
        1,
        "no second crz must be created when revision is still live"
    );
    assert_eq!(all[0].status, "pending");
}

fn seed_pending_attempt_with_revision(
    db: &WorkDb,
    product: &str,
    chore: &str,
    pr: &str,
    head: &str,
) -> (String, String) {
    let attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.to_owned(),
            work_item_id: chore.to_owned(),
            pr_url: pr.into(),
            pr_number: 46,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("abc123".into()),
            head_sha_before: Some(head.into()),
        })
        .unwrap()
        .expect("pending attempt");
    let revision = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(chore.to_owned())
                .description("Resolve merge conflict against main")
                .created_via(format!("merge-conflict:{}", attempt.id))
                .build(),
            &open_checker(),
        )
        .unwrap();
    db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    (attempt.id, revision.id)
}

#[tokio::test]
async fn blocked_revision_with_completed_execution_does_not_wedge_pending_attempt() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/46";
    let (product, chore) = make_in_review(&db, "C-blocked-completed-rev", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let (original_id, revision_id) = seed_pending_attempt_with_revision(&db, &product, &chore, pr, "head-A");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_gave_up' WHERE id = ?1",
            rusqlite::params![revision_id],
        )
        .unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO work_executions
             (id, work_item_id, kind, status, repo_remote_url, cube_lease_id,
              cube_workspace_id, workspace_path, priority, prefer_is_soft,
              created_at, started_at, finished_at)
         VALUES (?1, ?2, 'revision_implementation', 'completed',
                 'git@github.com:foo/bar.git', NULL, NULL, NULL, 0, 0,
                 '1', '2', '3')",
        rusqlite::params![crate::work::next_id("exec"), revision_id],
    )
    .unwrap();
    drop(conn);

    let recovered = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-A"),
    )
    .await;
    assert!(
        recovered,
        "a blocked revision whose execution already completed must not suppress a still-conflicting PR"
    );
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all.len(), 2, "stale attempt superseded, fresh attempt inserted");
    let abandoned = all.iter().find(|r| r.id == original_id).expect("original kept");
    assert_eq!(abandoned.status, "abandoned");
    let fresh = all.iter().find(|r| r.id != original_id).expect("fresh attempt");
    assert_eq!(fresh.status, "pending");
    assert_ne!(fresh.revision_task_id.as_deref(), Some(revision_id.as_str()));
}

#[tokio::test]
async fn stale_undispatched_revision_does_not_wedge_pending_attempt() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/47";
    let (product, chore) = make_in_review(&db, "C-stale-undispatched-rev", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let (original_id, revision_id) = seed_pending_attempt_with_revision(&db, &product, &chore, pr, "head-A");
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            rusqlite::params![revision_id],
        )
        .unwrap();
    rewind_task_created_at(&db_path, &revision_id, 31 * 60);

    let recovered = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-A"),
    )
    .await;
    assert!(
        recovered,
        "an undispatched revision past the grace window must not suppress conflict handling"
    );
    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all.len(), 2, "stale undispatched revision superseded");
    let abandoned = all.iter().find(|r| r.id == original_id).expect("original kept");
    assert_eq!(abandoned.status, "abandoned");
    let fresh = all.iter().find(|r| r.id != original_id).expect("fresh attempt");
    assert_eq!(fresh.status, "pending");
    assert!(fresh.revision_task_id.is_some());
}

fn mismatch_evidence() -> boss_protocol::ArchitecturalMismatchEvidence {
    boss_protocol::ArchitecturalMismatchEvidence {
        basis: boss_protocol::MismatchBasis::SubsystemDeleted,
        conflicting_commits: "all six commits of the PR".into(),
        main_changes: "the review-queue subsystem was deleted outright".into(),
        attempted_port: "mapped every touched symbol onto main and found no queue to extend".into(),
        contradiction: "Main deleted the review queue entirely, so the PR's new queue priority has nowhere to live."
            .into(),
        recommendation: "Rewrite the priority around the dispatcher.".into(),
    }
}

/// Raise an architectural-mismatch question on `revision_id` and dismiss it.
/// Leaves the revision `blocked: question_dismissed` with every execution
/// terminal, which is the shape that used to look dead to the poller.
fn raise_and_dismiss_mismatch(db: &WorkDb, attempt_id: &str, revision_id: &str) {
    let execution_id = db
        .list_executions(Some(revision_id))
        .unwrap()
        .into_iter()
        .next()
        .expect("create_revision mints an execution")
        .id;
    db.start_execution_run(&execution_id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    db.record_conflict_architectural_mismatch(attempt_id, Some(&mismatch_evidence()))
        .unwrap()
        .expect("live attempt");
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Architectural mismatch".into(),
        question: None,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: revision_id,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: "declare-blocked",
    })
    .unwrap()
    .unwrap();
    let question = db
        .execution_operator_question(&execution_id)
        .unwrap()
        .expect("the engine asks on the worker's behalf");
    db.record_worker_awaiting_operator_answer(&execution_id, "worker declared blocked", &question)
        .unwrap()
        .expect("live execution parks the revision");
    db.dismiss_operator_question_from(revision_id, None, Some("not now"), "human", None)
        .unwrap();
}

#[tokio::test]
async fn dismissing_a_mismatch_question_does_not_supersede_the_attempt() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/48";
    let (product, chore) = make_in_review(&db, "C-dismissed-mismatch", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );
    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("detection stamps a pending attempt");
    let original_id = attempt.id.clone();
    let revision_id = attempt.revision_task_id.clone().expect("detection stamps a revision");
    raise_and_dismiss_mismatch(&db, &original_id, &revision_id);
    assert!(
        db.is_conflict_revision_running_or_queued(&revision_id).unwrap(),
        "a dismissed mismatch hold keeps the revision as the live fix vehicle"
    );

    let again = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        !again,
        "the poller must leave the dismissed-mismatch attempt in place, not mint a replacement"
    );

    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(all.len(), 1, "no replacement attempt: {all:?}");
    assert_eq!(all[0].id, original_id);
    assert_eq!(all[0].status, "pending");
    assert_eq!(all[0].revision_task_id.as_deref(), Some(revision_id.as_str()));
    let revision = task(&db, &revision_id);
    assert_eq!(revision.status, TaskStatus::Blocked);
    assert_eq!(revision.blocked_reason.as_deref(), Some("question_dismissed"));
}

/// Simulate a conflict-resolution worker running, resolving conflicts locally
/// (`preserved/<exec>`), optionally observing a driver-parsed shell tool
/// response, and declaring itself `blocked` via `run_done --outcome blocked`.
fn finish_conflict_worker_declared_blocked(
    db: &WorkDb,
    route_to_coordinator: bool,
    revision_id: &str,
    workspace_id: &str,
    tool_observation: Option<(&str, serde_json::Value)>,
    preserved_commit_id: &str,
    summary: &str,
) -> String {
    let execution = db
        .list_executions(Some(revision_id))
        .unwrap()
        .into_iter()
        .next()
        .expect("create_revision mints an execution");
    let execution_id = execution.id.clone();
    db.start_execution_run(
        &execution_id,
        "worker-1",
        "mono",
        &format!("lease-{execution_id}"),
        workspace_id,
        "/tmp/ws",
    )
    .unwrap();
    if let Some((command, tool_response)) = tool_observation {
        let driver = boss_engine_driver::DriverRegistry::shared()
            .get("claude")
            .expect("claude driver registered");
        if let Some(outcome) =
            driver.command_outcome_feed("Bash", &serde_json::json!({"command": command}), &tool_response)
        {
            assert!(
                db.observe_command_outcome(&execution_id, &outcome.command, outcome.exit_code)
                    .unwrap()
            );
        }
    }
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: summary.to_owned(),
        question: None,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: revision_id,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: &format!("declare-blocked-{execution_id}"),
    })
    .unwrap()
    .unwrap();
    db.record_worker_failure_with_gatekeeper(
        &execution_id,
        &format!(
            "Execution `{execution_id}` failed: worker declared it could not complete. \
             The submitted explanation is recorded on the task. This attempt will not be retried automatically."
        ),
        boss_protocol::WorkerFailureBasis::DeclaredBlocked,
        route_to_coordinator,
    )
    .unwrap()
    .expect("live execution records declared-blocked failure");
    db.record_preserved_tip(
        &execution_id,
        &boss_engine_recovery::execution_bookmark::PreservedTip {
            change_id: format!("chg_{execution_id}"),
            commit_id: preserved_commit_id.to_owned(),
            count: 2,
        },
    )
    .unwrap();
    execution_id
}

#[tokio::test]
async fn declared_blocker_coordinator_decision_keeps_conflict_attempt_and_preserved_work() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4146";
    let (product, chore) = make_in_review(&db, "Conflict needs a decision", pr);
    let publisher = RecordingPublisher::default();
    let probe = PrLifecycleProbe {
        head_ref_oid: Some("head-4146".into()),
        base_branch_tip_oid: Some("main-tip-1".into()),
        ..probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()))
    };
    assert!(
        on_conflict_detected(
            &db,
            &publisher,
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe,
        )
        .await
    );
    let attempt = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    let revision = attempt.revision_task_id.as_deref().unwrap();
    let execution = finish_conflict_worker_declared_blocked(
        &db,
        true,
        revision,
        "preserved-workspace",
        None,
        "1111111111111111111111111111111111111111",
        "Need an owner decision before changing the API",
    );
    let event = db.get_active_gatekeeper_event_for_item(revision).unwrap().unwrap();
    assert_eq!(
        event.trigger_kind,
        boss_protocol::GatekeeperTriggerKind::OperatorQuestion
    );
    assert!(db.is_conflict_revision_running_or_queued(revision).unwrap());
    for _ in 0..3 {
        assert!(
            !on_conflict_detected(
                &db,
                &publisher,
                None,
                &open_checker(),
                &candidate(&product, &chore, pr),
                &probe,
            )
            .await
        );
        let current = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
        assert_eq!(current.id, attempt.id);
        assert_eq!(current.revision_task_id.as_deref(), Some(revision));
        assert_eq!(
            db.latest_execution_for_work_item(revision).unwrap().unwrap().id,
            execution
        );
    }
    assert_eq!(
        db.preserved_tip(&execution)
            .unwrap()
            .as_ref()
            .map(|tip| tip.commit_id.as_str()),
        Some("1111111111111111111111111111111111111111")
    );
}

#[tokio::test]
async fn repeated_declared_blocker_on_unchanged_base_stops_immediately_surfaces_reason_and_preserves_work() {
    // Regression test for mono#4146:
    // 1. Conflict revision 1 resolves conflicts locally (`preserved/<exec_1>`),
    //    hits a deterministic failure on `main`, and declares `blocked`.
    // 2. Conflict revision 2 inherits `exec_1` as its `recovery_predecessor`
    //    (and skips Rung 1 `cube workspace rebase` so the resolved commits are
    //    not overwritten), hits the same failure on unchanged `main`, and
    //    declares `blocked`.
    // 3. Remediation stops immediately after that first repeat (no 3rd spawn,
    //    not waiting for the 4th-attempt churn cap), surfaces the worker's
    //    declared reason, failing command, and `preserved/<exec>` pointer on
    //    both the parent card and `"Conflict remediation stopped"` attention,
    //    and stays stopped across further sweeps until `main`'s tip SHA moves.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // Exercise the rollback path: without decision routing, the existing
    // repeated-blocker recovery must still preserve and stop these attempts.
    db.set_metadata("declared_incomplete_decisions", "false").unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4146";
    let (product, chore) = make_in_review(&db, "C-repeated-blocker", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = RecordingCubeClient::default();

    let probe_at_base = |base_tip: &str| PrLifecycleProbe {
        head_ref_oid: Some("head-4146".into()),
        // GitHub's `baseRefOid` stays pinned to the PR-open commit even as
        // `main` advances; `base_branch_tip_oid` carries `baseRef.target.oid`.
        base_ref_oid: Some("pr-open-base-000".into()),
        base_branch_tip_oid: Some(base_tip.to_owned()),
        ..probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()))
    };

    // Attempt 1 spawns against `main-tip-1`.
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let crz_1 = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("attempt 1 must exist");
    let rev_1 = crz_1.revision_task_id.clone().expect("revision 1 spawned");
    let exec_1 = finish_conflict_worker_declared_blocked(
        &db,
        false,
        &rev_1,
        "mono-agent-581",
        Some((
            "bazel test //tools/boss/app-macos/...",
            serde_json::json!({"output": "FAILED\n", "metadata": {"exit_code": 3}}),
        )),
        "1111111111111111111111111111111111111111",
        "All conflicts resolved locally, but pre-push test gate failed on unchanged main at \
         tools/boss/app-macos/Tests/AttentionTests.swift:1278",
    );
    // Simulate `finalize_conflict_resolution_attempt` evaluating Attempt 1 on Stop:
    // first occurrence records the blocker and allows one retry.
    assert_eq!(
        db.evaluate_dead_conflict_revision(&crz_1.id, None).unwrap(),
        crate::work::DeadConflictRevisionVerdict::AllowRetry
    );

    // Sweep 2 on unchanged `main-tip-1`: Attempt 1 is superseded once and
    // Attempt 2 is spawned. Pass `Some(&cube)`: `RecordingCubeClient::ensure_repo`
    // panics if called, proving Rung 1 `cube workspace rebase` was skipped in
    // favour of `preserved/<exec_1>`!
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            Some(&cube),
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let crz_2 = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("attempt 2 must exist");
    assert_ne!(crz_2.id, crz_1.id);
    let rev_2 = crz_2.revision_task_id.clone().expect("revision 2 spawned");
    let queued_exec_2 = db
        .list_executions(Some(&rev_2))
        .unwrap()
        .into_iter()
        .next()
        .expect("attempt 2 minted an execution");

    // Attempt 2's execution inherits `exec_1`'s preferred workspace AND
    // resolves `exec_1` as its recovery predecessor (`preserved/<exec_1>`).
    assert_eq!(
        queued_exec_2.preferred_workspace_id.as_deref(),
        Some("mono-agent-581"),
        "attempt 2 must inherit attempt 1's blocked workspace hint"
    );
    let predecessor = db
        .recovery_predecessor(&queued_exec_2)
        .unwrap()
        .expect("attempt 2 must recover preserved work from attempt 1");
    assert_eq!(predecessor.id, exec_1);
    let source = db
        .recovery_source(&queued_exec_2)
        .unwrap()
        .expect("recovery_source must resolve attempt 1");
    assert_eq!(source.execution.id, exec_1);
    assert!(source.has_preserved_tip);

    // Attempt 2 runs on the same `main-tip-1`, hits the same pre-existing
    // failure (even with paraphrased prose citing the same file:line), and
    // declares `blocked`.
    let exec_2 = finish_conflict_worker_declared_blocked(
        &db,
        false,
        &rev_2,
        "mono-agent-581",
        Some((
            "bazel test //tools/boss/app-macos/...",
            serde_json::json!({"output": "FAILED\n", "metadata": {"exit_code": 3}}),
        )),
        "2222222222222222222222222222222222222222",
        "Rebased resolution restored cleanly, cannot push because main is broken in \
         tools/boss/app-macos/Tests/AttentionTests.swift:1278",
    );

    // Next sweep on unchanged `main-tip-1`: MUST NOT spawn a 3rd attempt!
    // Instead `crz_2` transitions to `failed: repeated_declared_blocker` and
    // remediation stops immediately.
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            Some(&cube),
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );

    let all = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(
        all.len(),
        2,
        "must stop after the first repeat (2 attempts total, no 3rd spawn): {all:?}"
    );
    let stopped = db.get_conflict_resolution(&crz_2.id).unwrap().unwrap();
    assert_eq!(stopped.status, "failed");
    assert_eq!(
        stopped.failure_reason.as_deref(),
        Some(crate::work::REPEATED_DECLARED_BLOCKER_REASON)
    );

    // Subsequent sweeps while `main-tip-1` and `head-4146` are unchanged are
    // strict no-ops — still only 2 attempts!
    for _ in 0..3 {
        assert!(
            !on_conflict_detected(
                &db,
                pub_.as_ref(),
                Some(&cube),
                &open_checker(),
                &candidate(&product, &chore, pr),
                &probe_at_base("main-tip-1"),
            )
            .await,
            "must not spawn another attempt while base and head remain unchanged"
        );
    }
    assert_eq!(
        db.list_conflict_resolutions(None, &[], Some(&chore), None)
            .unwrap()
            .len(),
        2
    );

    // Verify both the parent card's `blocked_detail` and the open
    // `"Conflict remediation stopped"` attention item contain:
    //   1. the declared blocker reason,
    //   2. the failing command, and
    //   3. the `preserved/<exec_2>` reference and commit SHA.
    let parent = task(&db, &chore);
    assert_eq!(parent.status, TaskStatus::Blocked);
    assert_eq!(parent.blocked_reason.as_deref(), Some("merge_conflict"));
    let card_detail = parent.blocked_detail.expect("blocked_detail must be populated");

    let attentions: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
        .collect();
    assert_eq!(attentions.len(), 1, "expected one open conflict-stop attention");
    let body = &attentions[0].body_markdown;

    for surface in [&card_detail, body] {
        assert!(
            surface.contains("AttentionTests.swift:1278"),
            "missing declared blocker reason in: {surface}"
        );
        assert!(
            surface.contains("`bazel test //tools/boss/app-macos/...` (exit 3)"),
            "missing failing command in: {surface}"
        );
        assert!(
            surface.contains(&format!("preserved/{exec_2}"))
                && surface.contains("2222222222222222222222222222222222222222"),
            "missing preserved-work reference in: {surface}"
        );
    }

    // Once `main` advances to `main-tip-2` (even though `base_ref_oid` stays
    // pinned to `pr-open-base-000`), conflict_watch automatically re-arms,
    // spawns Attempt 3 (without skipping the mechanical ladder on the moved
    // base), clears the stopped attention, and Attempt 3 STILL inherits
    // `preserved/<exec_2>`!
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-2"),
        )
        .await,
        "advancing main must re-arm conflict remediation"
    );
    let crz_3 = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("attempt 3 must spawn once base moves");
    assert!(
        !db.conflict_attempt_has_preserved_predecessor(&crz_3.id).unwrap(),
        "moved base must not skip the mechanical ladder"
    );
    let rev_3 = crz_3.revision_task_id.expect("revision 3 spawned");
    let exec_3 = db.list_executions(Some(&rev_3)).unwrap().into_iter().next().unwrap();
    assert_eq!(
        db.recovery_predecessor(&exec_3).unwrap().map(|e| e.id),
        Some(exec_2),
        "attempt 3 on moved main must still inherit preserved work from attempt 2"
    );
}

#[tokio::test]
async fn explicit_retry_of_repeated_blocker_preserves_newest_attempt_recovery_source() {
    // Regression test: when attempts A and B preserve distinct commits and B
    // stops on `repeated_declared_blocker`, explicitly retrying B via
    // `retry_conflict_resolution` resets B's `revision_task_id = NULL` and
    // attaches a replacement revision. The new execution's `recovery_source`
    // must resolve to B's newest preserved commit, not fall back to A.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // Exercise the rollback path: without decision routing, the existing
    // repeated-blocker recovery must still preserve and stop these attempts.
    db.set_metadata("declared_incomplete_decisions", "false").unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4204";
    let (product, chore) = make_in_review(&db, "C-retry-keeps-newest", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    let probe_at_base = |base_tip: &str| PrLifecycleProbe {
        head_ref_oid: Some("head-4204".into()),
        base_ref_oid: Some("pr-open-base-000".into()),
        base_branch_tip_oid: Some(base_tip.to_owned()),
        ..probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()))
    };

    // Attempt A preserves commit aaaa...
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let crz_a = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    let rev_a = crz_a.revision_task_id.clone().unwrap();
    let exec_a = finish_conflict_worker_declared_blocked(
        &db,
        false,
        &rev_a,
        "mono-agent-701",
        None,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "Blocked on unchanged main at tools/boss/engine/core/src/foo.rs:42",
    );
    assert_eq!(
        db.evaluate_dead_conflict_revision(&crz_a.id, Some("main-tip-1"))
            .unwrap(),
        crate::work::DeadConflictRevisionVerdict::AllowRetry
    );

    // Attempt B preserves newer commit bbbb... (and exercises a Claude response
    // with no exit_code field, ensuring no failing command is fabricated).
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let crz_b = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    assert_ne!(crz_b.id, crz_a.id);
    let rev_b = crz_b.revision_task_id.clone().unwrap();
    let exec_b = finish_conflict_worker_declared_blocked(
        &db,
        false,
        &rev_b,
        "mono-agent-701",
        Some((
            "bazel test //tools/boss/engine/...",
            serde_json::json!({
                "stdout": "running tests",
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "noOutputExpected": false,
            }),
        )),
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "Still blocked on unchanged main at tools/boss/engine/core/src/foo.rs:42",
    );
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let stopped_b = db.get_conflict_resolution(&crz_b.id).unwrap().unwrap();
    assert_eq!(
        stopped_b.failure_reason.as_deref(),
        Some(crate::work::REPEATED_DECLARED_BLOCKER_REASON)
    );
    // No exit code was present in B's tool response, so the attention body must
    // omit the "Failing command:" line rather than fabricating one.
    let attentions: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND && a.status == "open")
        .collect();
    assert_eq!(attentions.len(), 1);
    assert!(
        !attentions[0].body_markdown.contains("Failing command:"),
        "missing exit code must omit failing command: {}",
        attentions[0].body_markdown
    );

    // Human explicitly retries B (resets `crz_b` to pending, nulls `revision_task_id`).
    let retried = db
        .retry_conflict_resolution(&crz_b.id)
        .unwrap()
        .expect("retry_conflict_resolution must reset B");
    assert_eq!(retried.id, crz_b.id);
    assert_eq!(retried.status, "pending");
    assert!(retried.revision_task_id.is_none());

    // Next conflict sweep attaches a replacement revision to `crz_b`.
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe_at_base("main-tip-1"),
        )
        .await
    );
    let active = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    let rev_c = active.revision_task_id.expect("replacement revision attached");
    assert_ne!(rev_c, rev_b);
    let exec_c = db.list_executions(Some(&rev_c)).unwrap().into_iter().next().unwrap();

    // The replacement execution's `recovery_source` MUST be B (`exec_b`), not A (`exec_a`).
    let source = db
        .recovery_source(&exec_c)
        .unwrap()
        .expect("replacement execution must resolve a recovery source");
    assert_ne!(source.execution.id, exec_a, "must not regress to older attempt A");
    assert_eq!(
        source.execution.id, exec_b,
        "explicit retry of B must recover B's newest preserved resolution"
    );
    assert!(source.has_preserved_tip, "B's preserved tip must be present");
    assert_eq!(
        db.preserved_tip(&exec_b).unwrap().map(|t| t.commit_id),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned())
    );
}

#[tokio::test]
async fn open_operator_question_on_conflict_revision_is_not_superseded_as_dead() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4147";
    let (product, chore) = make_in_review(&db, "C-conflict-question", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );
    let attempt = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    let revision_id = attempt.revision_task_id.clone().unwrap();
    let execution_id = db
        .list_executions(Some(&revision_id))
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;
    db.start_execution_run(&execution_id, "worker-1", "mono", "lease-q", "ws-q", "/tmp/ws")
        .unwrap();
    let question = boss_protocol::OperatorQuestion {
        text: "Should section A appear before section B when integrating both changes?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nBoth changes reordered the composition sheet.\nYes:\nKeep section A first.\nNo:\nPlace section B first.\nRecommendation:\nI recommend Yes because section A is primary.".into(),
    };
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Semantic conflict requires ordering decision".into(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &revision_id,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: "ask-semantic-question",
    })
    .unwrap()
    .unwrap();
    db.record_worker_awaiting_operator_answer(&execution_id, "worker asked question", &question)
        .unwrap()
        .unwrap();

    assert!(
        db.is_conflict_revision_running_or_queued(&revision_id).unwrap(),
        "conflict revision parked on an open human question must count as live"
    );
    assert!(
        !on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await,
        "conflict_watch must not supersede a revision waiting on an open question"
    );
    assert_eq!(
        db.list_conflict_resolutions(None, &[], Some(&chore), None)
            .unwrap()
            .len(),
        1
    );
}
