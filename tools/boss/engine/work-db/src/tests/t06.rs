use super::*;
use crate::task_status_audit::WriteAttribution;

#[test]
fn list_engine_attempts_zero_limit_does_not_query_attempt_tables() {
    let (_dir, path) = disk_db_path("zero-limit-engine-attempts");
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "DROP TABLE conflict_resolutions;
             DROP TABLE ci_remediations;
             DROP TABLE IF EXISTS rebase_attempts;",
        )
        .unwrap();

    let attempts = db.list_engine_attempts(&[], None, &[], None, Some(0)).unwrap();
    assert!(attempts.is_empty());
    // A positive limit still queries the missing tables.
    assert!(db.list_engine_attempts(&[], None, &[], None, Some(1)).is_err());
}

/// `retry_ci_remediation_for_work_item` always zeroes the
/// `ci_attempts_used` counter, and additionally flips the parent
/// from `blocked: ci_failure_exhausted` back to `in_review` when
/// that's where the parent was. The matching
/// `task_blocked_signals` row is also cleared.
#[test]
fn retry_ci_remediation_resets_counter_and_unblocks_exhausted_parent() {
    let (_dir, path) = disk_db_path("ci-retry-resets");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "chore-retry");
    let pr_url = "https://github.com/foo/bar/pull/200".to_owned();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.increment_ci_attempts_used(&chore.id).unwrap();
    db.increment_ci_attempts_used(&chore.id).unwrap();
    db.increment_ci_attempts_used(&chore.id).unwrap();
    db.mark_chore_blocked_ci_failure_exhausted(&chore.id, &pr_url).unwrap();

    let (snapshot, was_exhausted) = db
        .retry_ci_remediation_for_work_item(&chore.id)
        .unwrap()
        .expect("work item exists");
    assert!(was_exhausted);
    assert_eq!(snapshot.used, 0);
    // After unblock the parent should no longer be blocked.
    assert_eq!(snapshot.blocked_reason, None);

    {
        let conn = db.connect().unwrap();
        let (status, blocked_reason): (String, Option<String>) = conn
            .query_row(
                "SELECT status, blocked_reason FROM tasks WHERE id = ?1",
                rusqlite::params![chore.id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .unwrap();
        assert_eq!(status, "in_review");
        assert_eq!(blocked_reason, None);
        // The matching blocked-signal row must be cleared.
        let cleared: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_blocked_signals
                      WHERE work_item_id = ?1
                        AND reason = 'ci_failure_exhausted'
                        AND cleared_at IS NULL",
                rusqlite::params![chore.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cleared, 0);
    }

    // Second call: counter is already zero and the parent is
    // already in_review, so was_exhausted is false.
    let (snapshot, was_exhausted) = db
        .retry_ci_remediation_for_work_item(&chore.id)
        .unwrap()
        .expect("work item exists");
    assert!(!was_exhausted);
    assert_eq!(snapshot.used, 0);

    // Unknown work item → Ok(None).
    assert!(
        db.retry_ci_remediation_for_work_item("chr_does_not_exist")
            .unwrap()
            .is_none()
    );

    let _ = std::fs::remove_file(path);
}

/// `list_engine_attempts` unions the three subsystems with a
/// `kind` discriminator, applies the `kinds` filter when present,
/// and orders by `created_at DESC`.
#[test]
fn list_engine_attempts_unions_three_subsystems_with_kind_filter() {
    let (_dir, path) = disk_db_path("list-engine-attempts");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "chore-attempts");
    let pr_url = "https://github.com/foo/bar/pull/300".to_owned();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    // CI remediation row.
    let ci = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.clone(),
            pr_number: 300,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    // Conflict resolution row.
    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.clone(),
            pr_number: 300,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .unwrap();
    // Unfiltered → both rows, ordered by created_at DESC.
    let unfiltered = db.list_engine_attempts(&[], None, &[], None, None).unwrap();
    // ci was inserted second, so it should be first.
    assert_eq!(unfiltered.len(), 2);
    let kinds: Vec<&str> = unfiltered.iter().map(|r| r.kind.as_str()).collect();
    assert!(kinds.contains(&"ci"));
    assert!(kinds.contains(&"conflict"));
    // Filter to only `ci`.
    let only_ci = db.list_engine_attempts(&["ci".into()], None, &[], None, None).unwrap();
    assert_eq!(only_ci.len(), 1);
    assert_eq!(only_ci[0].kind, "ci");
    assert_eq!(only_ci[0].id, ci.id);
    // ci rows expose `attempt_kind` under `extra`.
    assert_eq!(only_ci[0].extra.get("attempt_kind").map(String::as_str), Some("fix"));
    // Filter to only `conflict`.
    let only_conflict = db
        .list_engine_attempts(&["conflict".into()], None, &[], None, None)
        .unwrap();
    assert_eq!(only_conflict.len(), 1);
    assert_eq!(only_conflict[0].kind, "conflict");
    assert_eq!(only_conflict[0].id, crz.id);
    // Filter to `rebase`: the table doesn't exist in this fixture,
    // so the result must be empty (no panic).
    let only_rebase = db
        .list_engine_attempts(&["rebase".into()], None, &[], None, None)
        .unwrap();
    assert!(only_rebase.is_empty());
    // Limit honoured.
    let capped = db.list_engine_attempts(&[], None, &[], None, Some(1)).unwrap();
    assert_eq!(capped.len(), 1);

    let _ = std::fs::remove_file(path);
}

/// Transitioning a chore out of `blocked` must clear `blocked_reason`
/// and `blocked_attempt_id` even when the patch does not explicitly
/// include those fields. Covers the human-unblock path
/// (`update_work_item`) as the belt-and-suspenders invariant.
#[test]
fn unblock_via_update_clears_blocked_reason_and_attempt_id() {
    let path = temp_db_path("unblock-clears-blocked-fields");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");

    // Simulate the engine having set blocked fields directly.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure', \
                 blocked_attempt_id = 'cir_test123' WHERE id = ?1",
            rusqlite::params![chore.id],
        )
        .unwrap();
    }

    // Human (or engine) flips status to in_review without touching blocked fields.
    let updated = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

    let task = match updated {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert!(
        task.blocked_reason.is_none(),
        "blocked_reason must be NULL after unblock; got {:?}",
        task.blocked_reason
    );
    assert!(
        task.blocked_attempt_id.is_none(),
        "blocked_attempt_id must be NULL after unblock; got {:?}",
        task.blocked_attempt_id
    );

    let _ = std::fs::remove_file(path);
}

/// `blocked_reason` renders as a short pill label — a value longer than
/// `BLOCKED_REASON_MAX_GRAPHEMES` is rejected up front, before any row is
/// touched, with a message that names `blocked_detail` as the
/// alternative. Covers the engine RPC write path directly (not just the
/// CLI), so every client inherits the length limit.
#[test]
fn blocked_reason_over_length_limit_is_rejected() {
    let path = temp_db_path("blocked-reason-over-limit");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");

    let too_long = "FUTURE — deferred scope per design doc; requires explicit operator approval to start";
    // 84 graphemes — see `BLOCKED_REASON_MAX_GRAPHEMES`'s doc comment in
    // `updates.rs`, which measured this exact string against the pill's
    // rendered truncation point.
    assert_eq!(
        too_long.chars().count(),
        84,
        "fixture string must match the documented measurement"
    );

    let err = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some(too_long.to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("too long"), "error should explain why: {message}");
    assert!(
        message.contains("blocked-detail") || message.contains("blocked_detail"),
        "error should name the alternative field: {message}"
    );

    // Nothing was written: the row is untouched.
    let conn = db.connect().unwrap();
    let (status, blocked_reason): (String, Option<String>) = conn
        .query_row(
            "SELECT status, blocked_reason FROM tasks WHERE id = ?1",
            rusqlite::params![chore.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "todo");
    assert_eq!(blocked_reason, None);

    let _ = std::fs::remove_file(path);
}

/// The canonical short custom tag from the chore brief (`🚧 Future`, an
/// emoji plus a word) must cost far fewer than the limit when measured in
/// graphemes, and must be accepted.
#[test]
fn blocked_reason_short_custom_tag_with_emoji_succeeds() {
    let path = temp_db_path("blocked-reason-emoji-tag");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");

    let updated = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some("🚧 Future".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let task = match updated {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.blocked_reason.as_deref(), Some("🚧 Future"));

    let _ = std::fs::remove_file(path);
}

/// Validation applies to writes, not reads: a row that already carries an
/// over-long `blocked_reason` (grandfathered from before this limit
/// existed) must still load, and updating an unrelated field on it must
/// still succeed — the pre-existing value is never re-validated.
#[test]
fn updating_unrelated_field_succeeds_despite_preexisting_over_long_blocked_reason() {
    let path = temp_db_path("blocked-reason-preexisting-over-limit");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");
    let too_long = "FUTURE — deferred scope per design doc; requires explicit operator approval to start";

    // Simulate a grandfathered row: written directly, bypassing the
    // engine's validated write path (as if it predates this limit).
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
            rusqlite::params![chore.id, too_long],
        )
        .unwrap();
    }

    let updated = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                priority: Some("high".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let task = match updated {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.priority, "high");
    assert_eq!(
        task.blocked_reason.as_deref(),
        Some(too_long),
        "pre-existing over-long blocked_reason must survive an unrelated-field update untouched"
    );

    let _ = std::fs::remove_file(path);
}

/// `blocked_detail` cannot be set without an accompanying (or
/// already-present) `blocked_reason` — rejected rather than silently
/// dropped, so a caller who forgot `--blocked-reason` finds out.
#[test]
fn blocked_detail_without_blocked_reason_is_rejected() {
    let path = temp_db_path("blocked-detail-no-reason");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");

    let err = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_detail: Some("deferred scope per design doc".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("blocked_detail"),
        "error should mention blocked_detail: {err}"
    );

    let _ = std::fs::remove_file(path);
}

/// Clearing `blocked_reason` (explicitly, or by moving the status off
/// `blocked`) clears `blocked_detail` alongside it — a detail can't
/// outlive its label. This is the "handle" branch, distinct from the
/// reject-on-set-without-reason case above: nothing here was explicitly
/// asked to be *set* on this patch, so silently clearing is correct.
#[test]
fn blocked_detail_cleared_when_blocked_reason_cleared() {
    let path = temp_db_path("blocked-detail-cleared-with-reason");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");

    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("ci_failure".into()),
            blocked_detail: Some("waiting on a flaky integration suite".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let updated = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                blocked_reason: Some(String::new()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let task = match updated {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.blocked_reason, None);
    assert_eq!(task.blocked_detail, None, "detail must not outlive its cleared reason");

    let _ = std::fs::remove_file(path);
}

/// `blocked_detail` is stored and returned byte-for-byte verbatim
/// alongside `blocked_reason` — no title-casing, no truncation,
/// identifiers preserved exactly.
#[test]
fn blocked_detail_round_trips_verbatim_with_blocked_reason() {
    let path = temp_db_path("blocked-detail-round-trip");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:example/repo.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "C");
    let detail = "deferred scope per design doc; requires explicit operator approval (pr_created, review_verdict)";

    let updated = db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some("🚧 Future".into()),
                blocked_detail: Some(detail.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let task = match updated {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.blocked_reason.as_deref(), Some("🚧 Future"));
    assert_eq!(task.blocked_detail.as_deref(), Some(detail));

    // Re-fetch through query_task to confirm the extended mapper (the one
    // `get_work_item` / `boss task show` use) reads the new column too.
    let refetched = db.get_work_item(&chore.id).unwrap();
    let task = match refetched {
        WorkItem::Chore(t) => t,
        other => panic!("expected Chore, got {other:?}"),
    };
    assert_eq!(task.blocked_detail.as_deref(), Some(detail));

    let _ = std::fs::remove_file(path);
}

#[test]
fn get_live_execution_returns_waiting_human_execution_for_work_item() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("live-exec")).unwrap();
    let (_, chore_id, exec_a_id) = make_waiting_human_chore(&db, "live-exec");

    // A second ready execution for the same chore (as would be created by
    // the orphan sweep).
    let exec_b = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:foo/bar.git")
                .build(),
        )
        .unwrap();

    // exec_b should see exec_a as live.
    let live = db.get_live_execution_for_work_item(&chore_id, &exec_b.id).unwrap();
    assert!(live.is_some(), "exec_a should appear as live");
    assert_eq!(live.unwrap().id, exec_a_id);
}

