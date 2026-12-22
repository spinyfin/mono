use super::*;
use crate::WorkDbTestCreators;

fn rejected(db: &WorkDb, id: &str, head: Option<&str>) {
    db.record_merge_intent(id, PR, Some("original")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = '1' WHERE work_item_id = ?1",
            [id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(id, PR, "merge_conflict", 2, head)
        .unwrap();
}

fn assert_conflict_dequeue_stays_cleared_after_replay(db: &WorkDb, product: &str, id: &str, head: Option<&str>) {
    db.note_merge_intent_left_queue_at_head(id, PR, "merge_conflict", 2, head)
        .unwrap();
    let (reason, at, pr, sha): (Option<String>, Option<i64>, Option<String>, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT github_dequeue_reason, github_dequeue_at, github_dequeue_pr_url, github_dequeue_head_sha
             FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!((reason, at, pr, sha), (None, None, None, None));
    assert_ne!(
        get_chore(db, product, id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_conflict")
    );
}

#[test]
fn clean_replacement_head_reconciles_rejection_and_schedules_review() {
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "recovered-request");
    rejected(&db, &id, Some("original"));
    let before = get_chore(&db, &product, &id);
    capture("rejection-before", &before, &[]);
    assert_eq!(before.merge_blocking_state.unwrap().next_actor.as_deref(), Some("boss"));

    poll(&db, &id, "success", "replacement");
    let after = get_chore(&db, &product, &id);
    capture("rejection-after", &after, &[]);
    assert!(after.merge_intent.unwrap().is_active());
    assert!(after.merge_blocking_state.is_none());
    assert_ne!(after.review_section, Some(ReviewSection::Blocked));
    assert_eq!(after.ai_review_state.as_deref(), Some("not_reviewed"));
    let merge = after.merge_popover_status.unwrap();
    assert_eq!(merge.next_actor.as_deref(), Some("boss"));
    assert!(merge.detail.contains("review admission") || merge.detail.contains("scheduling AI review"));
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|c| c.task_id == id)
    );
    let conn = db.connect().unwrap();
    let causes: (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT t.github_dequeue_reason, mi.last_dequeue_reason FROM tasks t
         JOIN merge_intents mi ON mi.work_item_id = t.id WHERE t.id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(causes, (None, None));
    drop(conn);
    mark_head_reviewed_clean_at(&db, &id, "replacement");
    assert!(db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty());
    assert!(get_chore(&db, &product, &id).ready_for_review);
}

#[test]
fn same_head_and_unknown_mergeability_do_not_clear_queue_conflicts() {
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "queue-conflict-boundaries");
    rejected(&db, &id, Some("original"));
    poll(&db, &id, "success", "original");
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_some());
    db.update_task_pr_poll_state(
        &id,
        crate::PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "unknown",
            pr_head_sha: Some("replacement"),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_some());
    poll(&db, &id, "success", "replacement");
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_none());
}

#[test]
fn legacy_dequeue_needs_a_recorded_repair_after_the_rejection() {
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "legacy-rejection");
    rejected(&db, &id, None);
    poll(&db, &id, "success", "replacement");
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_some());
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions
        (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status,
         head_sha_after, created_at, finished_at, event_source)
        VALUES ('mechanical-repair', ?1, ?2, ?3, 2143, 'feature', 'main', 'succeeded',
                'replacement', '1', '1', 'ci_merge_rebase')",
            rusqlite::params![id, product, PR],
        )
        .unwrap();
    poll(&db, &id, "success", "replacement");
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_some());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE conflict_resolutions SET finished_at = '3' WHERE id = 'mechanical-repair'",
            [],
        )
        .unwrap();
    poll(&db, &id, "success", "replacement");
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_none());
    // The intent retains its dequeue watermark, so timeline replay cannot
    // resurrect the rejection while review admission is pending.
    db.note_merge_intent_left_queue_at_head(&id, PR, "merge_conflict", 2, None)
        .unwrap();
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_none());
}

