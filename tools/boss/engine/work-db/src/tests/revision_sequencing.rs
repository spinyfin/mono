use super::*;

fn setup() -> (WorkDb, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-priority")).unwrap();
    let product = make_revision_product(&db, "priority");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/42");
    (db, root)
}

fn revision(db: &WorkDb, root: &str, conflict: bool) -> Task {
    let mut input = revision_input(root);
    input.created_via = Some(if conflict {
        format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}test")
    } else {
        format!("{CREATED_VIA_PR_REVIEW_PREFIX}{}", next_id("exec"))
    });
    db.create_revision(input, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap()
}

fn execution(db: &WorkDb, task: &Task) -> WorkExecution {
    db.list_executions(Some(&task.id)).unwrap().remove(0)
}

#[test]
fn engine_repair_revisions_use_revision_implementation_without_claude() {
    for conflict in [true, false] {
        let (db, root) = setup();
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(0, 0, 100, 0))
            .unwrap();
        let now = crate::driver_exhaustion_tests::now();
        db.record_driver_exhaustion(
            "claude",
            "another_execution",
            &crate::driver_exhaustion_tests::quota(Some(now + 3600)),
            now,
        )
        .unwrap();
        let mut input = revision_input(&root);
        input.created_via = Some(format!(
            "{}test",
            if conflict {
                CREATED_VIA_MERGE_CONFLICT_PREFIX
            } else {
                CREATED_VIA_CI_FIX_PREFIX
            }
        ));
        input.ci_fix = !conflict;
        let task = db
            .create_revision(input, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap();
        let execution = execution(&db, &task);
        assert_eq!(execution.kind, ExecutionKind::RevisionImplementation);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.reason, crate::REASON_ALLOCATION);
        assert_eq!(decision.driver.as_deref(), Some("codex"));
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }
}

fn finish(db: &WorkDb, task: &Task) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
        [&task.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task.id])
        .unwrap();
}