#[test]
fn get_live_execution_excludes_specified_id() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("live-exec-exclude")).unwrap();
    let (_, chore_id, exec_a_id) = make_waiting_human_chore(&db, "live-exec-exclude");

    // Querying with exec_a as the exclude_id should return None.
    let live = db.get_live_execution_for_work_item(&chore_id, &exec_a_id).unwrap();
    assert!(live.is_none(), "should not return the excluded execution itself");
}

#[test]
fn get_live_execution_returns_none_when_all_executions_are_terminal() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("live-exec-terminal")).unwrap();
    let (_, chore_id, exec_a_id) = make_waiting_human_chore(&db, "live-exec-terminal");

    // Manually abandon exec_a.
    db.mark_execution_redundant(&exec_a_id).unwrap();

    let exec_b = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:foo/bar.git")
                .build(),
        )
        .unwrap();

    let live = db.get_live_execution_for_work_item(&chore_id, &exec_b.id).unwrap();
    assert!(
        live.is_none(),
        "no live execution should remain after exec_a is abandoned"
    );
}

#[test]
fn mark_execution_redundant_sets_status_abandoned() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("mark-redundant")).unwrap();
    let (_, _, exec_a_id) = make_waiting_human_chore(&db, "mark-redundant");

    db.mark_execution_redundant(&exec_a_id).unwrap();

    let exec = db.get_execution(&exec_a_id).unwrap();
    assert_eq!(exec.status, ExecutionStatus::Abandoned);
    assert!(exec.finished_at.is_some(), "finished_at must be set");
}

#[test]
fn list_recently_terminal_finds_abandoned_exec_for_active_chore() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("late-pr-list")).unwrap();
    let (_, chore_id, exec_id) = make_abandoned_chore_with_workspace(&db, "late-pr-list");

    let candidates = db.list_recently_terminal_executions_pending_pr_detection(3600).unwrap();
    assert_eq!(candidates.len(), 1, "should find one late PR candidate");
    assert_eq!(candidates[0].execution_id, exec_id);
    assert_eq!(candidates[0].work_item_id, chore_id);
}

#[test]
fn list_recently_terminal_excludes_chore_with_pr_url_already_set() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("late-pr-list-has-pr")).unwrap();
    let (_, chore_id, _) = make_abandoned_chore_with_workspace(&db, "late-pr-list-has-pr");

    // Manually bind a pr_url to the task.
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/foo/bar/pull/1".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let candidates = db.list_recently_terminal_executions_pending_pr_detection(3600).unwrap();
    assert!(
        candidates.is_empty(),
        "chore already has pr_url — should not appear as candidate"
    );
}

#[test]
fn bind_pr_to_active_task_transitions_to_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("bind-pr-active")).unwrap();
    let (_, chore_id, exec_id) = make_abandoned_chore_with_workspace(&db, "bind-pr-active");

    let updated = db
        .bind_pr_to_active_task_from_terminal_execution(&chore_id, "https://github.com/foo/bar/pull/99")
        .unwrap();
    assert!(updated, "should return true on first bind");

    let task = match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore or task, got {other:?}"),
    };
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.pr_url.as_deref(), Some("https://github.com/foo/bar/pull/99"));

    // Execution itself should still be abandoned (not touched by bind).
    let exec = db.get_execution(&exec_id).unwrap();
    assert_eq!(exec.status, ExecutionStatus::Abandoned);
}

#[test]
fn bind_pr_to_active_task_is_idempotent_when_already_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("bind-pr-idempotent")).unwrap();
    let (_, chore_id, _) = make_abandoned_chore_with_workspace(&db, "bind-pr-idempotent");

    let first = db
        .bind_pr_to_active_task_from_terminal_execution(&chore_id, "https://github.com/foo/bar/pull/99")
        .unwrap();
    assert!(first);

    let second = db
        .bind_pr_to_active_task_from_terminal_execution(&chore_id, "https://github.com/foo/bar/pull/99")
        .unwrap();
    assert!(!second, "should return false when task is already past active");
}

#[test]
fn fresh_db_has_parent_task_id_column_and_index() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-schema-fresh")).unwrap();
    let conn = db.connect().unwrap();

    let cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(tasks)").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    };
    assert!(
        cols.contains(&"parent_task_id".to_owned()),
        "tasks table must have parent_task_id column after fresh init; columns = {cols:?}"
    );

    let retired: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_tasks_parent_task_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        retired, 0,
        "idx_tasks_parent_task_id is superseded by idx_tasks_parent_kind_id"
    );

    let covering: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_tasks_parent_kind_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(covering, 1, "idx_tasks_parent_kind_id must exist after fresh init");
}

#[test]
fn fresh_db_has_prefer_is_soft_column() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-schema-exec")).unwrap();
    let conn = db.connect().unwrap();

    let cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(work_executions)").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    };
    assert!(
        cols.contains(&"prefer_is_soft".to_owned()),
        "work_executions must have prefer_is_soft after fresh init; columns = {cols:?}"
    );
}

#[test]
fn chain_root_returns_self_for_non_revision_task() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-root-self")).unwrap();
    let product_id = make_revision_product(&db, "chain-root-self");
    let chore_id = make_chore_root(&db, &product_id, "self");
    let conn = db.connect().unwrap();
    let root = chain_root(&conn, &chore_id).unwrap();
    assert_eq!(root, chore_id, "chain_root of a non-revision task must return itself");
}

#[test]
fn chain_root_walks_single_link() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-root-single")).unwrap();
    let product_id = make_revision_product(&db, "chain-root-single");
    let chore_id = make_chore_root(&db, &product_id, "root");
    let revision_id = insert_revision_row(&db, &product_id, &chore_id);

    let conn = db.connect().unwrap();
    let root = chain_root(&conn, &revision_id).unwrap();
    assert_eq!(
        root, chore_id,
        "chain_root of a single-link revision must return the parent chore"
    );
}

#[test]
fn chain_root_walks_multi_link_chain() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-root-multi")).unwrap();
    let product_id = make_revision_product(&db, "chain-root-multi");
    let chore_id = make_chore_root(&db, &product_id, "root");
    // R1 → chore
    let r1_id = insert_revision_row(&db, &product_id, &chore_id);
    // R2 → R1 (revision of a revision, flat continuation per OQ2)
    let r2_id = insert_revision_row(&db, &product_id, &r1_id);
    // R3 → R2
    let r3_id = insert_revision_row(&db, &product_id, &r2_id);

    let conn = db.connect().unwrap();
    for (label, id) in [("R1", &r1_id), ("R2", &r2_id), ("R3", &r3_id)] {
        let root = chain_root(&conn, id).unwrap();
        assert_eq!(
            root, chore_id,
            "{label}: chain_root must reach the originating non-revision task"
        );
    }
}

// ── review_cycle_root_id (2026-07-01 revision-review experiment) ─────────

#[test]
fn review_cycle_root_id_returns_self_for_non_revision_task() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cycle-root-self")).unwrap();
    let product_id = make_revision_product(&db, "cycle-root-self");
    let chore_id = make_chore_root(&db, &product_id, "self");
    assert_eq!(
        db.review_cycle_root_id(&chore_id),
        chore_id,
        "a non-revision task must be its own review-cycle root"
    );
}

