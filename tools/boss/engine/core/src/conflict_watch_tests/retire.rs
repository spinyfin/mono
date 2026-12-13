use super::helpers::*;

#[tokio::test]
async fn retire_with_running_attempt_releases_lease_and_emits_typed_event() {
    // Install a running attempt (different base sha than the probe) and drive
    // a resolve. The running crz is the most-recent active one so on_resolved
    // picks it up. Lease is released; ConflictResolutionSucceeded fires.
    // Parent was in_review the whole time (from on_conflict_detected which
    // spawned a revision), so no "merge_conflict_resolved" event fires.
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/20";
    let (product, chore) = make_in_review(&db, "C-retire", pr);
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
    // Install a running attempt (separate base-sha so no UNIQUE conflict).
    let attempt_id = install_running_attempt(&db, &product, &chore, pr, "lease-42");

    let cube = Arc::new(RecordingCubeClient::default());
    let resolved = on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;
    assert!(resolved, "retire path must return true");

    // Parent stays in_review — it was never blocked in new-model detection.
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none());
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(t) => {
            assert!(
                t.blocked_attempt_id.is_none(),
                "blocked_attempt_id must be cleared on retire",
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let attempt_row = db
        .get_conflict_resolution(&attempt_id)
        .unwrap()
        .expect("attempt row must still exist post-retire");
    assert_eq!(attempt_row.status, "succeeded");
    assert!(attempt_row.finished_at.is_some());

    assert_eq!(
        cube.releases.lock().await.as_slice(),
        ["lease-42"],
        "retire path must release the attempt's cube lease",
    );

    // Parent was in_review throughout → no "merge_conflict_resolved" event.
    let work_events = pub_.events.lock().await.clone();
    assert!(
        !work_events.iter().any(|(_, _, r)| r == "merge_conflict_resolved"),
        "merge_conflict_resolved must not fire when parent stayed in_review; got {work_events:?}",
    );

    let typed = pub_.typed_events.lock().await.clone();
    let succeeded_event = typed.iter().find(|(pid, ev)| {
        pid == &product
            && matches!(
                ev,
                FrontendEvent::ConflictResolutionSucceeded { attempt_id: id, .. } if id == &attempt_id
            )
    });
    assert!(
        succeeded_event.is_some(),
        "expected ConflictResolutionSucceeded event with attempt_id={attempt_id}, got {typed:?}",
    );
}

/// New: when the parent was blocked (old-model rows or create_revision failure)
/// AND a running attempt exists, on_resolved flips the parent to in_review
/// and emits merge_conflict_resolved.
#[tokio::test]
async fn retire_with_running_attempt_emits_resolved_when_parent_was_blocked() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/20b";
    let (product, chore) = make_in_review(&db, "C-retire-b", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // Use closed_checker to put parent in blocked state.
    let closed = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::ClosedUnmerged);
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &closed,
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    let (s, _) = chore_status(&db, &chore);
    assert_eq!(s, TaskStatus::Blocked);

    let attempt_id = install_running_attempt(&db, &product, &chore, pr, "lease-42");
    let cube = Arc::new(RecordingCubeClient::default());
    let resolved = on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;
    assert!(resolved);
    let (status, _) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert_eq!(cube.releases.lock().await.as_slice(), ["lease-42"],);
    let work_events = pub_.events.lock().await.clone();
    assert!(
        work_events.iter().any(|(_, _, r)| r == "merge_conflict_resolved"),
        "merge_conflict_resolved must fire when parent was blocked, got {work_events:?}",
    );
    let attempt_row = db.get_conflict_resolution(&attempt_id).unwrap().unwrap();
    assert_eq!(attempt_row.status, "succeeded");
}

