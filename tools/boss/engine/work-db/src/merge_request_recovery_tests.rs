use super::*;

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

#[test]
fn clean_replacement_head_reconciles_rejection_and_schedules_review() {
    let db = test_db();
    let (product, id) = seed_review_chore(&db, "recovered-request");
    rejected(&db, &id, Some("original"));
    let before = get_chore(&db, &product, &id);
    capture("rejection-before", &before, &[]);
    assert_eq!(
        before.merge_blocking_state.unwrap().next_actor.as_deref(),
        Some("human")
    );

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