#[test]
fn review_cycle_root_id_walks_revision_chain_to_chore() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cycle-root-single")).unwrap();
    let product_id = make_revision_product(&db, "cycle-root-single");
    let chore_id = make_chore_root(&db, &product_id, "root");
    let revision_id = insert_revision_row(&db, &product_id, &chore_id);
    assert_eq!(
        db.review_cycle_root_id(&revision_id),
        chore_id,
        "a revision's review-cycle root must be its chain-root chore"
    );
}

/// A stack of revisions (R1 → chore, R2 → R1, R3 → R2 — e.g. a CI-fix
/// pushed after a conflict-resolution fix) must all resolve to the SAME
/// review-cycle root. Otherwise `review_cycle`/`last_reviewed_sha` would
/// reset to zero on every fresh revision task row, defeating the
/// cycle-bound and no-op-skip gates once revisions can trigger reviews.
#[test]
fn review_cycle_root_id_is_stable_across_a_revision_stack() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cycle-root-stack")).unwrap();
    let product_id = make_revision_product(&db, "cycle-root-stack");
    let chore_id = make_chore_root(&db, &product_id, "root");
    let r1_id = insert_revision_row(&db, &product_id, &chore_id);
    let r2_id = insert_revision_row(&db, &product_id, &r1_id);
    let r3_id = insert_revision_row(&db, &product_id, &r2_id);

    for (label, id) in [("R1", &r1_id), ("R2", &r2_id), ("R3", &r3_id)] {
        assert_eq!(
            db.review_cycle_root_id(id),
            chore_id,
            "{label}: review-cycle root must be the chain-root chore, not the revision itself"
        );
    }

    // And bookkeeping actually accumulates on that one row: incrementing
    // via R1's resolved root, then R3's resolved root, must land on the
    // same counter rather than two independent zero-based counters.
    let root_via_r1 = db.review_cycle_root_id(&r1_id);
    db.increment_task_review_cycle(&root_via_r1, Some("sha_after_r1"))
        .unwrap();
    let root_via_r3 = db.review_cycle_root_id(&r3_id);
    db.increment_task_review_cycle(&root_via_r3, Some("sha_after_r3"))
        .unwrap();
    let (cycle, last_sha) = db.get_task_review_cycle_state(&chore_id).unwrap();
    assert_eq!(cycle, 2, "both increments must land on the chore's shared counter");
    assert_eq!(last_sha.as_deref(), Some("sha_after_r3"));
}

#[test]
fn review_cycle_root_id_falls_back_to_self_on_broken_chain() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cycle-root-broken")).unwrap();
    let product_id = make_revision_product(&db, "cycle-root-broken");
    // R2 points at a parent id that does not exist (broken link).
    let conn = db.connect().unwrap();
    let r2_id = next_id("task");
    let now = now_string();
    conn.execute(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
             VALUES (?1, ?2, 'revision', 'Test revision', '', 'todo', ?3, ?3, 'task_does_not_exist')",
        rusqlite::params![r2_id, product_id, now],
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        db.review_cycle_root_id(&r2_id),
        r2_id,
        "an unresolvable chain must fail open to the task's own id, not error"
    );
}

#[test]
fn chain_root_handles_broken_parent_gracefully() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-root-broken")).unwrap();
    let product_id = make_revision_product(&db, "chain-root-broken");
    let chore_id = make_chore_root(&db, &product_id, "root");
    // R1 points at a real chore (so it has a valid root).
    let r1_id = insert_revision_row(&db, &product_id, &chore_id);
    // R2 → R1 (valid link)
    let r2_id = insert_revision_row(&db, &product_id, &r1_id);
    // Now soft-delete R1 to simulate a broken intermediate parent.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = ?1 WHERE id = ?2",
            rusqlite::params![now_string(), r1_id],
        )
        .unwrap();
    // R2's parent (R1) is still in the table (soft-deleted), but R1's
    // parent (chore) exists. chain_root should still reach chore because
    // the walk queries the row even when deleted_at is set.
    // (Broken-parent = the row is completely missing, not just deleted.)
    // So let's also test with a genuinely missing parent: insert a
    // revision whose parent_task_id refers to a non-existent id.
    let orphan_id = {
        let conn = db.connect().unwrap();
        let id = next_id("task");
        let now = now_string();
        conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
                 VALUES (?1, ?2, 'revision', 'orphan', '', 'todo', ?3, ?3, 'nonexistent-parent-id')",
                rusqlite::params![id, product_id, now],
            ).unwrap();
        id
    };
    let conn = db.connect().unwrap();
    // Walking from orphan: parent 'nonexistent-parent-id' is missing →
    // stop immediately; chain_root returns the orphan itself (deepest reachable).
    let root = chain_root(&conn, &orphan_id).unwrap();
    assert_eq!(
        root, orphan_id,
        "broken-parent: chain_root must return the deepest reachable id (the revision itself)"
    );

    // R2 still walks through the soft-deleted R1 to the chore
    // (soft-deleted rows are still in the table; the walk doesn't filter on deleted_at).
    let root2 = chain_root(&conn, &r2_id).unwrap();
    assert_eq!(
        root2, chore_id,
        "soft-deleted intermediate parent: chain_root must still reach the chore"
    );
}

#[test]
fn create_revision_succeeds_for_open_pr() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-open")).unwrap();
    let product_id = make_revision_product(&db, "open");
    let pr_url = "https://github.com/spinyfin/mono/pull/42";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.parent_task_id.as_deref(), Some(parent_id.as_str()));
    assert_eq!(revision.product_id, product_id);
    assert_eq!(revision.status, TaskStatus::Todo);
    assert!(revision.pr_url.is_none(), "revision must not inherit parent pr_url");
}

#[test]
fn create_revision_with_depends_on_is_born_blocked() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-depends-on")).unwrap();
    let product_id = make_revision_product(&db, "depends-on");
    let pr_url = "https://github.com/spinyfin/mono/pull/43";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let prereq_id = make_chore_root(&db, &product_id, "prereq");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let input = CreateRevisionInput::builder()
        .parent_task_id(parent_id.clone())
        .description("test revision ask")
        .depends_on(vec![prereq_id.clone()])
        .build();
    let revision = db.create_revision(input, &checker).unwrap();

    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.status, TaskStatus::Blocked);
    assert_eq!(revision.blocked_reason.as_deref(), Some("dependency"));
    let gating = db.gating_prereqs_for(&revision.id).unwrap();
    assert!(
        gating.contains(&prereq_id),
        "expected {prereq_id} in gating prereqs, got {gating:?}"
    );

    // Once the prerequisite completes, the revision auto-unblocks like any
    // other create-time `--depends-on` gate.
    db.update_work_item(
        &prereq_id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.try_unblock_dependency_if_resolved(&revision.id).unwrap();
    let WorkItem::Task(revision) = db.get_work_item(&revision.id).unwrap() else {
        panic!("expected task");
    };
    assert_eq!(revision.status, TaskStatus::Todo);
}

#[test]
fn create_revision_errors_when_parent_has_no_pr() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-no-pr")).unwrap();
    let product_id = make_revision_product(&db, "nopr");
    let parent_id = make_chore_root(&db, &product_id, "no-pr");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db.create_revision(revision_input(&parent_id), &checker).unwrap_err();

    let msg = err.to_string();
    assert!(msg.contains("has no PR yet"), "expected 'has no PR yet' in: {msg}");
}

#[test]
fn create_revision_errors_when_parent_pr_merged_via_cached_status() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-merged-cached")).unwrap();
    let product_id = make_revision_product(&db, "merged-cached");
    let pr_url = "https://github.com/spinyfin/mono/pull/99";
    let parent_id = make_done_chore(&db, &product_id, pr_url);

    // Probe would return Open, but the cached status='done' gate fires first.
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db.create_revision(revision_input(&parent_id), &checker).unwrap_err();

    let msg = err.to_string();
    assert!(msg.contains("already merged"), "expected 'already merged' in: {msg}");
    assert!(msg.contains("#99"), "expected PR number in error message: {msg}");
}

#[test]
fn create_revision_errors_when_pr_merged_via_live_probe() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-merged-probe")).unwrap();
    let product_id = make_revision_product(&db, "merged-probe");
    let pr_url = "https://github.com/spinyfin/mono/pull/101";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    // Live probe says merged (race: PR merged after cache was last updated).
    let checker = FakePrStateChecker::always(PrOpenState::Merged);
    let err = db.create_revision(revision_input(&parent_id), &checker).unwrap_err();

    let msg = err.to_string();
    assert!(msg.contains("already merged"), "expected 'already merged' in: {msg}");
}

#[test]
fn create_revision_errors_when_pr_closed_unmerged() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-create-closed")).unwrap();
    let product_id = make_revision_product(&db, "closed");
    let pr_url = "https://github.com/spinyfin/mono/pull/77";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    // Live probe says closed without merging.
    let checker = FakePrStateChecker::always(PrOpenState::ClosedUnmerged);
    let err = db.create_revision(revision_input(&parent_id), &checker).unwrap_err();

    let msg = err.to_string();
    assert!(
        msg.contains("closed without merging"),
        "expected 'closed without merging' in: {msg}"
    );
    assert!(msg.contains("#77"), "expected PR number in error message: {msg}");
}