#[test]
fn conflict_revision_queues_behind_pending_reviews_in_fifo_order() {
    let (db, root) = setup();
    let first = revision(&db, &root, false);
    let second = revision(&db, &root, false);
    let conflict = revision(&db, &root, true);
    let later = revision(&db, &root, false);

    assert_eq!(
        execution(&db, &first).status,
        ExecutionStatus::Ready,
        "pending findings revision must stay first in line, not get bumped behind conflict"
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&execution(&db, &first).id).unwrap(),
        DispatchClaimOutcome::Won
    );
    for task in [&second, &conflict, &later] {
        assert_eq!(execution(&db, task).status, ExecutionStatus::WaitingDependency);
        assert_eq!(
            db.claim_execution_for_dispatch(&execution(&db, task).id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
    }

    finish(&db, &first);
    assert!(db.try_unblock_dependency_if_resolved(&second.id).unwrap());
    assert!(!db.try_unblock_dependency_if_resolved(&conflict.id).unwrap());
    assert!(!db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    assert_eq!(execution(&db, &second).status, ExecutionStatus::Ready);

    finish(&db, &second);
    assert!(db.try_unblock_dependency_if_resolved(&conflict.id).unwrap());
    assert!(!db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    assert_eq!(execution(&db, &conflict).status, ExecutionStatus::Ready);

    finish(&db, &conflict);
    assert!(db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    assert_eq!(execution(&db, &later).status, ExecutionStatus::Ready);
}

#[test]
fn ci_fix_and_conflict_after_finished_revision_dispatch_but_wait_for_restarted_writer() {
    for conflict in [false, true] {
        for status in ["completed", "ready", "claimed", "running", "waiting_human"] {
            let (db, root) = setup();
            let earlier = revision(&db, &root, false);
            finish(&db, &earlier);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = ?2 WHERE work_item_id = ?1",
                    params![earlier.id, status],
                )
                .unwrap();
            let mut input = revision_input(&root);
            input.created_via = Some(if conflict {
                format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}test")
            } else {
                format!("{CREATED_VIA_CI_FIX_PREFIX}test")
            });
            let fix = db
                .create_revision(input, &FakePrStateChecker::always(PrOpenState::Open))
                .unwrap();
            if status != "completed" {
                assert_eq!(execution(&db, &fix).status, ExecutionStatus::WaitingDependency);
                assert_eq!(
                    db.claim_execution_for_dispatch(&execution(&db, &fix).id).unwrap(),
                    DispatchClaimOutcome::Rejected
                );
                finish(&db, &earlier);
                assert!(db.try_unblock_dependency_if_resolved(&fix.id).unwrap());
            }
            assert_eq!(execution(&db, &fix).status, ExecutionStatus::Ready);
            assert_eq!(
                db.claim_execution_for_dispatch(&execution(&db, &fix).id).unwrap(),
                DispatchClaimOutcome::Won
            );
        }
    }
}

#[test]
fn conflict_revision_waits_for_live_writer_and_skips_dead_failed_predecessor() {
    for status in ["claimed", "running", "waiting_human"] {
        for outcome in ["completed", "failed"] {
            let (db, root) = setup();
            let writer = revision(&db, &root, false);
            let writer_exec = execution(&db, &writer);
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = ?2 WHERE id = ?1",
                params![writer_exec.id, status],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&writer.id])
                .unwrap();
            drop(conn);
            let queued = revision(&db, &root, false);
            let conflict = revision(&db, &root, true);
            assert_eq!(db.get_execution(&writer_exec.id).unwrap().status.as_str(), status);
            assert_eq!(execution(&db, &queued).status, ExecutionStatus::WaitingDependency);
            assert_eq!(execution(&db, &conflict).status, ExecutionStatus::WaitingDependency);

            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = ?2 WHERE id = ?1",
                params![writer_exec.id, outcome],
            )
            .unwrap();
            if outcome == "failed" {
                conn.execute(
                    "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
                    [&writer.id],
                )
                .unwrap();
            } else {
                conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&writer.id])
                    .unwrap();
            }
            drop(conn);

            // `queued` runs before `conflict` in both cases: `conflict` never jumps ahead of `queued`.
            assert!(db.try_unblock_dependency_if_resolved(&queued.id).unwrap());
            assert_eq!(execution(&db, &queued).status, ExecutionStatus::Ready);
            assert!(!db.try_unblock_dependency_if_resolved(&conflict.id).unwrap());
            assert_eq!(execution(&db, &conflict).status, ExecutionStatus::WaitingDependency);
        }
    }
}

#[test]
fn conflict_revision_skips_dead_worker_failed_predecessor_but_waits_for_dependency_blocked_predecessor() {
    // Dead `worker_failed` predecessor with terminal execution is skipped.
    {
        let (db, root) = setup();
        let dead = revision(&db, &root, false);
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&dead.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
            [&dead.id],
        )
        .unwrap();
        drop(conn);
        let conflict = revision(&db, &root, true);
        assert_eq!(execution(&db, &conflict).status, ExecutionStatus::Ready);
        assert_eq!(execution(&db, &dead).status, ExecutionStatus::Failed);
        assert!(db.gating_prereqs_for(&dead.id).unwrap().is_empty());
    }

    // Live `dependency`-blocked predecessor still holds later revisions (including conflict).
    {
        let (db, root) = setup();
        let product = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
        let other_root = make_chore_root(&db, &product, "other PR");
        let mut input = revision_input(&root);
        input.depends_on = vec![other_root.clone()];
        let waiting_rev = db
            .create_revision(input, &FakePrStateChecker::always(PrOpenState::Open))
            .unwrap();
        assert_eq!(execution(&db, &waiting_rev).status, ExecutionStatus::WaitingDependency);

        let conflict = revision(&db, &root, true);
        assert_eq!(execution(&db, &conflict).status, ExecutionStatus::WaitingDependency);
        assert_eq!(db.gating_prereqs_for(&conflict.id).unwrap(), vec![waiting_rev.id]);
    }
}