#[test]
fn ended_undelivered_conflict_revision_in_review_is_retired_without_hiding_delivery() {
    for (run_status, published, should_retire) in [
        ("failed", false, true),
        ("abandoned", false, true),
        ("completed", false, false),
        ("failed", true, false),
        ("running", false, false),
    ] {
        let db = test_db();
        let (product, id) = seed_review_chore(&db, "moot-conflict-revision");
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&id)
                    .description("Resolve conflict")
                    .created_via("merge-conflict:ended")
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = ?2, pr_head_after = ?3 WHERE work_item_id = ?1",
            rusqlite::params![revision.id, run_status, published.then_some("published")],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
            .unwrap();
        conn.execute("INSERT INTO conflict_resolutions
            (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, revision_task_id, created_at)
            VALUES ('ended', ?1, ?2, ?3, 2143, 'feature', 'main', 'failed', ?4, '1')",
            rusqlite::params![id, product, PR, revision.id]).unwrap();
        drop(conn);
        if run_status == "failed" && !published {
            let mut shown_revision = revision.clone();
            shown_revision.status = TaskStatus::InReview;
            capture("revision-before", &get_chore(&db, &product, &id), &[shown_revision]);
        }
        assert_eq!(
            db.open_conflict_revisions_of_ended_attempts(&id)
                .unwrap()
                .contains(&revision.id),
            should_retire
        );
        let retired = db
            .close_moot_revision_task(
                &revision.id,
                crate::ArchiveProvenance::new(
                    crate::ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
                    "clean replacement head superseded the failed repair",
                ),
            )
            .unwrap();
        assert_eq!(retired.is_some(), should_retire);
        let card = get_chore(&db, &product, &id);
        if run_status == "failed" && !published {
            capture("revision-after", &card, &[]);
        }
        assert_eq!(card.has_in_progress_revision, run_status == "running");
    }
}

#[test]
fn trigger_ended_merge_request_clears_conflict_dequeue_without_new_head() {
    // 1. Trigger via `merge_intents_follow_task` (parking the item) with no new head.
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "trigger-ended-park");
    rejected(&db, &id, Some("original"));
    assert_eq!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("resolving_conflict")
    );

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '10' WHERE id = ?1", [&id])
        .unwrap();

    let conn = db.connect().unwrap();
    let (task_reason, intent_status, watermark): (Option<String>, String, Option<i64>) = conn
        .query_row(
            "SELECT t.github_dequeue_reason, mi.status, mi.last_dequeue_at
             FROM tasks t JOIN merge_intents mi ON mi.work_item_id = t.id WHERE t.id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(task_reason, None);
    assert_eq!(intent_status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(watermark, Some(2), "replay watermark must be preserved");
    drop(conn);

    let after = get_chore(&db, &product, &id);
    assert_ne!(
        after.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some("queue_rejected_conflict")
    );
    assert_conflict_dequeue_stays_cleared_after_replay(&db, &product, &id, Some("original"));

    // 2. Trigger via `merge_intents_end_on_revision` (non-remediation revision) with no new head.
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "trigger-ended-revision");
    rejected(&db, &id, Some("original"));
    db.create_revision(
        boss_protocol::CreateRevisionInput::builder()
            .parent_task_id(&id)
            .description("Address review feedback")
            .created_via("human")
            .build(),
        &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
    )
    .unwrap();
    let conn = db.connect().unwrap();
    let (task_reason, intent_status, watermark): (Option<String>, String, Option<i64>) = conn
        .query_row(
            "SELECT t.github_dequeue_reason, mi.status, mi.last_dequeue_at
             FROM tasks t JOIN merge_intents mi ON mi.work_item_id = t.id WHERE t.id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(task_reason, None);
    assert_eq!(intent_status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(watermark, Some(2));
    drop(conn);
    assert_ne!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_conflict")
    );
    assert_conflict_dequeue_stays_cleared_after_replay(&db, &product, &id, Some("original"));

    let ended_at: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT CAST(ended_at AS INTEGER) FROM merge_intents WHERE work_item_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&id, PR, "merge_conflict", ended_at + 1, Some("original"))
        .unwrap();
    let later: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT github_dequeue_reason FROM tasks WHERE id = ?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(later.as_deref(), Some("merge_conflict"));
    assert_eq!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_conflict")
    );
}