#[test]
fn create_revision_of_revision_gates_against_chain_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-of-revision")).unwrap();
    let product_id = make_revision_product(&db, "ror");
    let pr_url = "https://github.com/spinyfin/mono/pull/55";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    // R1: revision of the root chore.
    let checker_open = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&root_id), &checker_open).unwrap();
    assert_eq!(r1.kind, TaskKind::Revision);
    assert_eq!(
        r1.parent_task_id.as_deref(),
        Some(root_id.as_str()),
        "direct revision must parent to the chain root"
    );

    // R2: filed against R1 — gate still checks the root's PR, and the stored
    // parent is the root (flat chain), not R1.
    let r2 = db.create_revision(revision_input(&r1.id), &checker_open).unwrap();
    assert_eq!(r2.kind, TaskKind::Revision);
    assert_eq!(
        r2.parent_task_id.as_deref(),
        Some(root_id.as_str()),
        "revision filed against a revision must reparent to the chain root"
    );

    // Now simulate the root's PR being closed; revising R1 should fail.
    let checker_closed = FakePrStateChecker::always(PrOpenState::ClosedUnmerged);
    let err = db.create_revision(revision_input(&r1.id), &checker_closed).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("closed without merging"),
        "revision-of-revision gate must check chain root PR; got: {msg}"
    );
}

#[test]
fn create_revision_inherits_product_and_project_from_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-inherit")).unwrap();
    let product_id = make_revision_product(&db, "inherit");
    let pr_url = "https://github.com/spinyfin/mono/pull/200";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    assert_eq!(
        revision.product_id, product_id,
        "revision must inherit product_id from chain root"
    );
    assert_eq!(
        revision.effort_level,
        Some(boss_protocol::EffortLevel::Small),
        "revision must default to small effort per §Q7"
    );
    // `make_revision_product` sets a product-level repo, so the root
    // chore carries no per-task override (repo_remote_url is NULL per the
    // enforce_task_repo_invariant rule). The revision must mirror that —
    // a NULL repo here, not a redundant override of the product's URL.
    assert!(
        revision.repo_remote_url.is_none(),
        "revision under a product that owns the repo must keep repo_remote_url NULL"
    );
}

#[test]
fn create_revision_without_explicit_reasoning_still_inherits_from_root() {
    // Operator-filed revisions (`boss task create-revision`, no explicit
    // `--reasoning`) must keep inheriting the chain root's `reasoning`
    // unchanged — only the engine's own automatic producers (conflict_watch,
    // ci_watch, pr_review finalize) pin `standard` for their own shape.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-inherit-reasoning")).unwrap();
    let product_id = make_revision_product(&db, "inherit-reasoning");
    let pr_url = "https://github.com/spinyfin/mono/pull/201";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET reasoning = 'investigation' WHERE id = ?1",
            rusqlite::params![parent_id],
        )
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    assert_eq!(
        revision.reasoning,
        Some(boss_protocol::ReasoningMode::Investigation),
        "an operator-filed revision with no explicit reasoning must inherit the chain root's"
    );
}

#[test]
fn create_revision_inherits_repo_remote_url_from_root() {
    // Issue #840: under a multi-repo product (product.repo_remote_url is
    // NULL) the chain root carries its own per-task repo override. The
    // revision must inherit that override; otherwise
    // `resolve_repo_for_work_item` returns None and the autostarted
    // execution dies pre-start with no workspace to lease.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-inherit-repo")).unwrap();
    // Multi-repo product: no product-level repo.
    let product_id = create_test_product_with_repo(&db, "Boss-multirepo", None).id;
    let root_repo = "git@github.com:linkedin-multiproduct/dev-infra.git";
    // Root chore carries its own repo override (allowed: product has none).
    let root_chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name("Root chore in multi-repo product")
                .autostart(false)
                .repo_remote_url(root_repo)
                .build(),
        )
        .unwrap();
    assert_eq!(
        root_chore.repo_remote_url.as_deref(),
        Some(root_repo),
        "fixture: root must carry its own repo override under a repo-less product"
    );
    // Put the root "in review" with an open PR so the revision gate passes.
    let pr_url = "https://github.com/linkedin-multiproduct/dev-infra/pull/317";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![root_chore.id, pr_url],
        )
        .unwrap();
    }

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_chore.id), &checker).unwrap();

    assert_eq!(
        revision.repo_remote_url.as_deref(),
        Some(root_repo),
        "revision must inherit the chain root's repo override"
    );

    // The dispatch repo resolver must now find a repo for the revision
    // row — this is what was returning None (→ pre-start failure) before.
    let conn = db.connect().unwrap();
    assert_eq!(
        resolve_repo_for_work_item(&conn, &revision.id).unwrap().as_deref(),
        Some(root_repo),
        "dispatch must resolve the inherited repo so the execution can lease a workspace"
    );
}

#[test]
fn create_revision_of_revision_inherits_repo_from_chain_root() {
    // A revision-of-a-revision must still inherit the chain root's repo:
    // the immediate parent is itself a revision that inherited the repo,
    // and `insert_revision_in_tx` copies from `root` (the non-revision
    // ancestor that owns the PR), so the whole chain stays repo-aligned.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-of-revision-repo")).unwrap();
    let product_id = create_test_product_with_repo(&db, "Boss-multirepo-chain", None).id;
    let root_repo = "git@github.com:linkedin-multiproduct/dev-infra.git";
    let root_chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name("Root chore")
                .autostart(false)
                .repo_remote_url(root_repo)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/linkedin-multiproduct/dev-infra/pull/1' WHERE id = ?1",
                rusqlite::params![root_chore.id],
            )
            .unwrap();
    }

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&root_chore.id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&r1.id), &checker).unwrap();

    assert_eq!(r1.repo_remote_url.as_deref(), Some(root_repo));
    assert_eq!(
        r2.repo_remote_url.as_deref(),
        Some(root_repo),
        "revision-of-revision must inherit the chain root's repo, not NULL"
    );
}

#[test]
fn task_show_projection_includes_parent_task_id_for_revision() {
    // Regression (issue #789): `boss task show <revision>` reads the row
    // through `query_task` / `get_work_item_by_short_id`, which used
    // `map_task` and always returned `parent_task_id = None` — so the CLI
    // could not confirm a revision's parent linkage even though
    // `create-revision --json` had returned it. Both the primary-id and
    // the short-id lookup must now surface `parent_task_id`.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-show-parent")).unwrap();
    let product_id = make_revision_product(&db, "show-parent");
    let pr_url = "https://github.com/spinyfin/mono/pull/250";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let short_id = revision.short_id.expect("revision must have a short_id");

    // `boss task show <full-id>` path.
    let by_id = match db.get_work_item(&revision.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected Task/Chore, got {other:?}"),
    };
    assert_eq!(
        by_id.parent_task_id.as_deref(),
        Some(parent_id.as_str()),
        "get_work_item must surface the revision's parent_task_id"
    );

    // `boss task show T<n>` (short-id) path.
    let by_short = match db
        .get_work_item_by_short_id(&product_id, short_id)
        .unwrap()
        .expect("revision must be resolvable by short id")
    {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected Task/Chore, got {other:?}"),
    };
    assert_eq!(
        by_short.parent_task_id.as_deref(),
        Some(parent_id.as_str()),
        "get_work_item_by_short_id must surface the revision's parent_task_id"
    );
}

// ── revision_name_from_description ──────────────────────────────────────

#[test]
fn revision_name_single_line_unchanged() {
    assert_eq!(revision_name_from_description("Fix the thing"), "Fix the thing");
}

#[test]
fn revision_name_uses_first_nonempty_line() {
    let desc = "Rename --dry-run to --plan before merge\n\nSome extra detail here.";
    assert_eq!(
        revision_name_from_description(desc),
        "Rename --dry-run to --plan before merge"
    );
}

#[test]
fn revision_name_skips_blank_leading_lines() {
    let desc = "\n\nActual first content\nMore stuff";
    assert_eq!(revision_name_from_description(desc), "Actual first content");
}

#[test]
fn revision_name_truncates_long_first_line_at_word_boundary() {
    // Build a line longer than 120 chars with a space before the limit.
    let long = "word ".repeat(30); // 150 chars: "word " × 30
    let name = revision_name_from_description(&long);
    assert!(name.len() <= 125, "name must be ≤120 + '…': got {}", name.len());
    assert!(name.ends_with('…'), "long names must end with ellipsis");
}

#[test]
fn revision_name_from_description_crlf_lines() {
    let desc = "First line\r\nSecond line";
    // Rust `str::lines()` strips \r\n correctly.
    assert_eq!(revision_name_from_description(desc), "First line");
}

#[test]
fn create_revision_uses_explicit_name_over_description_fallback() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-explicit-name")).unwrap();
    let product_id = make_revision_product(&db, "explicit-name");
    let pr_url = "https://github.com/spinyfin/mono/pull/99";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let explicit_name = "Fix missing version number in release builds";
    let task = db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent_id)
                .description("I also don't see the version number in /release/ builds created by the buildkite release pipeline.")
                .name(explicit_name)
                .autostart(true)
                .build(),
            &checker,
        ).unwrap();

    assert_eq!(
        task.name, explicit_name,
        "revision should use the coordinator-supplied name, not the fallback from description"
    );
}

#[test]
fn create_revision_with_autostart_false_stores_zero() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-autostart-false")).unwrap();
    let product_id = make_revision_product(&db, "noauto");
    let pr_url = "https://github.com/spinyfin/mono/pull/77";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent_id)
                .description("fix something but don't auto-start")
                .autostart(false)
                .build(),
            &checker,
        )
        .unwrap();

    assert_eq!(revision.status, TaskStatus::Todo);
    assert!(
        !revision.autostart,
        "revision created with autostart=false must have autostart=false on the row"
    );
}

#[test]
fn attach_revision_projections_assigns_seq_and_pr_url() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/1"), "2026-01-01");
    let r1 = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    let r2 = make_bare_task("r2", "revision", Some("root"), None, "2026-01-03");

    let chores = vec![root.clone()];
    let result = attach_revision_projections(vec![r1, r2], &chores);

    let rev1 = result.iter().find(|t| t.id == "r1").unwrap();
    assert_eq!(rev1.revision_seq, Some(1), "r1 must be R1");
    assert_eq!(rev1.revision_parent_pr_url.as_deref(), Some("https://gh/pull/1"));

    let rev2 = result.iter().find(|t| t.id == "r2").unwrap();
    assert_eq!(rev2.revision_seq, Some(2), "r2 must be R2");
    assert_eq!(rev2.revision_parent_pr_url.as_deref(), Some("https://gh/pull/1"));
}