#[tokio::test]
async fn typed_events_arrive_in_started_then_succeeded_order() {
    // Full conflict-resolve cycle: on_conflict_detected emits
    // ConflictResolutionStarted; on_resolved emits Succeeded; both
    // events carry the same attempt_id.
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/25";
    let (product, chore) = make_in_review(&db, "C-evt-order", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    // on_conflict_detected creates the attempt and emits Started.
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    let started_attempt_id = {
        let typed = pub_.typed_events.lock().await.clone();
        match typed
            .iter()
            .find(|(_, ev)| matches!(ev, FrontendEvent::ConflictResolutionStarted { .. }))
        {
            Some((_, FrontendEvent::ConflictResolutionStarted { attempt_id, .. })) => attempt_id.clone(),
            other => panic!("expected ConflictResolutionStarted, got {other:?}"),
        }
    };

    let cube = Arc::new(RecordingCubeClient::default());
    on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;

    let typed = pub_.typed_events.lock().await.clone();
    let kinds: Vec<&'static str> = typed
        .iter()
        .map(|(_, ev)| match ev {
            FrontendEvent::ConflictResolutionStarted { .. } => "started",
            FrontendEvent::ConflictResolutionSucceeded { .. } => "succeeded",
            FrontendEvent::ConflictResolutionFailed { .. } => "failed",
            FrontendEvent::ConflictResolutionAbandoned { .. } => "abandoned",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        vec!["started", "succeeded"],
        "expected started → succeeded ordering, got {kinds:?}",
    );
    for (_, ev) in &typed {
        match ev {
            FrontendEvent::ConflictResolutionStarted { attempt_id: a, .. }
            | FrontendEvent::ConflictResolutionSucceeded { attempt_id: a, .. } => {
                assert_eq!(a, &started_attempt_id, "attempt_id payload must match");
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn retire_is_idempotent_on_repeated_probes_with_active_attempt() {
    // Second sweep over a row already retired must NOT re-emit events nor
    // re-release the cube lease. Use closed_checker to put the parent in
    // blocked state (create_revision fails → no fix vehicle), then install
    // a running attempt as the lone active crz. First on_resolved retires
    // that attempt; second finds no active crz → clean no-op.
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/21";
    let (product, chore) = make_in_review(&db, "C-retire-idem", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let closed = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::ClosedUnmerged);

    // Use closed_checker: parent goes blocked (create_revision fails, crz abandoned).
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &closed,
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    // Install a running attempt as the lone active crz.
    install_running_attempt(&db, &product, &chore, pr, "lease-99");

    let cube = Arc::new(RecordingCubeClient::default());
    let first = on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;
    let second = on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;
    assert!(first, "first retire transitions");
    assert!(!second, "second probe must be a no-op");

    assert_eq!(
        cube.releases.lock().await.len(),
        1,
        "lease must be released exactly once across duplicate probes",
    );
    let succeeded_count = pub_
        .typed_events
        .lock()
        .await
        .iter()
        .filter(|(_, ev)| matches!(ev, FrontendEvent::ConflictResolutionSucceeded { .. }))
        .count();
    assert_eq!(
        succeeded_count, 1,
        "ConflictResolutionSucceeded must fire exactly once across duplicate probes",
    );
}

#[tokio::test]
async fn retire_tolerates_lease_release_failure() {
    // Cube release failures during retire must not block the
    // database transitions — the attempt is succeeded, the parent
    // is in_review, and we log + move on.
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/22";
    let (product, chore) = make_in_review(&db, "C-retire-leasefail", pr);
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
    let attempt_id = install_running_attempt(&db, &product, &chore, pr, "lease-zz");

    let cube = Arc::new(RecordingCubeClient::default());
    cube.release_should_fail
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let resolved = on_resolved(
        &db,
        pub_.as_ref(),
        Some(cube.as_ref() as &dyn crate::coordinator::CubeClient),
        &candidate(&product, &chore, pr),
        &[],
        "",
        "",
    )
    .await;
    assert!(resolved, "retire transitions must still report success");
    let attempt_row = db.get_conflict_resolution(&attempt_id).unwrap().unwrap();
    assert_eq!(attempt_row.status, "succeeded");
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    assert!(reason.is_none());
}

/// Regression test for `spinyfin/mono#4756` (Sequence 2):
/// 1) Agent conflict-fix revision fails pre-start and post-start (`jj git fetch` timeout)
///    and is archived without pushing a head -> attempt row must be recorded as `failed`
///    with `head_sha_after == None`, and a subsequent clean `on_resolved` retire must NEVER
///    overwrite it to `succeeded` without a resulting head.
/// 2) When the PR remains `CONFLICTING` after an agent conflict-fix revision fails, the next
///    `on_conflict_detected` evaluation retries per the merge flow while keeping the standing
///    `merge_intent` active.
#[tokio::test]
async fn failed_agent_conflict_fix_stays_failed_without_head_and_retries_when_still_conflicting() {
    use std::time::Duration;

    // Part A: clean retire after agent revision failure + archival never marks `succeeded` without head.
    {
        let dir = tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/4756";
        let (product, chore) = make_in_review(&db, "C-failed-agent-clean", pr);
        let intent = db.record_merge_intent(&chore, pr, Some("head-initial")).unwrap();
        let pub_ = Arc::new(RecordingPublisher::default());

        assert!(
            on_conflict_detected(
                &db,
                pub_.as_ref(),
                None,
                &open_checker(),
                &candidate(&product, &chore, pr),
                &probe_with_head(
                    pr,
                    PrLifecycleState::Open(OpenPrStatus::conflict_only()),
                    "head-initial",
                ),
            )
            .await
        );
        let attempt = db
            .active_conflict_resolution_for_work_item(&chore)
            .unwrap()
            .expect("conflict attempt created");
        let rev_id = attempt.revision_task_id.clone().expect("agent revision spawned");
        let exec = db
            .list_executions(Some(&rev_id))
            .unwrap()
            .into_iter()
            .next()
            .expect("initial revision execution");

        // Fail 4 times pre-start (with 4 retry slots so the 4th still retries), then start and fail on fetch timeout.
        let delays = [Duration::from_secs(1); 4];
        for i in 0..4 {
            db.record_pre_start_failure(&exec.id, "agent-1", None, &format!("pre-start failure {i}"), &delays)
                .unwrap();
        }
        db.start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_worker_failure(&exec.id, "jj git fetch timed out contacting github.com")
            .unwrap();
        db.close_moot_revision_task(
            &rev_id,
            crate::work::ArchiveProvenance::new("test_archive", "archived after fetch timeout"),
        )
        .unwrap();

        let after_fail = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
        assert_eq!(after_fail.status, "failed");
        assert!(after_fail.head_sha_after.is_none());

        // Even if an existing DB row had still been `pending` when `on_resolved` ran on a clean probe,
        // `on_resolved` must record it as `failed` (never `succeeded` without `head_sha_after`) while
        // lifting the conflict signal and preserving the standing merge intent.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET status = 'pending', failure_reason = NULL, finished_at = NULL WHERE id = ?1",
                rusqlite::params![attempt.id],
            )
            .unwrap();
        assert!(on_resolved(&db, pub_.as_ref(), None, &candidate(&product, &chore, pr), &[], "", "").await);

        let after_resolve = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
        assert_eq!(
            after_resolve.status, "failed",
            "failed agent conflict fix must never be marked succeeded without a resulting head"
        );
        assert!(after_resolve.head_sha_after.is_none());
        assert!(after_resolve.resolved_by_rung.is_none());
        let active_intent = db
            .active_merge_intent(&chore, pr)
            .unwrap()
            .expect("standing merge request must remain active");
        assert_eq!(active_intent.id, intent.id);
    }

    // Part B: when the PR is still CONFLICTING after an agent conflict-fix revision fails
    // (including permanent pre-start failure), the next conflict sweep retries per the merge flow.
    {
        let dir = tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/4757";
        let (product, chore) = make_in_review(&db, "C-failed-agent-retry", pr);
        let intent = db
            .record_merge_intent(&chore, pr, Some("head-still-conflicting"))
            .unwrap();
        let pub_ = Arc::new(RecordingPublisher::default());
        let conflicting_probe = probe_with_head(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            "head-still-conflicting",
        );

        assert!(
            on_conflict_detected(
                &db,
                pub_.as_ref(),
                None,
                &open_checker(),
                &candidate(&product, &chore, pr),
                &conflicting_probe,
            )
            .await
        );
        let attempt_1 = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
        let rev_1 = attempt_1.revision_task_id.clone().unwrap();
        let exec_1 = db.list_executions(Some(&rev_1)).unwrap().into_iter().next().unwrap();

        // Exhaust pre-start retries -> PermanentFail marks attempt_1 `failed`.
        let (_, _, outcome) = db
            .record_pre_start_failure(&exec_1.id, "agent-1", None, "github.com timeout", &[])
            .unwrap();
        assert_eq!(outcome, crate::work::PreStartFailureOutcome::PermanentFail);
        let failed_1 = db.get_conflict_resolution(&attempt_1.id).unwrap().unwrap();
        assert_eq!(failed_1.status, "failed");
        assert!(failed_1.head_sha_after.is_none());

        // Next conflict detection retries per the merge flow, spawning attempt_2 + rev_2 and keeping merge_intent active.
        assert!(
            on_conflict_detected(
                &db,
                pub_.as_ref(),
                None,
                &open_checker(),
                &candidate(&product, &chore, pr),
                &conflicting_probe,
            )
            .await,
            "still-conflicting PR must retry after failed agent conflict fix"
        );
        let attempt_2 = db
            .active_conflict_resolution_for_work_item(&chore)
            .unwrap()
            .expect("retry attempt must be spawned");
        assert_ne!(attempt_2.id, attempt_1.id);
        assert!(attempt_2.revision_task_id.is_some());
        assert_ne!(attempt_2.revision_task_id, Some(rev_1));
        assert_eq!(
            db.get_conflict_resolution(&attempt_1.id).unwrap().unwrap().status,
            "failed",
            "first failed attempt row must stay failed in the ledger"
        );
        let active_intent = db
            .active_merge_intent(&chore, pr)
            .unwrap()
            .expect("standing merge request must survive the conflict retry");
        assert_eq!(active_intent.id, intent.id);
    }
}