#[test]
fn clear_dequeue_migration_backfills_ended_rows_and_reconcile_clears_orphan_intent_reason() {
    // Pre-existing row already in ended state before migration runs.
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "backfill-ended-dequeue");
    rejected(&db, &id, Some("original"));
    let conn = db.connect().unwrap();
    conn.execute_batch("DROP TRIGGER IF EXISTS merge_intents_clear_dequeue_on_end;")
        .unwrap();
    conn.execute(
        "UPDATE merge_intents SET status = 'invalidated', ended_at = '5' WHERE work_item_id = ?1",
        [&id],
    )
    .unwrap();
    let before_reason: Option<String> = conn
        .query_row("SELECT github_dequeue_reason FROM tasks WHERE id = ?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before_reason.as_deref(), Some("merge_conflict"));

    crate::merge_intent::migrate_clear_dequeue_on_end(&conn).unwrap();
    let (after_reason, watermark): (Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT t.github_dequeue_reason, mi.last_dequeue_at
             FROM tasks t JOIN merge_intents mi ON mi.work_item_id = t.id WHERE t.id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(after_reason, None);
    assert_eq!(watermark, Some(2));
    drop(conn);
    assert_conflict_dequeue_stays_cleared_after_replay(&db, &product, &id, Some("original"));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET last_dequeue_at = NULL WHERE work_item_id = ?1",
            [&id],
        )
        .unwrap();
    assert_conflict_dequeue_stays_cleared_after_replay(&db, &product, &id, Some("original"));

    // Orphan intent.last_dequeue_reason when tasks.github_dequeue_reason is already NULL.
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "orphan-intent-reason");
    rejected(&db, &id, Some("original"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET github_dequeue_reason = NULL, github_dequeue_pr_url = NULL,
                              github_dequeue_at = NULL, github_dequeue_head_sha = NULL
             WHERE id = ?1",
            [&id],
        )
        .unwrap();
    poll(&db, &id, "success", "replacement");
    let intent_reason: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT last_dequeue_reason FROM merge_intents WHERE work_item_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(intent_reason, None);
    assert!(get_chore(&db, &product, &id).merge_blocking_state.is_none());
}