#[test]
fn attach_revision_projections_chained_revisions_flat_seq() {
    // R2 is a revision-of-R1 (chained); both should still get a flat
    // sequence number relative to the chain root.
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/2"), "2026-01-01");
    let r1 = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    let r2 = make_bare_task("r2", "revision", Some("r1"), None, "2026-01-03");

    let chores = vec![root.clone()];
    let result = attach_revision_projections(vec![r1, r2], &chores);

    let rev1 = result.iter().find(|t| t.id == "r1").unwrap();
    let rev2 = result.iter().find(|t| t.id == "r2").unwrap();
    assert_eq!(rev1.revision_seq, Some(1));
    assert_eq!(
        rev2.revision_seq,
        Some(2),
        "chained revision-of-revision must be R2, not R1.1"
    );
}

#[test]
fn attach_revision_projections_non_revision_tasks_unaffected() {
    let task = make_bare_task("t1", "project_task", None, Some("https://gh/pull/3"), "2026-01-01");
    let result = attach_revision_projections(vec![task], &[]);
    let t = &result[0];
    assert_eq!(t.revision_seq, None, "non-revision tasks must not get a seq");
    assert_eq!(t.revision_parent_pr_url, None);
}

#[test]
fn revision_family_projection_numbers_once_and_tracks_started_revisions() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-family-projection")).unwrap();
    let product_id = make_revision_product(&db, "family-projection");
    let root_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/101");
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let r3 = db.create_revision(revision_input(&root_id), &checker).unwrap();

    let initial = db.revision_family_projection(&root_id).unwrap();
    assert_eq!(
        initial.revision_seqs,
        vec![(r1.id.clone(), 1), (r2.id.clone(), 2), (r3.id.clone(), 3)]
    );
    assert_eq!(initial.current_revision_seq, 0);
    assert_eq!(initial.revision_seq(&r2.id), Some(2));

    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(r1.id.clone())
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Running)
            .started_at("1")
            .build(),
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(r2.id.clone())
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Cancelled)
            .build(),
    )
    .unwrap();

    let after_run = db.revision_family_projection(&root_id).unwrap();
    assert_eq!(after_run.current_revision_seq, 1);
    assert_eq!(after_run.revision_seq(&r3.id), Some(3));

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        rusqlite::params![r2.id],
    )
    .unwrap();
    drop(conn);
    let after_archive = db.revision_family_projection(&root_id).unwrap();
    assert_eq!(
        after_archive.revision_seqs,
        vec![(r1.id.clone(), 1), (r3.id.clone(), 2)],
        "archived revisions neither keep nor consume an R-number"
    );
    assert_eq!(after_archive.current_revision_seq, 1);
}

#[test]
fn equal_timestamp_revisions_number_alike_when_the_older_sibling_is_hidden() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-seq-tie")).unwrap();
    let product_id = make_revision_product(&db, "seq-tie");
    let root_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/102");
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let older = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let newer = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET created_at = '100' WHERE id IN (?1, ?2)",
        rusqlite::params![older.id, newer.id],
    )
    .unwrap();
    drop(conn);

    let phone = db.revision_family_projection(&root_id).unwrap();
    assert_eq!(phone.revision_seq(&older.id), Some(1));
    assert_eq!(phone.revision_seq(&newer.id), Some(2));

    let full = db.get_work_tree(&product_id).unwrap();
    let full_task = |id: &str| full.tasks.iter().find(|task| task.id == id).unwrap();
    assert_eq!(full_task(&older.id).revision_seq, Some(1));
    assert_eq!(full_task(&newer.id).revision_seq, Some(2));

    let mut visible = vec![full_task(&newer.id).clone()];
    visible[0].revision_seq = None;
    let conn = db.connect().unwrap();
    let hidden =
        crate::revision_helpers::load_revision_chain_context(&conn, &product_id, &visible, &full.chores).unwrap();
    let subset = crate::revision_helpers::attach_revision_projections_with_context(visible, &full.chores, &hidden);
    assert_eq!(subset[0].revision_seq, Some(2));
}

#[test]
fn archived_revision_screenshots_are_not_part_of_the_live_family() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("archived-revision-shots")).unwrap();
    let product_id = make_revision_product(&db, "archived-shots");
    let root_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/103");
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.submit_work_attachment(crate::SubmitAttachmentInput {
        execution_id: &execution.id,
        work_item_id: &revision.id,
        image: &boss_engine_attachments::IngestedImage {
            content_digest: "archived".to_owned(),
            media_type: boss_protocol::AttachmentMediaType::Png,
            pixel_width: 1,
            pixel_height: 1,
            size_bytes: 1,
            source_name: "archived.png".to_owned(),
        },
        caption: "archived revision evidence",
    })
    .unwrap()
    .unwrap();
    assert!(db.has_work_attachments_for_live_family(&root_id).unwrap());
    assert_eq!(db.list_work_attachments_for_live_family(&root_id).unwrap().len(), 1);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();

    assert!(!db.has_work_attachments_for_live_family(&root_id).unwrap());
    assert!(db.list_work_attachments_for_live_family(&root_id).unwrap().is_empty());
}

#[test]
fn get_work_tree_includes_revision_seq_and_pr_url() {
    // End-to-end: get_work_tree must populate revision projections.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-projections-work-tree")).unwrap();
    let product_id = make_revision_product(&db, "proj-rev");
    let pr_url = "https://github.com/spinyfin/mono/pull/99";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    // Revision arrives in the tasks array (not chores).
    let rev_task = tree
        .tasks
        .iter()
        .find(|t| t.id == revision.id)
        .expect("revision must be in work_tree tasks");

    assert_eq!(rev_task.revision_seq, Some(1), "first revision must be R1");
    assert_eq!(
        rev_task.revision_parent_pr_url.as_deref(),
        Some(pr_url),
        "revision_parent_pr_url must carry the chain root's PR URL"
    );
}

#[test]
fn get_work_tree_two_revisions_get_distinct_seqs() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-two-seqs")).unwrap();
    let product_id = make_revision_product(&db, "two-revs");
    let pr_url = "https://github.com/spinyfin/mono/pull/100";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let seq = |id: &str| tree.tasks.iter().find(|t| t.id == id).and_then(|t| t.revision_seq);
    assert_eq!(seq(&r1.id), Some(1), "r1 must be R1");
    assert_eq!(seq(&r2.id), Some(2), "r2 must be R2");
}

// ── attach_in_progress_revision_flag ─────────────────────────────────────

#[test]
fn in_progress_flag_set_for_todo_revision() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/1"), "2026-01-01");
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::Todo;

    let mut tasks = vec![rev];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        chores.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "todo revision must trigger the flag on the chain root"
    );
}

#[test]
fn in_progress_flag_set_for_active_revision() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/2"), "2026-01-01");
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::Active;

    let mut tasks = vec![rev];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        chores.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "active revision must trigger the flag on the chain root"
    );
}

#[test]
fn in_progress_flag_set_for_blocked_revision() {
    // The merge gate (`open_merge_revisions`) counts a blocked revision via
    // `can_still_change_pr`, so the badge flag must too.
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/2b"), "2026-01-01");
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::Blocked;

    let mut tasks = vec![rev];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    let root = chores.iter().find(|t| t.id == "root").unwrap();
    assert!(
        root.has_in_progress_revision,
        "blocked revision must trigger the flag on the chain root"
    );
    assert!(
        root.in_revision_blocked_only,
        "a parent whose only open revision is blocked must be marked blocked-only"
    );
}

#[test]
fn in_progress_flag_not_blocked_only_when_a_revision_is_running() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/2c"), "2026-01-01");
    let mut blocked = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    blocked.status = TaskStatus::Blocked;
    let mut running = make_bare_task("r2", "revision", Some("root"), None, "2026-01-03");
    running.status = TaskStatus::Active;

    let mut tasks = vec![blocked, running];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    let root = chores.iter().find(|t| t.id == "root").unwrap();
    assert!(root.has_in_progress_revision);
    assert!(
        !root.in_revision_blocked_only,
        "a running sibling means the badge is not blocked-only"
    );
}

#[test]
fn in_progress_flag_matches_merge_gate_definition() {
    for status in [
        TaskStatus::Todo,
        TaskStatus::Active,
        TaskStatus::Blocked,
        TaskStatus::InReview,
        TaskStatus::Done,
        TaskStatus::Archived,
    ] {
        let root = make_bare_task("root", "chore", None, Some("https://gh/pull/2d"), "2026-01-01");
        let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
        rev.status = status.clone();
        let mut tasks = vec![rev];
        let mut chores = vec![root];
        attach_in_progress_revision_flag(&mut tasks, &mut chores);
        assert_eq!(
            chores[0].has_in_progress_revision,
            status.can_still_change_pr(),
            "badge flag must agree with can_still_change_pr for {status}"
        );
    }
}

#[test]
fn in_progress_flag_clear_for_in_review_revision() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/3"), "2026-01-01");
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::InReview;

    let mut tasks = vec![rev];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        !chores.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "in_review revision must NOT trigger the flag"
    );
}

#[test]
fn in_progress_flag_clear_for_done_revision() {
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/4"), "2026-01-01");
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::Done;

    let mut tasks = vec![rev];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        !chores.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "done revision must NOT trigger the flag"
    );
}

