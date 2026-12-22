use super::helpers::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db_fixtures::WorkDbFixtures;

/// T2381/PR#1861 regression: a row that another watcher flipped to
/// `blocked: ci_failure` and never returned to `in_review` (the exact
/// orphan the ci_watch merge-queue-rebounce gap used to produce before
/// its `unblock_for_revision` fix) must not be permanently invisible to
/// `conflict_watch`. When the live probe reports CONFLICTING, the
/// foreign-bucket takeover must re-bucket the row into
/// `blocked: merge_conflict`, supersede the stale `ci_remediations`
/// attempt (so it doesn't strand a "ci failing" badge forever), and
/// spawn a conflict-resolution revision like any other fresh detection.
#[tokio::test]
async fn foreign_bucket_takeover_rebuckets_stuck_ci_failure_row_to_conflict() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1861";
    let (product, chore) = make_in_review(&db, "C-t2381", pr);

    // Simulate the pre-fix orphan: the row is stuck `blocked: ci_failure`
    // with a still-active `ci_remediations` attempt, and NO merge_conflict
    // signal was ever recorded (conflict_watch has never touched this row).
    db.mark_chore_blocked_ci_failure(&chore, pr, None).unwrap();
    let stale_attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 1861,
            head_branch: "feature".to_owned(),
            head_sha_at_trigger: "synthetic-merge-sha".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "merge_queue_rebounce".to_owned(),
            before_commit_sha: Some("synthetic-merge-sha".to_owned()),
        })
        .unwrap()
        .expect("fresh insert");
    assert_eq!(
        db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .map(|s| s.reason.clone())
            .collect::<Vec<_>>(),
        vec!["ci_failure".to_owned()],
        "precondition: only the ci_failure signal is active, no merge_conflict — \
         the orphan this fix targets (conflict_watch never touched this row)",
    );

    let pub_ = Arc::new(RecordingPublisher::default());
    let took_over = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(took_over, "conflict_watch must take the orphaned row over");

    // The stale ci_remediations attempt must be superseded, not left
    // dangling (it would otherwise strand a phantom "ci failing" badge
    // forever — no retire path ever marks a merge_queue_rebounce attempt
    // succeeded from a clean head-branch probe).
    let ci_attempt = db.active_ci_remediation_for_work_item(&chore).unwrap();
    assert!(
        ci_attempt.is_none(),
        "stale ci_remediations attempt must be superseded (abandoned), not left active"
    );
    let refreshed_stale = db
        .get_ci_remediation(&stale_attempt.id)
        .unwrap()
        .expect("row still exists");
    assert_eq!(refreshed_stale.status, "abandoned");

    // A conflict_resolutions attempt must now exist and the parent must
    // be either `blocked: merge_conflict` (no fix vehicle) or back in
    // `in_review` with the fix revision running — never still `ci_failure`.
    let crz = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(crz.len(), 1, "a fresh conflict_resolutions attempt must be created");
    let (status, reason) = chore_status(&db, &chore);
    assert!(
        reason.as_deref() != Some("ci_failure"),
        "row must no longer be stuck on the foreign ci_failure reason"
    );
    match status {
        TaskStatus::InReview => assert!(reason.is_none(), "in_review parent must have no blocked_reason"),
        TaskStatus::Blocked => assert_eq!(reason.as_deref(), Some("merge_conflict")),
        other => panic!("unexpected status after takeover: {other:?}"),
    }
}