#[test]
fn deferred_conflict_with_lapsed_or_invalidated_intent_agrees_between_subtitle_and_popover() {
    for status in [
        boss_protocol::MERGE_INTENT_LAPSED,
        boss_protocol::MERGE_INTENT_INVALIDATED,
    ] {
        let mut task = Task::builder()
            .id("card")
            .product_id("product")
            .name("PR with deferred conflict")
            .description("")
            .created_at("1")
            .updated_at("1")
            .kind(TaskKind::Chore)
            .status(TaskStatus::InReview)
            .pr_url(PR)
            .pr_mergeable_state("conflicting")
            .conflict_resolution_deferred(true)
            .merge_intent(
                boss_protocol::MergeIntent::builder()
                    .id("intent-1")
                    .work_item_id("card")
                    .pr_url(PR)
                    .status(status)
                    .reason(boss_protocol::MERGE_INTENT_REASON_ATTEMPT_ENDED)
                    .detail("Merge request ended. Merge again to retry.")
                    .requested_at("1")
                    .build(),
            )
            .build();
        let signals = MergeBlockingSignals {
            pr_head_sha: Some("head-1".to_owned()),
            ..MergeBlockingSignals::default()
        };
        crate::merge_blocking::project(&mut task, Some(&signals));
        let subtitle = task
            .merge_blocking_state
            .as_deref()
            .expect("deferred conflict should project a blocking state");
        let popover = crate::merge_popover::resolve(&task, None);
        assert_eq!(subtitle.kind, "conflict", "status={status}");
        assert_eq!(
            subtitle.status_line, "Pull request has merge conflicts; resolution waits for a merge request",
            "status={status}"
        );
        assert_eq!(
            popover.summary, "Merge: waiting to resolve conflicts",
            "status={status}"
        );
        assert_eq!(popover.tone, "neutral", "status={status}");
    }

    // By contrast, a pending owner decision (`needs_review`) still outranks
    // a deferred conflict in both projections.
    let mut needs_review = Task::builder()
        .id("card")
        .product_id("product")
        .name("PR needing review")
        .description("")
        .created_at("1")
        .updated_at("1")
        .kind(TaskKind::Chore)
        .status(TaskStatus::InReview)
        .pr_url(PR)
        .pr_mergeable_state("conflicting")
        .conflict_resolution_deferred(true)
        .merge_intent(
            boss_protocol::MergeIntent::builder()
                .id("intent-2")
                .work_item_id("card")
                .pr_url(PR)
                .status(boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
                .reason(boss_protocol::MERGE_INTENT_REASON_CI_FIX_DECLINED)
                .detail("Review the fix before merging.")
                .requested_at("1")
                .build(),
        )
        .build();
    crate::merge_blocking::project(&mut needs_review, Some(&MergeBlockingSignals::default()));
    let subtitle = needs_review.merge_blocking_state.as_deref().unwrap();
    let popover = crate::merge_popover::resolve(&needs_review, None);
    assert_eq!(subtitle.kind, "merge_blocked");
    assert_eq!(popover.summary, "Merge: review needed");
    assert_eq!(popover.tone, "attention");
}

#[test]
fn auto_merge_card_without_active_intent_gets_pending_review_admission_lookup() {
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "auto-merge-admission");
    db.update_task_pr_poll_state(
        &id,
        crate::PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-auto"),
            merge_queue_state: Some("auto_merge_enabled"),
            ..Default::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches
             (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at, generation)
             VALUES ('batch-failed', ?1, 'base-main', '{}', '1', 'pre_merge', 2143, ?2, 'failed', 'head-auto', '1', 1)",
            rusqlite::params![id, PR],
        )
        .unwrap();

    let card = get_chore(&db, &product, &id);
    assert!(card.merge_intent.is_none());
    assert_eq!(card.merge_queue_state.as_deref(), Some("auto_merge_enabled"));
    let popover = card.merge_popover_status.expect("popover should be attached");
    assert_eq!(popover.next_actor.as_deref(), Some("boss"));
    assert!(
        popover.detail.contains("review admission") || popover.detail.contains("scheduling AI review"),
        "unexpected popover detail: {} / {}",
        popover.summary,
        popover.detail
    );
}

#[test]
fn trigger_ended_merge_request_preserves_failed_checks_dequeue() {
    // The end trigger reconciles stale merge-conflict state only. A
    // failed-checks queue departure is still valid without a new head, so the
    // badge must survive a trigger-driven ending.
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "trigger-ended-failed-checks");
    db.record_merge_intent(&id, PR, Some("original")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = '1' WHERE work_item_id = ?1",
            [&id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &id,
        PR,
        "failed_checks",
        2,
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    )
    .unwrap();
    assert_eq!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_ci")
    );

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '10' WHERE id = ?1", [&id])
        .unwrap();

    let conn = db.connect().unwrap();
    let (task_reason, intent_status): (Option<String>, String) = conn
        .query_row(
            "SELECT t.github_dequeue_reason, mi.status
             FROM tasks t JOIN merge_intents mi ON mi.work_item_id = t.id WHERE t.id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(task_reason.as_deref(), Some("failed_checks"));
    assert_eq!(intent_status, boss_protocol::MERGE_INTENT_INVALIDATED);
    drop(conn);
    assert_eq!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_ci")
    );
}