#[test]
fn in_progress_flag_chain_revision_of_revision() {
    // R2 is a revision-of-R1: the flag must still reach the chain root.
    let root = make_bare_task("root", "chore", None, Some("https://gh/pull/5"), "2026-01-01");
    let r1 = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    // r1 is done; r2 (chained) is todo
    let mut r1 = r1;
    r1.status = TaskStatus::Done;
    let mut r2 = make_bare_task("r2", "revision", Some("r1"), None, "2026-01-03");
    r2.status = TaskStatus::Todo;

    let mut tasks = vec![r1, r2];
    let mut chores = vec![root];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        chores.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "in-progress revision deep in the chain must still flag the root"
    );
}

#[test]
fn in_progress_flag_project_task_root() {
    // Chain root is a project_task in the tasks slice (not in chores).
    let mut root = make_bare_task("root", "project_task", None, Some("https://gh/pull/6"), "2026-01-01");
    root.status = TaskStatus::InReview;
    let mut rev = make_bare_task("r1", "revision", Some("root"), None, "2026-01-02");
    rev.status = TaskStatus::Todo;

    let mut tasks = vec![root, rev];
    let mut chores = vec![];
    attach_in_progress_revision_flag(&mut tasks, &mut chores);

    assert!(
        tasks.iter().find(|t| t.id == "root").unwrap().has_in_progress_revision,
        "flag must be set on a project_task root in the tasks slice"
    );
    assert!(
        !tasks.iter().find(|t| t.id == "r1").unwrap().has_in_progress_revision,
        "flag must NOT be set on the revision itself"
    );
}

fn make_named_in_review_chore(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> String {
    let chore = create_test_chore_manual(db, product_id.to_owned(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    chore.id
}

#[test]
fn in_progress_ci_fix_flag_rejects_unrelated_human_and_non_human_revisions() {
    let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
    let product_id = make_revision_product(&db, "ci-fix-unrelated");
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    let origins = [
        "operator",
        "mac_app",
        "cli",
        "bossctl",
        "pr_review:exec_1",
        "pr_review:post_merge:prop_1",
        "merge-conflict:crz_1",
        "attention_conflict_recovery:rev_1",
        "pr-comment:org/repo#1:2",
        "doc-comment:design:d1",
        "guide-comment:series_1",
        "unknown",
    ];
    for (idx, created_via) in origins.iter().enumerate() {
        for (s_idx, status) in ["todo", "active"].iter().enumerate() {
            let pr_url = format!("https://github.com/spinyfin/mono/pull/{}", 700 + idx * 2 + s_idx);
            let root_id =
                make_named_in_review_chore(&db, &product_id, &format!("Unrelated rev chore {idx}-{s_idx}"), &pr_url);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET pr_head_sha = 'head-1', ci_required_state = 'fail' WHERE id = ?1",
                    params![root_id],
                )
                .unwrap();
            let created_via = if created_via.starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX) {
                format!("{created_via}_{s_idx}")
            } else {
                (*created_via).to_owned()
            };
            let rev = db
                .create_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(root_id.clone())
                        .description("Update label text")
                        .created_via(created_via.clone())
                        .force_duplicate(true)
                        .build(),
                    &checker,
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![rev.id, status])
                .unwrap();

            let tree = db.get_work_tree(&product_id).unwrap();
            let root = tree.chores.iter().find(|c| c.id == root_id).unwrap();
            assert!(root.has_in_progress_revision, "{created_via} ({status})");
            assert!(!root.in_revision_blocked_only, "{created_via} ({status})");
            assert!(
                !root.has_in_progress_ci_fix_revision,
                "unrelated revision {created_via} ({status}) without ci_fix intent must NOT set has_in_progress_ci_fix_revision"
            );
        }
    }
}

#[test]
fn in_progress_ci_fix_flag_matches_human_and_engine_targets_and_rejects_mismatches() {
    let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
    let product_id = make_revision_product(&db, "ci-fix-targets");
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    let chore_flags = |root_id: &str| -> (bool, bool) {
        let tree = db.get_work_tree(&product_id).unwrap();
        let from_tree = tree.chores.iter().find(|c| c.id == root_id).unwrap();
        let from_item = match db.get_work_item(root_id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert_eq!(
            from_tree.has_in_progress_ci_fix_revision, from_item.has_in_progress_ci_fix_revision,
            "tree and single-item projections must agree"
        );
        (
            from_tree.has_in_progress_revision,
            from_tree.has_in_progress_ci_fix_revision,
        )
    };

    // 1. Explicit human CI-fix revision (active and queued) auto-binds to the
    //    root's current failing head, goes true on matching head, false when
    //    blocked, and false when the PR head advances to a new failing head.
    for (s_idx, status) in ["todo", "active"].iter().enumerate() {
        let root_id = make_named_in_review_chore(
            &db,
            &product_id,
            &format!("Human ci-fix chore {s_idx}"),
            &format!("https://github.com/spinyfin/mono/pull/{}", 801 + s_idx),
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'head-1', ci_required_state = 'fail' WHERE id = ?1",
                params![root_id],
            )
            .unwrap();
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(root_id.clone())
                    .description("Fix flaky rust test")
                    .created_via("operator")
                    .ci_fix(true)
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![rev.id, status])
            .unwrap();
        assert_eq!(chore_flags(&root_id), (true, true), "matching human ci_fix ({status})");

        // Blocked CI-fix plus an active unrelated human revision must stay false.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", params![rev.id])
            .unwrap();
        let unrelated = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(root_id.clone())
                    .description("Rename button label")
                    .created_via("mac_app")
                    .force_duplicate(true)
                    .build(),
                &checker,
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'active' WHERE id = ?1",
                params![unrelated.id],
            )
            .unwrap();
        assert_eq!(
            chore_flags(&root_id),
            (true, false),
            "blocked ci_fix + active unrelated human revision must stay false"
        );

        // Restore CI-fix to active, then advance PR head → mismatched head stays false.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![rev.id, status])
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1",
                params![root_id],
            )
            .unwrap();
        assert_eq!(
            chore_flags(&root_id),
            (true, false),
            "mismatched PR head must NOT set has_in_progress_ci_fix_revision"
        );
    }

    // 2. Engine ci-fix:<attempt> revision matches while its attempt is pending/running
    //    on the current head (even for pre-migration rows with ci_fix_intent = 0),
    //    and turns false when the attempt ends or the head advances.
    let engine_root = make_named_in_review_chore(
        &db,
        &product_id,
        "Engine ci-fix chore",
        "https://github.com/spinyfin/mono/pull/803",
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-eng-1', ci_required_state = 'fail' WHERE id = ?1",
            params![engine_root],
        )
        .unwrap();
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.clone(),
            work_item_id: engine_root.clone(),
            pr_url: "https://github.com/spinyfin/mono/pull/803".into(),
            pr_number: 803,
            head_branch: "fix-ci".into(),
            head_sha_at_trigger: "head-eng-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let legacy_rev = insert_ci_fix_revision_row(&db, &product_id, &engine_root, &attempt.id);
    assert_eq!(chore_flags(&engine_root), (true, true), "pending engine ci-fix matches");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET status = 'failed' WHERE id = ?1",
            params![attempt.id],
        )
        .unwrap();
    assert_eq!(
        chore_flags(&engine_root),
        (true, false),
        "ended engine ci-fix attempt must NOT set has_in_progress_ci_fix_revision"
    );
    // Human CI-fix explicitly targeting that latest failed attempt on the same head matches,
    // until a newer attempt supersedes it.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", params![legacy_rev])
        .unwrap();
    let human_after_failed = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(engine_root.clone())
                .description("Fix the remaining test failure")
                .created_via("cli")
                .ci_fix(true)
                .ci_fix_target_attempt_id(attempt.id.clone())
                .force_duplicate(true)
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active' WHERE id = ?1",
            params![human_after_failed.id],
        )
        .unwrap();
    assert_eq!(
        chore_flags(&engine_root),
        (true, true),
        "human ci_fix targeting latest failed attempt on current head must match"
    );
    let newer_attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.clone(),
            work_item_id: engine_root.clone(),
            pr_url: "https://github.com/spinyfin/mono/pull/803".into(),
            pr_number: 803,
            head_branch: "fix-ci".into(),
            head_sha_at_trigger: "head-eng-1".into(),
            attempt_kind: "recheck".into(),
            consumes_budget: 0,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    assert_ne!(newer_attempt.id, attempt.id);
    assert_eq!(
        chore_flags(&engine_root),
        (true, false),
        "human ci_fix targeting superseded attempt must NOT match"
    );
}

#[test]
fn get_work_tree_has_in_progress_revision() {
    // End-to-end: a todo revision causes the chain root chore to carry the flag.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("in-progress-rev-flag")).unwrap();
    let product_id = make_revision_product(&db, "flag-e2e");
    let pr_url = "https://github.com/spinyfin/mono/pull/500";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let root_chore = tree
        .chores
        .iter()
        .find(|c| c.id == parent_id)
        .expect("chain root chore must be in work_tree.chores");

    assert!(
        root_chore.has_in_progress_revision,
        "chain root chore must carry has_in_progress_revision=true when a todo revision exists"
    );
}

