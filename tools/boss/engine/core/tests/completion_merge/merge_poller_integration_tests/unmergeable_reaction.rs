use super::*;
use boss_work_db::WorkDbTestCreators;

/// A parent parked in `blocked: dependency` with a CONFLICTING PR is
/// still probed and still gets a conflict revision, without stealing
/// the dependency block.
#[tokio::test]
async fn blocked_dependency_parent_with_conflicting_pr_still_mints() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1862";
    let (_product, chore) = make_chore_in_review(&db, "C-dep-conflict", pr);
    db.record_merge_intent(&chore, pr, None).unwrap();
    db.update_work_item(
        &chore,
        boss_engine_runtime::work::WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("dependency".into()),
            ..boss_engine_runtime::work::WorkItemPatch::default()
        },
    )
    .unwrap();

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::conflict_only()),
        "base-1",
        "head-1",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&core_host())).await;
    assert_eq!(outcome.conflict_flagged, 1);
    match db.get_work_item(&chore).unwrap() {
        boss_engine_runtime::work::WorkItem::Chore(t) => {
            assert_eq!(t.status, boss_engine_runtime::work::TaskStatus::Blocked);
            assert_eq!(t.blocked_reason.as_deref(), Some("dependency"));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(db.active_conflict_resolution_for_work_item(&chore).unwrap().is_some());
}

/// Conflict pre-empts the Trunk-check path. A CONFLICTING PR mints a
/// conflict-resolution revision, not a CI-fix, even when Trunk's check
/// also failed.
#[tokio::test]
async fn conflicting_pr_mints_conflict_revision_not_queue_rejection() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1510";
    let (_product, chore) = make_chore_in_review(&db, "C-conflict-preempts", pr);
    db.record_merge_intent(&chore, pr, None).unwrap();

    let probe = StubProbe::new();
    probe.states.lock().unwrap().insert(
        pr.into(),
        Ok(probe_with(
            pr,
            OpenPrMergeability::Conflict,
            OpenPrCiStatus::Clean,
            Some(trunk_check_failure()),
        )),
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&core_host())).await;
    assert_eq!(outcome.conflict_flagged, 1);
    assert_eq!(outcome.ci_flagged, 0);
    assert!(db.active_conflict_resolution_for_work_item(&chore).unwrap().is_some());
    assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
}

/// End-to-end: a CONFLICTING PR whose chain already has in_review
/// revisions still mints a runnable conflict-resolution revision.
#[tokio::test]
async fn conflicting_pr_with_open_in_review_revisions_mints_a_runnable_fix() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1508";
    let (_product, chore) = make_chore_in_review(&db, "C-conflict-siblings", pr);
    let checker = boss_engine_runtime::work::FakePrStateChecker::always(boss_engine_runtime::work::PrOpenState::Open);
    let prior = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(chore.clone())
                .description("PR review: 8 finding(s)")
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
            [&prior.id],
        )
        .unwrap();
    db.update_work_item(
        &prior.id,
        boss_engine_runtime::work::WorkItemPatch {
            status: Some("in_review".into()),
            ..boss_engine_runtime::work::WorkItemPatch::default()
        },
    )
    .unwrap();

    db.record_merge_intent(&chore, pr, None).unwrap();
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::conflict_only()),
        "base-1",
        "head-1",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&core_host())).await;
    assert_eq!(outcome.conflict_flagged, 1);

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("conflict attempt");
    let rev_id = attempt.revision_task_id.expect("revision stamped");
    let conn = db.connect().unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM tasks WHERE id = ?1",
            rusqlite::params![&rev_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(status, "blocked", "must not wait on in_review siblings");
}