#[test]
fn released_writer_claim_is_not_demoted_behind_later_conflict_revision() {
    let (db, root) = setup();
    let writer = revision(&db, &root, false);
    let writer_exec = execution(&db, &writer);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'claimed' WHERE id = ?1",
        [&writer_exec.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&writer.id])
        .unwrap();
    drop(conn);

    let conflict = revision(&db, &root, true);
    assert_eq!(execution(&db, &conflict).status, ExecutionStatus::WaitingDependency);

    assert!(db.release_dispatch_claim(&writer_exec.id).unwrap());
    assert!(db.gating_prereqs_for(&writer.id).unwrap().is_empty());
    assert_eq!(db.gating_prereqs_for(&conflict.id).unwrap(), vec![writer.id.clone()]);
    assert_eq!(
        db.claim_execution_for_dispatch(&writer_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn promote_waiting_writers_stages_status_events_published_only_on_commit() {
    use boss_event_bus::{Event, EventKind, TopicFilter};
    let (db, root) = setup();
    let first = revision(&db, &root, false);
    let review = revision(&db, &root, false);
    let review_exec = execution(&db, &review);
    assert_eq!(review_exec.status, ExecutionStatus::WaitingDependency);

    let mut sub = db
        .event_bus()
        .subscribe(TopicFilter::kind(EventKind::ExecutionStatusChanged));
    let changed = |status: &str| Event::ExecutionStatusChanged {
        execution_id: review_exec.id.clone(),
        task_id: review.id.clone(),
        status: status.to_owned(),
    };
    fn next(sub: &mut boss_event_bus::Subscription) -> Option<Event> {
        let mut recv = std::pin::pin!(sub.recv());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::future::Future::poll(recv.as_mut(), &mut cx) {
            std::task::Poll::Ready(event) => event,
            std::task::Poll::Pending => None,
        }
    }

    finish(&db, &first);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&review.id])
        .unwrap();
    // Rolled back: the staged wake-up must never reach subscribers.
    let mut conn = db.connect().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let mut pending = PendingEvents::new();
    super::super::revision_sequencing::promote_waiting_writers(&mut pending, &tx, None).unwrap();
    assert!(!pending.is_empty());
    drop(tx);
    drop(conn);
    drop(pending);
    assert_eq!(next(&mut sub), None);
    assert_eq!(
        db.get_execution(&review_exec.id).unwrap().status,
        ExecutionStatus::WaitingDependency
    );

    // Committed: published.
    db.promote_todo_autostart_stuck_executions().unwrap();
    assert_eq!(next(&mut sub), Some(changed("ready")));
}

#[test]
fn conflict_revision_waits_for_root_writer_but_not_read_only_review() {
    for kind in ["chore_implementation", "pr_review"] {
        let (db, root) = setup();
        let root_exec = crate::test_support::create_ready_chore_execution(&db, root.clone());
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET kind = ?2, status = 'running' WHERE id = ?1",
            params![root_exec.id, kind],
        )
        .unwrap();
        drop(conn);
        let conflict = revision(&db, &root, true);
        let expected = if kind == "pr_review" {
            ExecutionStatus::Ready
        } else {
            ExecutionStatus::WaitingDependency
        };
        assert_eq!(execution(&db, &conflict).status, expected);
        assert_eq!(
            db.get_execution(&root_exec.id).unwrap().status,
            ExecutionStatus::Running
        );
        // The stuck-wait sweep must not read the deliberate revision -> root
        // writer gate as stale: it is acyclic, so it stays until the root stops.
        db.promote_todo_autostart_stuck_executions().unwrap();
        assert_eq!(execution(&db, &conflict).status, expected);
        let edge_survives = deps::query_edge(&db.connect().unwrap(), &conflict.id, &root, deps::RELATION_BLOCKS)
            .unwrap()
            .is_some();
        assert_eq!(edge_survives, kind != "pr_review");
    }
}