#[test]
fn get_work_item_has_in_progress_revision() {
    // Single-row read must match get_work_tree for derived projections —
    // WorkItemUpdated (same-column drop, SetStatus) is this path, and the
    // macOS client treats the payload as a complete row.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("get-work-item-in-progress-rev-flag")).unwrap();
    let product_id = make_revision_product(&db, "flag-item");
    let pr_url = "https://github.com/spinyfin/mono/pull/502";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let automation = db
        .create_automation(boss_protocol::CreateAutomationInput {
            product_id: product_id.clone(),
            name: "projection provenance".to_owned(),
            repo_remote_url: None,
            trigger: boss_protocol::AutomationTrigger::Schedule {
                cron: "0 14 * * 1-5".to_owned(),
                timezone: "America/Los_Angeles".to_owned(),
            },
            standing_instruction: "test".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(parent_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_attachments
                 (id, execution_id, work_item_id, caption, content_digest, media_type,
                  pixel_width, pixel_height, size_bytes, source_name, created_at)
             VALUES ('atc_flag_item', ?1, ?2, 'evidence', 'digest', 'image/png',
                     10, 10, 4, 'shot.png', '2026-08-24T00:00:00Z')",
            rusqlite::params![execution.id, parent_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET source_automation_id = ?1 WHERE id = ?2",
            rusqlite::params![automation.id, parent_id],
        )
        .unwrap();
    }
    db.set_external_ref(
        &parent_id,
        "github",
        "spinyfin/mono#502",
        &serde_json::json!({"issue_number": 502}),
    )
    .unwrap();

    let root = match db.get_work_item(&parent_id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert!(
        root.has_in_progress_revision,
        "get_work_item must set has_in_progress_revision when a todo revision exists"
    );
    assert!(
        root.has_attachments,
        "get_work_item must set has_attachments when the row has evidence"
    );
    assert_eq!(
        root.source_automation_id.as_deref(),
        Some(automation.id.as_str()),
        "get_work_item must retain source_automation_id from the widened SELECT"
    );
    assert_eq!(
        root.external_ref.as_ref().map(|r| r.canonical_id.as_str()),
        Some("spinyfin/mono#502")
    );
    assert!(
        !root.ready_for_review,
        "an in-progress revision must keep ready_for_review false"
    );
    assert!(!root.ai_reviewing, "in_review is not the AI-reviewing lane");
    assert_eq!(root.ai_review_state.as_deref(), Some("not_reviewed"));
    assert!(root.ai_review_findings_revision_id.is_none());
    assert!(root.revision_seq.is_none(), "chain roots are not sequenced");
    assert!(root.revision_parent_pr_url.is_none());
    assert!(root.parent_task_id.is_none());
    assert!(root.completed_at.is_none());

    let rev = match db.get_work_item(&revision.id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(rev.revision_seq, Some(1));
    assert_eq!(rev.revision_parent_pr_url.as_deref(), Some(pr_url));
    assert_eq!(rev.parent_task_id.as_deref(), Some(parent_id.as_str()));
    assert!(!rev.has_in_progress_revision);

    // SetStatus / rename uses the same return path as a kanban drop that
    // actually mutates. Derived fields must survive that read too.
    let renamed = match db
        .update_work_item(
            &parent_id,
            WorkItemPatch {
                name: Some("renamed for projection".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap()
    {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert!(
        renamed.has_in_progress_revision,
        "update_work_item must return the projected row, not mapper zeros"
    );
    assert!(renamed.has_attachments);
    assert_eq!(renamed.source_automation_id.as_deref(), Some(automation.id.as_str()));
    assert_eq!(
        renamed.external_ref.as_ref().map(|r| r.canonical_id.as_str()),
        Some("spinyfin/mono#502")
    );
}

#[test]
fn get_work_tree_flag_cleared_when_revision_in_review() {
    // A revision that moves to in_review no longer triggers the flag.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("in-progress-rev-cleared")).unwrap();
    let product_id = make_revision_product(&db, "flag-cleared");
    let pr_url = "https://github.com/spinyfin/mono/pull/501";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Complete the writer as well as publishing the revision. A pending restart
    // must still count even while the task retains its in_review status.
    db.connect().unwrap().execute(
        "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
        [&revision.id],
    ).unwrap();
    db.force_task_status_for_test(&revision.id, "in_review").unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let root_chore = tree
        .chores
        .iter()
        .find(|c| c.id == parent_id)
        .expect("chain root chore must be in work_tree.chores");

    assert!(
        !root_chore.has_in_progress_revision,
        "flag must be false when the only revision is in_review"
    );
}

// ── auto-gate: new revision blocks on prior active revision ─────────────

/// First revision on a PR has no prior sibling → no dependency edge.
#[test]
fn create_revision_first_has_no_auto_dep() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-auto-dep-first")).unwrap();
    let product_id = make_revision_product(&db, "auto-dep-first");
    let pr_url = "https://github.com/spinyfin/mono/pull/900";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // R1 has no prior revision — status must still be `todo`.
    assert_eq!(
        r1.status,
        TaskStatus::Todo,
        "first revision must stay todo (no auto-block)"
    );

    // No dependency edges at all.
    let conn = db.connect().unwrap();
    let prereqs = crate::work_dependencies::prerequisites_of(&conn, &r1.id, Some("blocks")).unwrap();
    assert!(prereqs.is_empty(), "first revision must have no prerequisite edges");
}

/// Second revision on the same PR must be auto-gated on the first.
#[test]
fn create_revision_second_auto_blocks_on_first() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-auto-dep-second")).unwrap();
    let product_id = make_revision_product(&db, "auto-dep-second");
    let pr_url = "https://github.com/spinyfin/mono/pull/901";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // R2 must be blocked because R1 is still active.
    assert_eq!(
        r2.status,
        TaskStatus::Blocked,
        "second revision must be auto-blocked by first"
    );

    // R2 must have a blocks prerequisite on R1.
    let conn = db.connect().unwrap();
    let prereqs = crate::work_dependencies::prerequisites_of(&conn, &r2.id, Some("blocks")).unwrap();
    assert_eq!(prereqs.len(), 1, "r2 must have exactly one prerequisite");
    assert_eq!(prereqs[0].prerequisite_id, r1.id, "r2's prerequisite must be r1");
}

/// Third revision auto-gates on the second (the most-recent active
/// tail), not the first.
#[test]
fn create_revision_third_auto_blocks_on_second() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-auto-dep-third")).unwrap();
    let product_id = make_revision_product(&db, "auto-dep-third");
    let pr_url = "https://github.com/spinyfin/mono/pull/902";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    let r3 = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let conn = db.connect().unwrap();
    let prereqs = crate::work_dependencies::prerequisites_of(&conn, &r3.id, Some("blocks")).unwrap();
    assert_eq!(prereqs.len(), 1, "r3 must have exactly one prerequisite");
    assert_eq!(
        prereqs[0].prerequisite_id, r2.id,
        "r3's prerequisite must be r2 (the most-recent active revision)"
    );
    // r1 is not a direct prerequisite of r3
    assert!(
        prereqs.iter().all(|e| e.prerequisite_id != r1.id),
        "r3 must not directly gate on r1"
    );
}

/// When R1 is done, R2 must not be auto-gated on it (done revisions
/// cannot race with the new one).
#[test]
fn create_revision_skips_done_revision_as_tail() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-auto-dep-done-skip")).unwrap();
    let product_id = make_revision_product(&db, "auto-dep-done-skip");
    let pr_url = "https://github.com/spinyfin/mono/pull/903";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Mark R1 done.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        rusqlite::params![r1.id],
    )
    .unwrap();
    drop(conn);

    // R2 filed after R1 is done — no active tail → R2 stays todo.
    let r2 = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert_eq!(
        r2.status,
        TaskStatus::Todo,
        "second revision must stay todo when the only prior revision is done"
    );
    let conn = db.connect().unwrap();
    let prereqs = crate::work_dependencies::prerequisites_of(&conn, &r2.id, Some("blocks")).unwrap();
    assert!(prereqs.is_empty(), "no prerequisite edge when prior revision is done");
}

// ── flat revision chains under the original work item ────────────

/// Manual create-revision against a prior revision must store
/// `parent_task_id` as the chain root and surface under the root listing.
#[test]
fn create_revision_from_revision_parents_to_chain_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-flat-manual")).unwrap();
    let product_id = make_revision_product(&db, "flat-manual");
    let pr_url = "https://github.com/spinyfin/mono/pull/4703";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&root_id), &checker).unwrap();
    let r2 = db.create_revision(revision_input(&r1.id), &checker).unwrap();

    assert_eq!(r1.parent_task_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(
        r2.parent_task_id.as_deref(),
        Some(root_id.as_str()),
        "manual create-revision --parent <revision> must reparent to chain root"
    );

    // Both appear in the root's revision listing (UI rollup model).
    let listed = db.list_revisions(&product_id, None, false, Some(&root_id)).unwrap();
    let listed_ids: Vec<&str> = listed.iter().map(|t| t.id.as_str()).collect();
    assert!(listed_ids.contains(&r1.id.as_str()), "r1 must appear under root");
    assert!(listed_ids.contains(&r2.id.as_str()), "r2 must appear under root");

    // Listing via the intermediate revision also resolves to the root chain.
    let via_r1 = db.list_revisions(&product_id, None, false, Some(&r1.id)).unwrap();
    assert_eq!(
        via_r1.len(),
        listed.len(),
        "list_revisions --parent <revision> must return the full root chain"
    );

    // Sequencing still works: r2 is gated on r1.
    {
        let conn = db.connect().unwrap();
        let prereqs = crate::work_dependencies::prerequisites_of(&conn, &r2.id, Some("blocks")).unwrap();
        assert_eq!(prereqs.len(), 1);
        assert_eq!(prereqs[0].prerequisite_id, r1.id);
    }

    // Work-tree projection assigns flat R1/R2 under the root.
    let tree = db.get_work_tree(&product_id).unwrap();
    let seq = |id: &str| tree.tasks.iter().find(|t| t.id == id).and_then(|t| t.revision_seq);
    assert_eq!(seq(&r1.id), Some(1));
    assert_eq!(seq(&r2.id), Some(2));
}

/// Automatic producers (PR-review path shape: parent = a revision,
/// `created_via = pr_review:…`) share `create_revision` and must also
/// land flat under the chain root.
#[test]
fn create_revision_pr_review_against_revision_parents_to_chain_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-flat-pr-review")).unwrap();
    let product_id = make_revision_product(&db, "flat-pr-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/3704";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&root_id), &checker).unwrap();

    // Mirror finalize_passes: produce a revision with parent = the
    // producing revision task and created_via = pr_review:<exec>.
    let r2 = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(r1.id.clone())
                .description("Address review findings")
                .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_auto_3703"))
                .build(),
            &checker,
        )
        .unwrap();

    assert_eq!(
        r2.parent_task_id.as_deref(),
        Some(root_id.as_str()),
        "PR-review automatic revision against a revision must parent to the chain root"
    );
    assert!(
        r2.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX),
        "created_via provenance preserved"
    );

    let listed = db.list_revisions(&product_id, None, false, Some(&root_id)).unwrap();
    let listed_ids: Vec<&str> = listed.iter().map(|t| t.id.as_str()).collect();
    assert!(listed_ids.contains(&r1.id.as_str()));
    assert!(listed_ids.contains(&r2.id.as_str()));
}