/// Mode A regression: when merge-conflict detection pre-empts an active
/// `ci_remediations` attempt, the CI-fix revision that attempt had already
/// spawned must be closed out (archived + tombstoned), not merely
/// superseded at the attempt-table level — otherwise it sits open on the
/// board forever once the conflict-resolution revision takes over the slot.
#[tokio::test]
async fn conflict_detection_preempting_ci_closes_the_ci_fix_revision() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1863";
    let (product, chore) = make_in_review(&db, "C-preempt-ci-revision", pr);

    db.mark_chore_blocked_ci_failure(&chore, pr, None).unwrap();
    let stale_attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.to_owned(),
            pr_number: 1863,
            head_branch: "feature".to_owned(),
            head_sha_at_trigger: "head-ci".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: "[]".to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("fresh insert");

    // The stale attempt already spawned a CI-fix revision (the normal
    // in-flight shape once ci_watch has run past the pre-flight gates).
    let ci_fix_revision = db
        .fixture_revision(
            crate::work::CreateRevisionInput::builder()
                .parent_task_id(chore.clone())
                .description("Fix failing CI")
                .created_via(format!(
                    "{}{}",
                    crate::work::CREATED_VIA_CI_FIX_PREFIX,
                    stale_attempt.id
                ))
                .build(),
            &open_checker(),
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&stale_attempt.id, &ci_fix_revision.id)
        .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    let took_over = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(took_over, "conflict_watch must take the orphaned row over");

    let refreshed_stale = db
        .get_ci_remediation(&stale_attempt.id)
        .unwrap()
        .expect("row still exists");
    assert_eq!(refreshed_stale.status, "abandoned");

    let closed_revision = task(&db, &ci_fix_revision.id);
    assert_eq!(
        closed_revision.status,
        TaskStatus::Archived,
        "the pre-empted CI-fix revision must be archived, not left open"
    );
    assert!(
        closed_revision.deleted_at.is_some(),
        "the pre-empted CI-fix revision must be tombstoned so it disappears from the board"
    );
}

/// A row blocked on a genuinely higher-priority foreign reason (design
/// §Q2: dependency > review_feedback > merge_conflict > ci_failure) must
/// NOT be taken over by conflict_watch even when the live probe reports
/// CONFLICTING — that reason's own watcher still owns the row.
#[tokio::test]
async fn foreign_bucket_takeover_declines_higher_priority_reason() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1862";
    let (product, chore) = make_in_review(&db, "C-higher-prio", pr);
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("dependency".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    let took_over = on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        took_over || db.active_conflict_resolution_for_work_item(&chore).unwrap().is_some(),
        "conflict_watch must still mint a revision for a CONFLICTING PR"
    );

    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::Blocked);
    assert_eq!(
        reason.as_deref(),
        Some("dependency"),
        "dependency block must be untouched"
    );
    let crz = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(crz.len(), 1, "a conflict_resolutions attempt must be created");
    assert!(crz[0].revision_task_id.is_some(), "the attempt must spawn a revision");
}

/// Follow-on from the scenario above: the foreign-reason (`dependency`)
/// parent never had its scalar `blocked_reason` touched, so `on_resolved`'s
/// parent-flip clear (`WHERE blocked_reason = 'merge_conflict'`) always
/// misses (`task_transitioned == false`) — including once the attempt
/// reaches `running`, not just the `pending` window `on_resolved` used to
/// special-case. The `merge_conflict` side-table signal that
/// `unblock_for_revision` armed on mint must still be retirable once the
/// conflict resolves, or the parent renders an active merge-conflict block
/// forever with no clear path (this is what `skip_parent_flip` +
/// unconditional `record_in_flight` produced before this fix).
#[tokio::test]
async fn foreign_bucket_conflict_resolution_clears_signal_on_a_dependency_blocked_parent() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1863";
    let (product, chore) = make_in_review(&db, "C-dep-conflict-resolve", pr);
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("dependency".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    assert!(
        db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .any(|s| s.reason == "merge_conflict"),
        "mint must arm a merge_conflict side-table signal even on a foreign-reason parent",
    );

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("conflict attempt");
    db.mark_conflict_resolution_running(&attempt.id, "lease-1", "ws-1", "worker-1")
        .unwrap()
        .expect("mark_running must flip the freshly-inserted row");

    let resolved = on_resolved(&db, pub_.as_ref(), None, &candidate(&product, &chore, pr), &[], "", "").await;
    assert!(resolved, "on_resolved must retire the running attempt");

    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::Blocked, "the dependency block itself is untouched");
    assert_eq!(reason.as_deref(), Some("dependency"));
    assert!(
        !db.active_blocked_signals(&chore)
            .unwrap()
            .iter()
            .any(|s| s.reason == "merge_conflict"),
        "the merge_conflict signal must be retirable once the conflict resolves, \
         even though the scalar block belongs to a different reason",
    );
}