#[test]
fn queue_eviction_attempt_is_not_retired_while_restarted_in_review_absorbing_revision_has_queued_writer() {
    let (db, root) = setup();
    let pr = "https://github.com/spinyfin/mono/pull/42";
    let findings = revision(&db, &root, false);
    let first_exec = execution(&db, &findings);
    finish(&db, &findings);
    assert_eq!(
        db.get_execution(&first_exec.id).unwrap().status,
        ExecutionStatus::Completed
    );

    // Restart the `in_review` findings revision by queuing a new writer execution
    // while `tasks.status` is still `in_review`.
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, repo_remote_url, kind, status, created_at)
         SELECT 'exec_restarted_queued', work_item_id, repo_remote_url, 'revision_implementation', 'ready',
                '2026-12-04T00:00:00Z'
         FROM work_executions WHERE id = ?1",
        [&first_exec.id],
    )
    .unwrap();
    drop(conn);

    // Absorption accepts the restarted in_review revision with a newly queued writer.
    assert_eq!(
        db.absorbable_revision_for_work_item(&root).unwrap().as_deref(),
        Some(findings.id.as_str())
    );

    // Link a trunk_queue_eviction conflict attempt to that absorbing revision.
    let attempt = db
        .insert_conflict_resolution_with_source(
            crate::ConflictResolutionInsertInput {
                product_id: findings.product_id.clone(),
                work_item_id: root.clone(),
                pr_url: pr.into(),
                pr_number: 42,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("head-1".into()),
            },
            crate::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION,
        )
        .unwrap()
        .unwrap();
    db.set_conflict_resolution_revision_task_id(&attempt.id, &findings.id)
        .unwrap();

    // A clean PR-head probe before the newly queued writer runs must NOT retire the attempt —
    // neither via `clear_resolved_pr_signal` nor via `retire_stale_pending_conflict_attempts`
    // (which `retire_moot_conflict_revisions` calls on every clean mergeability sweep).
    assert_eq!(
        db.retire_stale_pending_conflict_attempts(&root, true).unwrap(),
        0,
        "stale-pending cleanup must treat the restarted in_review absorbing revision as live"
    );
    assert!(db.has_live_conflict_revision_for_pr(pr).unwrap());
    let retired = db.clear_resolved_pr_signal(&root, pr, false).unwrap();
    assert!(
        matches!(retired, crate::ClearResolvedSignal::Nothing),
        "must not retire queue-eviction attempt while absorbing revision has a queued writer: {retired:?}"
    );
    let still_active = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(still_active.status, "pending");
    assert_eq!(still_active.revision_task_id.as_deref(), Some(findings.id.as_str()));
    assert!(db.conflict_attempt_holds_live_worker(&still_active).unwrap());
    assert_eq!(
        db.active_conflict_resolution_for_work_item(&root)
            .unwrap()
            .as_ref()
            .map(|a| a.id.as_str()),
        Some(attempt.id.as_str()),
        "attempt must remain active and linked so the completion gate still applies"
    );

    // Once the queued writer completes, the clean probe can retire the attempt.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = 'exec_restarted_queued'",
            [],
        )
        .unwrap();
    let retired_after = db.clear_resolved_pr_signal(&root, pr, false).unwrap();
    assert!(
        !matches!(retired_after, crate::ClearResolvedSignal::Nothing),
        "once the restarted writer completes, retirement must proceed"
    );
    let succeeded = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(succeeded.status, "succeeded");
}