/// Replaying materialisation for one review execution must return the
/// original work item even if the parent PR became terminal after the first
/// insert. The execution-keyed provenance, not title text, is the dedup key.
#[test]
fn create_revision_is_idempotent_per_pr_review_execution() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-review-idempotency")).unwrap();
    let product_id = make_revision_product(&db, "review-idempotency");
    let pr_url = "https://github.com/spinyfin/mono/pull/3710";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let created_via = format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_repeat_findings");

    let first = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root_id.clone())
                .description("Address the review findings.")
                .created_via(created_via.clone())
                .build(),
            &checker,
        )
        .unwrap();

    // A late retry must resolve by execution provenance before consulting
    // the now-terminal parent gate.
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", params![root_id])
        .unwrap();
    drop(conn);

    let second = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(first.parent_task_id.clone().unwrap())
                .description("Differently rendered text from the same review.")
                .created_via(created_via.clone())
                .build(),
            &checker,
        )
        .unwrap();

    assert_eq!(
        second.id, first.id,
        "duplicate materialisation must reuse the first row"
    );
    let conn = db.connect().unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via = ?1",
            params![created_via],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "one review execution must materialise at most one work item");
}

#[test]
fn review_section_is_attached_on_tree_and_single_row_reads() {
    // A Review-lane chore with failing required CI must come back classified
    // Blocked from both projection paths. If review_section were attached
    // before its inputs, or dropped when the single-row projection is copied
    // back, the card would fall through to Pending.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-section-projection")).unwrap();
    let product_id = make_revision_product(&db, "review-section");
    let pr_url = "https://github.com/spinyfin/mono/pull/503";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'fail', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let from_tree = tree
        .chores
        .iter()
        .find(|c| c.id == chore_id)
        .expect("chore must be in work_tree.chores");
    assert_eq!(from_tree.review_section, Some(boss_protocol::ReviewSection::Blocked));

    let from_item = match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(from_item.review_section, Some(boss_protocol::ReviewSection::Blocked));
    assert_eq!(from_item.review_blocked_reason, from_tree.review_blocked_reason);
    assert!(
        from_item
            .review_blocked_reason
            .as_deref()
            .unwrap()
            .contains("retry or fix")
    );

    db.connect()
        .unwrap()
        .execute("UPDATE products SET ci_attempt_budget = 2 WHERE id = ?1", [&product_id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_attempts_used = 2 WHERE id = ?1", [&chore_id])
        .unwrap();
    let WorkItem::Chore(exhausted) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert!(
        exhausted
            .review_blocked_reason
            .as_deref()
            .unwrap()
            .contains("CI-fix budget used")
    );
    db.set_ci_attempt_budget(&chore_id, Some(3)).unwrap();
    let WorkItem::Chore(rearmed) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore")
    };
    assert!(
        !rearmed
            .review_blocked_reason
            .as_deref()
            .unwrap()
            .contains("CI-fix budget used")
    );
}

#[test]
fn create_revision_inherits_priority_from_chain_root_including_critical() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-inherit-priority")).unwrap();
    let product_id = make_revision_product(&db, "inherit-priority");
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    // 1. Ordinary priority (`high`, `low`) is inherited when `priority` is omitted.
    let high_parent = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/601");
    db.update_work_item_as_actor(
        &high_parent,
        WorkItemPatch {
            priority: Some("high".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
    )
    .unwrap();
    let high_rev = db.create_revision(revision_input(&high_parent), &checker).unwrap();
    assert_eq!(high_rev.priority, "high");
    assert_eq!(high_rev.critical_set_by, None);

    // 2. `critical` is inherited by both engine and coordinator (`boss`) callers
    //    without requiring new human authorization, preserving provenance.
    let crit_product_id = make_revision_product(&db, "inherit-priority-crit");
    let crit_parent = make_in_review_chore(&db, &crit_product_id, "https://github.com/spinyfin/mono/pull/602");
    db.update_work_item_as_actor(
        &crit_parent,
        WorkItemPatch {
            priority: Some("critical".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();

    let engine_rev = db.create_revision(revision_input(&crit_parent), &checker).unwrap();
    assert_eq!(engine_rev.priority, "critical");
    assert_eq!(
        engine_rev.critical_set_by.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );
    assert!(engine_rev.critical_set_at.is_some());

    let boss_rev = db
        .create_revision_with_attribution(
            revision_input(&engine_rev.id),
            &checker,
            WriteAttribution {
                actor: boss_protocol::LAST_STATUS_ACTOR_BOSS,
                provenance: None,
            },
        )
        .unwrap();
    assert_eq!(boss_rev.priority, "critical");
    assert_eq!(
        boss_rev.critical_set_by.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );
    assert!(boss_rev.critical_set_at.is_some());
}

#[test]
fn create_revision_explicit_priority_overrides_inherited_and_gates_critical() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-explicit-priority")).unwrap();
    let product_id = make_revision_product(&db, "explicit-priority");
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    let crit_parent = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/603");
    db.update_work_item_as_actor(
        &crit_parent,
        WorkItemPatch {
            priority: Some("critical".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();

    // Explicit non-critical overrides inherited `critical`.
    let overridden = db
        .create_revision_with_attribution(
            CreateRevisionInput::builder()
                .parent_task_id(&crit_parent)
                .description("Lower-priority polish")
                .priority("low")
                .build(),
            &checker,
            WriteAttribution {
                actor: boss_protocol::LAST_STATUS_ACTOR_BOSS,
                provenance: None,
            },
        )
        .unwrap();
    assert_eq!(overridden.priority, "low");
    assert_eq!(overridden.critical_set_by, None);
    assert_eq!(overridden.critical_set_at, None);

    // Explicit `critical` is refused for non-human actors even when the parent is `critical`.
    for actor in [
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
        boss_protocol::LAST_STATUS_ACTOR_PROGRESSION,
    ] {
        let err = db
            .create_revision_with_attribution(
                CreateRevisionInput::builder()
                    .parent_task_id(&crit_parent)
                    .description("Should be refused")
                    .priority("critical")
                    .build(),
                &checker,
                WriteAttribution {
                    actor,
                    provenance: None,
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved for the human owner"), "{actor}: {err}");
        assert!(err.contains(&format!("`{actor}`")), "{actor}: {err}");
    }

    // Explicit `critical` from a human succeeds with human provenance.
    let human_rev = db
        .create_revision_with_attribution(
            CreateRevisionInput::builder()
                .parent_task_id(&crit_parent)
                .description("Human explicit critical")
                .priority("critical")
                .build(),
            &checker,
            WriteAttribution {
                actor: boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();
    assert_eq!(human_rev.priority, "critical");
    assert_eq!(
        human_rev.critical_set_by.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );
    assert!(human_rev.critical_set_at.is_some());
}

#[test]
fn parent_priority_change_propagates_to_open_revisions_only() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-priority-cascade")).unwrap();
    let product_id = make_revision_product(&db, "priority-cascade");
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let parent = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/604");

    let open_todo = db.create_revision(revision_input(&parent), &checker).unwrap();
    let open_in_review = db.create_revision(revision_input(&parent), &checker).unwrap();
    let done_rev = db.create_revision(revision_input(&parent), &checker).unwrap();
    let archived_rev = db.create_revision(revision_input(&parent), &checker).unwrap();
    let deleted_rev = db.create_revision(revision_input(&parent), &checker).unwrap();

    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            params![open_in_review.id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", params![done_rev.id])
            .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            params![archived_rev.id],
        )
        .unwrap();
    }
    db.delete_work_item(&deleted_rev.id).unwrap();

    // Raising parent to `critical` propagates to open revisions (`todo`, `in_review`)
    // and leaves terminal/deleted revisions untouched.
    db.update_work_item_as_actor(
        &parent,
        WorkItemPatch {
            priority: Some("critical".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();

    let read_task = |id: &str| -> Task {
        let conn = db.connect().unwrap();
        crate::query_ensure::query_task(&conn, id).unwrap().unwrap()
    };

    for id in [&open_todo.id, &open_in_review.id] {
        let rev = read_task(id);
        assert_eq!(rev.priority, "critical", "open revision {id} must follow parent");
        assert_eq!(
            rev.critical_set_by.as_deref(),
            Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
        );
        assert!(rev.critical_set_at.is_some());
    }
    for id in [&done_rev.id, &archived_rev.id, &deleted_rev.id] {
        let rev = read_task(id);
        assert_eq!(
            rev.priority, "medium",
            "terminal/deleted revision {id} must retain historical priority"
        );
        assert_eq!(rev.critical_set_by, None);
    }

    // Lowering parent from `critical` to `low` clears critical provenance on open revisions.
    db.update_work_item_as_actor(
        &parent,
        WorkItemPatch {
            priority: Some("low".to_owned()),
            ..WorkItemPatch::default()
        },
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
    )
    .unwrap();

    for id in [&open_todo.id, &open_in_review.id] {
        let rev = read_task(id);
        assert_eq!(rev.priority, "low", "open revision {id} must follow parent down");
        assert_eq!(rev.critical_set_by, None);
        assert_eq!(rev.critical_set_at, None);
    }
}