#[test]
fn end_reconciliation_kill_switch_restores_previous_trigger_and_revision_behaviour() {
    let db = test_db();
    db.set_merge_intent_end_reconciliation(false).unwrap();
    let (product, id) = seed_review_chore(&db, "reconcile-kill-switch");
    rejected(&db, &id, Some("original"));

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '10' WHERE id = ?1", [&id])
        .unwrap();
    let task_reason: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT github_dequeue_reason FROM tasks WHERE id = ?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        task_reason.as_deref(),
        Some("merge_conflict"),
        "kill switch must leave the conflict departure in place"
    );

    // Replay suppression belongs to the same reconciliation: with it off,
    // an ended request no longer hides a replayed merge-conflict departure.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET github_dequeue_reason = NULL, github_dequeue_pr_url = NULL,
                              github_dequeue_at = NULL, github_dequeue_head_sha = NULL
             WHERE id = ?1",
            [&id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&id, PR, "merge_conflict", 2, Some("original"))
        .unwrap();
    let replayed: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT github_dequeue_reason FROM tasks WHERE id = ?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(replayed.as_deref(), Some("merge_conflict"));

    // The same switch restores the old refusal to retire an in_review
    // conflict-fix revision whose implementation failed without publishing.
    let revision = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Resolve conflict")
                .created_via("merge-conflict:ended")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&revision.id)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
        [&revision.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
        .unwrap();
    conn.execute(
        "INSERT INTO conflict_resolutions
        (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, revision_task_id, created_at)
        VALUES ('ended', ?1, ?2, ?3, 2143, 'feature', 'main', 'failed', ?4, '1')",
        rusqlite::params![id, product, PR, revision.id],
    )
    .unwrap();
    drop(conn);
    assert!(
        !db.open_conflict_revisions_of_ended_attempts(&id)
            .unwrap()
            .contains(&revision.id)
    );
    assert!(
        db.close_moot_revision_task(
            &revision.id,
            crate::ArchiveProvenance::new(
                crate::ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
                "test retired revision",
            ),
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn end_reconciliation_kill_switch_leaves_replacement_head_conflict_state() {
    let db = test_db();
    db.set_merge_intent_end_reconciliation(false).unwrap();
    // Off so the rejection stays visible on the card.
    db.set_merge_conflict_engine_owned(false).unwrap();
    let (product, id) = seed_review_chore(&db, "reconcile-replacement-head-off");
    rejected(&db, &id, Some("original"));
    poll(&db, &id, "success", "replacement");
    assert_eq!(
        get_chore(&db, &product, &id)
            .merge_blocking_state
            .as_ref()
            .map(|s| s.kind.as_str()),
        Some("queue_rejected_conflict"),
        "kill switch must leave the replacement-head conflict reconciliation off"
    );
}

#[test]
fn standing_request_readmission_kill_switch_restores_previous_admission() {
    let db = test_db();
    let (_product, id) = seed_review_chore(&db, "readmission-kill-switch");
    rejected(&db, &id, Some("original"));
    poll(&db, &id, "success", "replacement");
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|c| c.task_id == id)
    );

    db.set_merge_review_standing_request_readmission(false).unwrap();
    assert!(
        !db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|c| c.task_id == id),
        "kill switch must stop the standing-request readmission arm"
    );

    db.set_merge_review_standing_request_readmission(true).unwrap();
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission()
            .unwrap()
            .iter()
            .any(|c| c.task_id == id)
    );
}

fn capture(name: &str, task: &Task, revisions: &[Task]) {
    if let Ok(output) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        let path = std::path::Path::new(&output).join(format!("{name}.json"));
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "caption": name, "task": task, "revisions": revisions,
            }))
            .unwrap(),
        )
        .unwrap();
    }
}