#[test]
fn dedicated_conflict_revision_liveness_preserves_waiting_review_and_parked_semantics() {
    let (db, root) = setup();
    let conflict = revision(&db, &root, true);
    let conflict_exec = execution(&db, &conflict);

    // A dedicated conflict revision with a `waiting_review` execution still counts as live.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'waiting_review' WHERE id = ?1",
            [&conflict_exec.id],
        )
        .unwrap();
    assert!(
        db.is_conflict_revision_running_or_queued(&conflict.id).unwrap(),
        "dedicated conflict revision with waiting_review execution must stay live"
    );

    // Even if `parked_at` is set on a dedicated conflict revision with a queued execution,
    // `is_conflict_revision_running_or_queued` preserves its pre-existing semantics, whereas
    // `absorbable_revision_for_work_item` excludes parked non-conflict revisions without a
    // running writer.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
        [&conflict_exec.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET parked_at = '2026-12-04T00:00:00Z' WHERE id = ?1",
        [&conflict.id],
    )
    .unwrap();
    drop(conn);
    assert!(
        db.is_conflict_revision_running_or_queued(&conflict.id).unwrap(),
        "dedicated conflict revision liveness must not be narrowed by parked_at"
    );

    let findings = revision(&db, &root, false);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET parked_at = '2026-12-04T00:00:00Z' WHERE id = ?1",
            [&findings.id],
        )
        .unwrap();
    assert_eq!(
        db.absorbable_revision_for_work_item(&root).unwrap(),
        None,
        "parked non-conflict revision without a running writer must not absorb conflicts"
    );
}

#[test]
fn retired_absorbed_attempt_does_not_reserve_pr_but_live_dedicated_worker_does() {
    for dedicated in [false, true] {
        let (db, root) = setup();
        let pr = "https://github.com/spinyfin/mono/pull/42";
        let findings = revision(&db, &root, dedicated);
        let input = |head: &str| crate::ConflictResolutionInsertInput {
            product_id: findings.product_id.clone(),
            work_item_id: root.clone(),
            pr_url: pr.into(),
            pr_number: 42,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some(head.into()),
        };
        let attempt = db.insert_conflict_resolution(input("head-1")).unwrap().unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &findings.id)
            .unwrap();
        assert!(db.has_live_conflict_revision_for_pr(pr).unwrap());
        if dedicated {
            // Retiring an attempt alone must not release a dedicated worker.
            db.mark_conflict_resolution_succeeded_at_rung(&attempt.id, None, 3)
                .unwrap();
        } else {
            assert!(matches!(
                db.clear_resolved_pr_signal(&root, pr, false).unwrap(),
                crate::ClearResolvedSignal::Applied(_)
            ));
        }
        assert_eq!(
            db.get_conflict_resolution(&attempt.id).unwrap().unwrap().status,
            "succeeded"
        );
        assert_eq!(db.has_live_conflict_revision_for_pr(pr).unwrap(), dedicated);
        if !dedicated {
            assert_eq!(
                db.absorbable_revision_for_work_item(&root).unwrap().as_deref(),
                Some(findings.id.as_str())
            );
            let fresh = db.insert_conflict_resolution(input("head-2")).unwrap().unwrap();
            db.set_conflict_resolution_revision_task_id(&fresh.id, &findings.id)
                .unwrap();
            assert_ne!(fresh.id, attempt.id);
            assert!(db.has_live_conflict_revision_for_pr(pr).unwrap());
        }
    }
}

#[test]
fn done_revision_allows_queue_retirement_with_a_remaining_writer() {
    for dedicated in [false, true] {
        let (db, root) = setup();
        let revision = revision(&db, &root, dedicated);
        let pr = "https://github.com/spinyfin/mono/pull/42";
        let attempt = db
            .insert_conflict_resolution_with_source(
                crate::ConflictResolutionInsertInput {
                    product_id: revision.product_id.clone(),
                    work_item_id: root.clone(),
                    pr_url: pr.into(),
                    pr_number: 42,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some("base-done".into()),
                    head_sha_before: Some("head-done".into()),
                },
                crate::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION,
            )
            .unwrap()
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE work_item_id = ?1",
                [&revision.id],
            )
            .unwrap();
        db.update_work_item(
            &revision.id,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            matches!(
                db.clear_resolved_pr_signal(&root, pr, false).unwrap(),
                crate::ClearResolvedSignal::Applied(_)
            ),
            "done revision must settle a queue conflict even before its writer record settles"
        );
        assert_eq!(
            db.get_conflict_resolution(&attempt.id).unwrap().unwrap().status,
            "succeeded"
        );
    }
}

