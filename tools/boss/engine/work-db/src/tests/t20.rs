use super::*;

/// Flag rows written when a human-filed revision is preserved as a standalone chore.
fn assert_preserved_chore_flag_rows(db: &WorkDb, chore_id: &str, autostart: bool) {
    let created = "insert_chore_with_project_in_tx_as_actor";
    let autostart_value = if autostart { "1" } else { "0" };
    let rows = db.list_task_field_audit(chore_id).unwrap();
    let autostart_row = rows
        .iter()
        .find(|row| row.property == "autostart")
        .expect("preserved chore autostart row");
    assert_eq!(autostart_row.old_value, None);
    assert_eq!(autostart_row.new_value.as_deref(), Some(autostart_value));
    assert_eq!(autostart_row.actor, "engine");
    assert_eq!(autostart_row.basis, created);
    let deferred_row = rows
        .iter()
        .find(|row| row.property == "deferred")
        .expect("preserved chore deferred row");
    assert_eq!(deferred_row.old_value, None);
    assert_eq!(deferred_row.new_value.as_deref(), Some("0"));
    assert_eq!(deferred_row.actor, "engine");
    assert_eq!(deferred_row.basis, created);
}

// ── block_pending_revisions_on_parent_close / parent-PR-merged invalidation ─

/// When the parent PR merges, a human-filed `todo` revision must be converted
/// to a standalone backlog chore (autostart=false) and the revision itself
/// archived.  The operator's ask is preserved in the new chore's description.
#[test]
fn mark_chore_pr_merged_converts_todo_revision_to_chore() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-convert-todo")).unwrap();
    let product_id = make_revision_product(&db, "conv-todo");
    let pr_url = "https://github.com/spinyfin/mono/pull/805";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert_eq!(revision.status, TaskStatus::Todo);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    // The revision must now be archived (and tombstoned — see below), so
    // fetch it by raw SQL rather than `get_work_item`, which deliberately
    // excludes tombstoned rows (same contract as any other soft-deleted task).
    let conn = db.connect().unwrap();
    let rev_after = query_task(&conn, &revision.id)
        .unwrap()
        .expect("revision row must still exist");
    drop(conn);
    assert_eq!(
        rev_after.status,
        TaskStatus::Archived,
        "todo revision must be archived after parent PR merges",
    );
    assert_eq!(
        rev_after.blocked_reason, None,
        "archived revision must have no blocked_reason"
    );
    assert!(
        rev_after.deleted_at.is_some(),
        "archived revision must be tombstoned so it disappears from get_work_tree"
    );

    // A new standalone chore must carry the revision's name/description.
    let chores = db.list_chores(&product_id, None, false).unwrap();
    let new_chore = chores.iter().find(|c| c.id != parent_id && c.name == revision.name);
    assert!(
        new_chore.is_some(),
        "a new standalone chore must be created from the revision; chores: {chores:?}",
    );
    let new_chore = new_chore.unwrap();
    assert_eq!(
        new_chore.description, revision.description,
        "converted chore must carry the revision's description",
    );
    assert!(
        !new_chore.autostart,
        "backlog-converted revision must yield a non-autostart chore"
    );
    assert_eq!(new_chore.status, TaskStatus::Todo, "converted chore must start as todo");
    assert_preserved_chore_flag_rows(&db, &new_chore.id, false);
}

/// A revision archived because its parent PR merged (the non-moot,
/// convert-to-chore path) must not leave a stale `merge_queue_state` behind —
/// otherwise the archived-but-`queued` row permanently inflates
/// `list_queued_merge_queue_members`'s membership set and every live card's
/// renumbered position (mono#58-shown-for-4).
#[test]
fn mark_chore_pr_merged_clears_merge_queue_state_on_converted_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-convert-clears-queue")).unwrap();
    let product_id = make_revision_product(&db, "conv-todo-queue");
    let pr_url = "https://github.com/spinyfin/mono/pull/807";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET merge_queue_state = 'queued', merge_queue_detail = '{\"position\":1}' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    let conn = db.connect().unwrap();
    let (state, detail): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
            [&revision.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        state.is_none(),
        "revision converted to standalone chore must have merge_queue_state cleared"
    );
    assert!(
        detail.is_none(),
        "revision converted to standalone chore must have merge_queue_detail cleared"
    );
}

/// A revision already in `in_review` must be flipped to `done` (not
/// `blocked`) — it delivered its commit before the parent merged.
#[test]
fn mark_chore_pr_merged_keeps_in_review_revision_done_not_blocked() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-invalidate-in-review")).unwrap();
    let product_id = make_revision_product(&db, "inv-ir");
    let pr_url = "https://github.com/spinyfin/mono/pull/806";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Simulate the revision having pushed its commit and moved to in_review.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    let rev_after = match db.get_work_item(&revision.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("unexpected variant: {other:?}"),
    };
    assert_eq!(
        rev_after.status,
        TaskStatus::Done,
        "in_review revision must become done (not blocked) when parent PR merges"
    );
}

/// A revision already `done` must not be touched.
#[test]
fn mark_chore_pr_merged_does_not_re_block_done_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-invalidate-done")).unwrap();
    let product_id = make_revision_product(&db, "inv-done");
    let pr_url = "https://github.com/spinyfin/mono/pull/807";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    let rev_after = match db.get_work_item(&revision.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("unexpected variant: {other:?}"),
    };
    assert_eq!(
        rev_after.status,
        TaskStatus::Done,
        "already-done revision must not be touched"
    );
    assert_eq!(
        rev_after.blocked_reason, None,
        "done revision must not acquire a blocked_reason"
    );
}

/// A merge-conflict-resolution revision is moot by construction — the PR
/// cannot merge while the conflict stands.  When the parent PR merges the
/// revision must be archived silently (no follow-up chore, no attention item).
#[test]
fn mark_chore_pr_merged_retires_moot_merge_conflict_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-moot-merge-conflict")).unwrap();
    let product_id = make_revision_product(&db, "moot-crz");
    let pr_url = "https://github.com/spinyfin/mono/pull/820";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    // Create a conflict-resolution revision the same way `conflict_watch` does.
    let crz_id = "crz_fake_for_moot_test";
    let rev_id = insert_conflict_revision_row(&db, &product_id, &parent_id, crz_id);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    assert_eq!(
        task_status(&db, &rev_id),
        "archived",
        "moot merge-conflict revision must be archived when parent PR merges",
    );

    // No standalone chore must be spawned for a moot revision.
    let chores = db.list_chores(&product_id, None, false).unwrap();
    assert!(
        !chores.iter().any(|c| c.id != parent_id),
        "no new chore must be created for a moot revision; chores: {chores:?}",
    );

    // Regression (moot-revision kanban visibility): archiving must also
    // tombstone the row — `get_work_tree` (the kanban's data source) only
    // filters on `deleted_at`, not `status`, so an archived-but-live row
    // would otherwise keep rendering (misclassified into Backlog, since
    // `WorkTask.boardColumn` has no case for `archived`).
    let conn = db.connect().unwrap();
    let deleted_at: Option<String> = conn
        .query_row("SELECT deleted_at FROM tasks WHERE id = ?1", [&rev_id], |r| r.get(0))
        .unwrap();
    assert!(deleted_at.is_some(), "archived moot revision must be tombstoned");
    drop(conn);
    let tree = db.get_work_tree(&product_id).unwrap();
    assert!(
        !tree.tasks.iter().any(|t| t.id == rev_id),
        "archived moot revision must not appear in get_work_tree output (kanban board data)",
    );
}

/// A moot revision archived silently on parent-PR-merge must not leave a
/// stale `merge_queue_state` behind — mirrors
/// `mark_chore_pr_merged_clears_merge_queue_state_on_converted_revision` but
/// for the moot (silent-archive) branch instead of the convert-to-chore one.
#[test]
fn mark_chore_pr_merged_clears_merge_queue_state_on_moot_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-moot-clears-queue")).unwrap();
    let product_id = make_revision_product(&db, "moot-crz-queue");
    let pr_url = "https://github.com/spinyfin/mono/pull/821";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let crz_id = "crz_fake_for_moot_queue_test";
    let rev_id = insert_conflict_revision_row(&db, &product_id, &parent_id, crz_id);

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET merge_queue_state = 'queued', merge_queue_detail = '{\"position\":1}' WHERE id = ?1",
        rusqlite::params![rev_id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    let conn = db.connect().unwrap();
    let (state, detail): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
            [&rev_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(state.is_none(), "moot revision archive must clear merge_queue_state");
    assert!(detail.is_none(), "moot revision archive must clear merge_queue_detail");
}

/// A CI-fix revision is moot by construction — the PR cannot merge while CI
/// is failing.  Archive it silently without creating a follow-up chore.
#[test]
fn mark_chore_pr_merged_retires_moot_ci_fix_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-moot-ci-fix")).unwrap();
    let product_id = make_revision_product(&db, "moot-ci");
    let pr_url = "https://github.com/spinyfin/mono/pull/821";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let rem_id = "rem_fake_for_moot_test";
    let rev_id = insert_ci_fix_revision_row(&db, &product_id, &parent_id, rem_id);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    assert_eq!(
        task_status(&db, &rev_id),
        "archived",
        "moot CI-fix revision must be archived when parent PR merges",
    );

    let chores = db.list_chores(&product_id, None, false).unwrap();
    assert!(
        !chores.iter().any(|c| c.id != parent_id),
        "no new chore must be created for a moot CI-fix revision; chores: {chores:?}",
    );

    // Regression ("Fix failing CI" on an
    // already-merged PR lingering on the kanban): the archived CI-fix
    // revision must vanish from get_work_tree, not just flip status.
    let tree = db.get_work_tree(&product_id).unwrap();
    assert!(
        !tree.tasks.iter().any(|t| t.id == rev_id),
        "archived moot CI-fix revision must not appear in get_work_tree output",
    );
}

/// A manually archived merge-conflict revision is already disposed of when
/// its parent PR merges: it must remain archived and must not produce a
/// redundant standalone chore.
#[test]
fn mark_chore_pr_merged_leaves_archived_moot_merge_conflict_revision_closed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-archived-moot-merge-conflict")).unwrap();
    let product_id = make_revision_product(&db, "archived-moot-crz");
    let pr_url = "https://github.com/spinyfin/mono/pull/2473";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let crz_id = "crz_fake_for_archived_moot_test";
    let rev_id = insert_conflict_revision_row(&db, &product_id, &parent_id, crz_id);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        rusqlite::params![rev_id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    assert_eq!(
        task_status(&db, &rev_id),
        "archived",
        "manual archival must remain the terminal record",
    );
    let conn = db.connect().unwrap();
    let deleted_at: Option<String> = conn
        .query_row("SELECT deleted_at FROM tasks WHERE id = ?1", [&rev_id], |r| r.get(0))
        .unwrap();
    assert!(
        deleted_at.is_none(),
        "manual archival keeps the row queryable rather than soft-deleting it"
    );
    drop(conn);

    // No standalone chore must be spawned for a moot revision.
    let chores = db.list_chores(&product_id, None, false).unwrap();
    assert!(
        !chores.iter().any(|c| c.id != parent_id),
        "no new chore must be created for an archived moot revision; chores: {chores:?}",
    );

    let tree = db.get_work_tree(&product_id).unwrap();
    assert!(
        !tree.tasks.iter().any(|t| t.id == rev_id),
        "archived moot revision must not appear in get_work_tree output",
    );
}

/// Negative case for the above: a revision archived by a human that
/// carries real review feedback (`pr_review:*`, non-moot) must be left
/// completely alone when the parent PR merges — no tombstone, no status
/// change. The discriminator is `created_via`, never the row's archived
/// status or its name.
#[test]
fn mark_chore_pr_merged_leaves_archived_pr_review_revision_untouched() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-archived-pr-review")).unwrap();
    let product_id = make_revision_product(&db, "archived-pr-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/2474";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent_id.clone())
                .description("Address review feedback: fix the off-by-one in the paginator.")
                .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_archived_review"))
                .build(),
            &checker,
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    assert_eq!(
        task_status(&db, &revision.id),
        "archived",
        "a human-archived review-feedback revision must not be touched"
    );
    let conn = db.connect().unwrap();
    let deleted_at: Option<String> = conn
        .query_row("SELECT deleted_at FROM tasks WHERE id = ?1", [&revision.id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        deleted_at.is_none(),
        "a non-moot archived revision must never be swept — only merge-conflict/CI-fix rows are"
    );
}

/// An `active` (WIP) human-filed revision must be converted to a standalone
/// chore with `autostart = true` so the work is immediately redispatched on a
/// fresh PR.  The revision itself is archived.
#[test]
fn mark_chore_pr_merged_converts_active_revision_to_autostart_chore() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-convert-active")).unwrap();
    let product_id = make_revision_product(&db, "conv-active");
    let pr_url = "https://github.com/spinyfin/mono/pull/822";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Simulate the revision being dispatched (worker running).
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    drop(conn);

    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();

    assert_eq!(
        task_status(&db, &revision.id),
        "archived",
        "active (WIP) revision must be archived after parent PR merges",
    );

    let chores = db.list_chores(&product_id, None, false).unwrap();
    let new_chore = chores.iter().find(|c| c.id != parent_id && c.name == revision.name);
    assert!(
        new_chore.is_some(),
        "a new standalone chore must be created for a WIP revision; chores: {chores:?}",
    );
    let new_chore = new_chore.unwrap();
    assert_eq!(
        new_chore.description, revision.description,
        "converted chore must carry the revision's description",
    );
    assert!(
        new_chore.autostart,
        "WIP-converted revision must yield an autostart chore (restart immediately)",
    );
    assert_eq!(new_chore.status, TaskStatus::Todo, "converted chore must start as todo");
    assert_preserved_chore_flag_rows(&db, &new_chore.id, true);

    // The archived original revision must vanish from the board; only the
    // new standalone chore should render.
    let tree = db.get_work_tree(&product_id).unwrap();
    assert!(
        !tree.tasks.iter().any(|t| t.id == revision.id),
        "archived WIP revision must not appear in get_work_tree output",
    );
}

/// `list_active_revision_executions_for_chain` returns executions with a
/// cube lease but not ones that are already terminal.
#[test]
fn list_active_revision_executions_for_chain_returns_leased_only() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-list-active-exec")).unwrap();
    let product_id = make_revision_product(&db, "lare");
    let pr_url = "https://github.com/spinyfin/mono/pull/808";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Insert a running execution WITH a cube lease.
    // Note: work_executions.priority is an i64 (0 = default); tasks.priority is TEXT.
    let exec_id = next_id("exec");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_executions
                 (id, work_item_id, kind, status, repo_remote_url, cube_lease_id,
                  cube_workspace_id, workspace_path, priority, prefer_is_soft,
                  created_at, started_at)
             VALUES (?1, ?2, 'revision_implementation', 'running',
                     'git@github.com:spinyfin/mono.git', 'lease-abc',
                     'mono-agent-001', '/tmp/ws', 0, 0,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z')",
        rusqlite::params![exec_id, revision.id],
    )
    .unwrap();

    // Insert a terminal execution (cancelled) — must NOT be returned.
    let exec_terminal = next_id("exec");
    conn.execute(
        "INSERT INTO work_executions
                 (id, work_item_id, kind, status, repo_remote_url, cube_lease_id,
                  cube_workspace_id, workspace_path, priority, prefer_is_soft,
                  created_at, finished_at)
             VALUES (?1, ?2, 'revision_implementation', 'cancelled',
                     'git@github.com:spinyfin/mono.git', 'lease-old',
                     'mono-agent-001', '/tmp/ws', 0, 0,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:05:00Z')",
        rusqlite::params![exec_terminal, revision.id],
    )
    .unwrap();
    drop(conn);

    let active = db.list_active_revision_executions_for_chain(&parent_id).unwrap();
    assert_eq!(active.len(), 1, "only the running leased execution must be returned");
    assert_eq!(active[0].id, exec_id);
}

/// `list_active_revision_executions_for_chain` returns empty for a chain
/// root with no revisions.
#[test]
fn list_active_revision_executions_for_chain_empty_for_no_revisions() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-list-exec-empty")).unwrap();
    let product_id = make_revision_product(&db, "lare-empty");
    let pr_url = "https://github.com/spinyfin/mono/pull/809";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let active = db.list_active_revision_executions_for_chain(&parent_id).unwrap();
    assert!(active.is_empty(), "chain with no revisions must yield empty vec");
}

/// Regression: `mark_chore_pr_merged` archives (and now tombstones — see
/// `block_pending_revisions_on_parent_close`) a WIP revision in the same
/// transaction that flips the chain root to `done`. The merge poller's
/// `stop_active_revision_executions` runs immediately afterward, in a
/// separate step, to force-release the WIP revision's cube lease —
/// `list_active_revision_executions_for_chain` must still find that
/// execution even though its task row is now tombstoned, or the lease
/// leaks forever.
#[test]
fn list_active_revision_executions_for_chain_finds_execution_after_revision_archived_and_tombstoned() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-list-exec-after-archive")).unwrap();
    let product_id = make_revision_product(&db, "lare-archived");
    let pr_url = "https://github.com/spinyfin/mono/pull/810";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&parent_id), &checker).unwrap();

    // Simulate the revision being dispatched (worker running with a leased
    // cube workspace), mirroring `mark_chore_pr_merged_converts_active_revision_to_autostart_chore`.
    let exec_id = next_id("exec");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![revision.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_executions
                 (id, work_item_id, kind, status, repo_remote_url, cube_lease_id,
                  cube_workspace_id, workspace_path, priority, prefer_is_soft,
                  created_at, started_at)
             VALUES (?1, ?2, 'revision_implementation', 'running',
                     'git@github.com:spinyfin/mono.git', 'lease-wip',
                     'mono-agent-001', '/tmp/ws', 0, 0,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z')",
        rusqlite::params![exec_id, revision.id],
    )
    .unwrap();
    drop(conn);

    // Parent PR merges — archives (and tombstones) the WIP revision.
    db.mark_chore_pr_merged(&parent_id, pr_url).unwrap();
    assert_eq!(task_status(&db, &revision.id), "archived");
    let conn = db.connect().unwrap();
    let deleted_at: Option<String> = conn
        .query_row("SELECT deleted_at FROM tasks WHERE id = ?1", [&revision.id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(deleted_at.is_some(), "archived revision must be tombstoned");
    drop(conn);

    // The merge poller's follow-up step must still find the WIP execution
    // to force-release its lease, even though the task row is now
    // tombstoned.
    let active = db.list_active_revision_executions_for_chain(&parent_id).unwrap();
    assert_eq!(
        active.len(),
        1,
        "the WIP revision's live execution must still be found for lease release after archival"
    );
    assert_eq!(active[0].id, exec_id);
}

// ── Revision dispatch via request_execution ───────────────────────────

/// Regression: dependency deadlock where `request_execution` (used by the
/// orphan sweep and kanban drag) produced `task_implementation` for
/// `kind=revision` tasks instead of `revision_implementation`.
///
/// After the fix:
///   - `execution.kind` must be `"revision_implementation"`
///   - `execution.pr_url` must be set to the chain-root's PR URL
///
/// The orphan sweep re-dispatch path then produces the same shape as the
/// steady-state `reconcile_revision_execution` path so the worker prompt
/// gets the correct revision prelude and cannot open a new PR.
#[test]
fn request_execution_for_revision_task_produces_revision_implementation_kind() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("req-exec-revision-kind")).unwrap();
    let product_id = make_revision_product(&db, "req-exec-kind");
    let pr_url = "https://github.com/spinyfin/mono/pull/818";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    // Insert a revision task manually (direct insert, as in chain_root tests).
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision_id.clone())
                .build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(
        exec.kind,
        ExecutionKind::RevisionImplementation,
        "request_execution must produce revision_implementation for kind=revision tasks, got {:?}",
        exec.kind,
    );
    assert_eq!(
        exec.pr_url.as_deref(),
        Some(pr_url),
        "revision execution must carry the chain-root's PR URL so the worker knows which branch to push to",
    );
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

/// Regression: re-dispatch of a revision task (orphan-sweep path) must
/// still produce `revision_implementation` kind and the correct `pr_url`.
///
/// Scenario: the first execution was `revision_implementation` and is now
/// `abandoned` (simulating a worker crash).  A subsequent call to
/// `request_execution` creates a new `ready` execution.
#[test]
fn request_execution_redispatch_of_revision_preserves_revision_kind_and_pr_url() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("req-exec-revision-redispatch")).unwrap();
    let product_id = make_revision_product(&db, "req-exec-redispatch");
    let pr_url = "https://github.com/spinyfin/mono/pull/818";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    // First dispatch.
    let first_exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision_id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(first_exec.kind, ExecutionKind::RevisionImplementation);
    assert_eq!(first_exec.pr_url.as_deref(), Some(pr_url));

    // Simulate worker crash: mark the execution as abandoned.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'abandoned' WHERE id = ?1",
            rusqlite::params![first_exec.id],
        )
        .unwrap();

    // Re-dispatch (mimics orphan sweep calling request_execution_with_live_check
    // with is_live returning false for the abandoned execution).
    let second_exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision_id.clone())
                .build(),
            |_| false,
        )
        .unwrap();

    assert_ne!(
        second_exec.id, first_exec.id,
        "re-dispatch must create a fresh execution row",
    );
    assert_eq!(
        second_exec.kind,
        ExecutionKind::RevisionImplementation,
        "re-dispatched revision must still be revision_implementation, got {:?}",
        second_exec.kind,
    );
    assert_eq!(
        second_exec.pr_url.as_deref(),
        Some(pr_url),
        "re-dispatched revision must carry the chain-root's PR URL",
    );
    assert_eq!(second_exec.status, ExecutionStatus::Ready);
}

// ── Conflict-resolution revision: stop re-dispatch once the attempt retires ──

/// Regression (mono#970): a merge-conflict revision must stop being
/// re-dispatched once its `conflict_resolutions` attempt has retired
/// (`succeeded`), even though the chore PR is still open + `in_review`.
///
/// Before the fix, `reconcile_revision_execution` only consulted the chain
/// root's `pr_url`/`status` — neither of which reflects a *resolved*
/// conflict on an open PR — so it minted a fresh `revision_implementation`
/// execution on every reconcile tick. A queued `ready` row would then be
/// picked up and `start_execution_run` would flip the revision from
/// `in_review` straight back to `active`, defeating any operator attempt to
/// move the card to Review. The attempt could accumulate 8+ executions.
///
/// After the fix: a retired attempt drops the queued execution and settles
/// the revision to `in_review`; no new execution is created.
#[test]
fn merge_conflict_revision_stops_dispatch_after_attempt_succeeds() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("crz-revision-stop-dispatch")).unwrap();
    let product_id = make_revision_product(&db, "crz-stop");
    let pr_url = "https://github.com/spinyfin/mono/pull/970";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 970,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .unwrap();
    let revision_id = insert_conflict_revision_row(&db, &product_id, &chore_id, &crz.id);
    db.set_conflict_resolution_revision_task_id(&crz.id, &revision_id)
        .unwrap();

    // First reconcile: attempt is still `pending`, so the revision dispatches
    // normally — this is the behaviour the fix must preserve.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_first = executions_for(&db, &revision_id);
    assert_eq!(
        after_first.len(),
        1,
        "a pending attempt must still dispatch the revision once: {after_first:?}",
    );
    assert_eq!(after_first[0].1, "ready");

    // Conflict resolves: the PR is now CLEAN and the attempt retires. The
    // `ready` execution from above is still queued (the exact race that
    // makes a manual move-to-Review pointless).
    db.mark_conflict_resolution_succeeded(&crz.id, None).unwrap();

    // Second reconcile: the fix must NOT mint another execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_second = executions_for(&db, &revision_id);
    assert_eq!(
        after_second.len(),
        1,
        "no new execution may be created once the attempt has retired: {after_second:?}",
    );
    assert_eq!(
        after_second[0].1, "abandoned",
        "the leftover queued execution must be abandoned so start_execution_run \
         can't flip the revision back to active",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "in_review",
        "the revision must be settled to in_review once its fix vehicle is spent",
    );

    // Third reconcile: idempotent — the in_review revision is no longer
    // dispatchable, so nothing changes and the loop stays broken.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_third = executions_for(&db, &revision_id);
    assert_eq!(
        after_third.len(),
        1,
        "reconcile must remain a no-op for a settled revision: {after_third:?}",
    );
    assert_eq!(task_status(&db, &revision_id), "in_review");
}

/// Guard against over-blocking: while the attempt is still active
/// (`pending`/`running`), a revision whose previous execution died must
/// still be re-dispatched. The fix only short-circuits *retired* attempts.
#[test]
fn merge_conflict_revision_still_redispatches_while_attempt_active() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("crz-revision-active-redispatch")).unwrap();
    let product_id = make_revision_product(&db, "crz-active");
    let pr_url = "https://github.com/spinyfin/mono/pull/971";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 971,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .unwrap();
    let revision_id = insert_conflict_revision_row(&db, &product_id, &chore_id, &crz.id);
    db.set_conflict_resolution_revision_task_id(&crz.id, &revision_id)
        .unwrap();

    // First dispatch, then simulate a dead worker (execution orphaned).
    db.reconcile_product_executions(&product_id).unwrap();
    let first = executions_for(&db, &revision_id);
    assert_eq!(first.len(), 1);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'orphaned' WHERE id = ?1",
            rusqlite::params![first[0].0],
        )
        .unwrap();

    // Attempt is still pending → reconcile must re-dispatch a fresh execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let second = executions_for(&db, &revision_id);
    assert_eq!(
        second.len(),
        2,
        "an active attempt must still re-dispatch after a worker dies: {second:?}",
    );
    assert!(
        second.iter().any(|(_, status)| status == "ready"),
        "a fresh ready execution must exist while the attempt is active: {second:?}",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "active",
        "the revision must stay dispatchable while its attempt is active",
    );
}

// ── CI-fix revision: stop re-dispatch once the attempt retires ──
//
// Symmetric sibling of the merge-conflict arm above. `reconcile_revision_execution`
// (via `retired_spawning_attempt`) keys on the task's `created_via` prefix:
// `merge-conflict:<crz_id>` → `conflict_resolutions`, `ci-fix:<id>` → `ci_remediations`.
// The merge-conflict arm is exercised by the two tests above; these mirror them for
// the `ci-fix` arm so a regression in *that* branch (a CI-fix revision minting a fresh
// `revision_implementation` execution on every reconcile tick after its
// `ci_remediations` attempt retired) can't slip through silently.

/// Regression sibling of `merge_conflict_revision_stops_dispatch_after_attempt_succeeds`
/// for the `ci-fix` arm: a CI-fix revision must stop being re-dispatched once its
/// `ci_remediations` attempt has retired (`succeeded`), even though the chore PR is
/// still open + `in_review`. After the fix: a retired attempt drops the queued
/// execution and settles the revision to `in_review`; no new execution is created.
#[test]
fn ci_fix_revision_stops_dispatch_after_attempt_succeeds() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ci-fix-revision-stop-succeeds")).unwrap();
    let product_id = make_revision_product(&db, "ci-fix-stop-ok");
    let pr_url = "https://github.com/spinyfin/mono/pull/980";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let (rem_id, revision_id) = setup_ci_fix_revision(&db, &product_id, &chore_id, pr_url, 980);

    // First reconcile: attempt is still `pending`, so the revision dispatches
    // normally — the behaviour the fix must preserve.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_first = executions_for(&db, &revision_id);
    assert_eq!(
        after_first.len(),
        1,
        "a pending attempt must still dispatch the revision once: {after_first:?}",
    );
    assert_eq!(after_first[0].1, "ready");

    // CI fix lands and the attempt retires. The `ready` execution from above is
    // still queued (the exact race that makes a manual move-to-Review pointless).
    db.mark_ci_remediation_succeeded(&rem_id, None).unwrap();

    // Second reconcile: must NOT mint another execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_second = executions_for(&db, &revision_id);
    assert_eq!(
        after_second.len(),
        1,
        "no new execution may be created once the attempt has retired: {after_second:?}",
    );
    assert_eq!(
        after_second[0].1, "abandoned",
        "the leftover queued execution must be abandoned so start_execution_run \
         can't flip the revision back to active",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "in_review",
        "the revision must be settled to in_review once its fix vehicle is spent",
    );

    // Third reconcile: idempotent — the in_review revision is no longer dispatchable.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_third = executions_for(&db, &revision_id);
    assert_eq!(
        after_third.len(),
        1,
        "reconcile must remain a no-op for a settled revision: {after_third:?}",
    );
    assert_eq!(task_status(&db, &revision_id), "in_review");
}

/// Second retired-status case for the `ci-fix` arm: a `failed` attempt is just
/// as terminal as `succeeded` for re-dispatch (must not keep minting), but
/// must NOT claim review-ready (incident-004 AI-3). A CI fix that exhausts
/// settles to `blocked` with a stable reason instead of a false `in_review`.
#[test]
fn ci_fix_revision_stops_dispatch_after_attempt_fails() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ci-fix-revision-stop-fails")).unwrap();
    let product_id = make_revision_product(&db, "ci-fix-stop-fail");
    let pr_url = "https://github.com/spinyfin/mono/pull/981";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let (rem_id, revision_id) = setup_ci_fix_revision(&db, &product_id, &chore_id, pr_url, 981);

    // First reconcile: pending attempt → dispatch once.
    db.reconcile_product_executions(&product_id).unwrap();
    let after_first = executions_for(&db, &revision_id);
    assert_eq!(
        after_first.len(),
        1,
        "a pending attempt must still dispatch the revision once: {after_first:?}",
    );
    assert_eq!(after_first[0].1, "ready");

    // The CI fix attempt fails (retires terminally).
    db.mark_ci_remediation_failed(&rem_id, "ran out of attempts").unwrap();

    // Second reconcile: no new execution; queued row abandoned; revision settled
    // to blocked — not in_review (false-success side door closed).
    db.reconcile_product_executions(&product_id).unwrap();
    let after_second = executions_for(&db, &revision_id);
    assert_eq!(
        after_second.len(),
        1,
        "no new execution may be created once the attempt has retired: {after_second:?}",
    );
    assert_eq!(
        after_second[0].1, "abandoned",
        "the leftover queued execution must be abandoned once the failed attempt retires",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "blocked",
        "a failed spawning attempt must not settle the revision to in_review \
         (incident-004 AI-3 false-success side door)",
    );
    let reason: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT blocked_reason FROM tasks WHERE id = ?1",
            rusqlite::params![revision_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        reason, "spawning_attempt_retired_unsuccessfully",
        "blocked_reason must name the failed-attempt halt",
    );

    // Third reconcile: idempotent — blocked revision is no longer dispatchable.
    db.reconcile_product_executions(&product_id).unwrap();
    assert_eq!(task_status(&db, &revision_id), "blocked");
    assert_eq!(executions_for(&db, &revision_id).len(), 1);
}

/// Guard against over-blocking on the `ci-fix` arm (sibling of
/// `merge_conflict_revision_still_redispatches_while_attempt_active`): while the
/// `ci_remediations` attempt is still active (`pending`/`running`), a revision
/// whose previous execution died must still be re-dispatched. The fix only
/// short-circuits *retired* attempts.
#[test]
fn ci_fix_revision_still_redispatches_while_attempt_active() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ci-fix-revision-active-redispatch")).unwrap();
    let product_id = make_revision_product(&db, "ci-fix-active");
    let pr_url = "https://github.com/spinyfin/mono/pull/982";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let (_rem_id, revision_id) = setup_ci_fix_revision(&db, &product_id, &chore_id, pr_url, 982);

    // First dispatch, then simulate a dead worker (execution orphaned).
    db.reconcile_product_executions(&product_id).unwrap();
    let first = executions_for(&db, &revision_id);
    assert_eq!(first.len(), 1);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'orphaned' WHERE id = ?1",
            rusqlite::params![first[0].0],
        )
        .unwrap();

    // Attempt is still pending → reconcile must re-dispatch a fresh execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let second = executions_for(&db, &revision_id);
    assert_eq!(
        second.len(),
        2,
        "an active attempt must still re-dispatch after a worker dies: {second:?}",
    );
    assert!(
        second.iter().any(|(_, status)| status == "ready"),
        "a fresh ready execution must exist while the attempt is active: {second:?}",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "active",
        "the revision must stay dispatchable while its attempt is active",
    );
}

// ── Revision completion must leave the base row in Review, never Doing ──
//
// Contract: a base task/chore that has a revision underway must REMAIN in
// `in_review` (the Review column) the whole time — while the revision is in
// flight AND after it completes. A revision is an amendment to the base
// row's already-open PR; nothing in the revision lifecycle may transition
// the base out of Review into `active` (Doing). Only an explicit
// human/merge action advances a row out of Review.
//
// The stranding vector is `start_execution_run`: its kanban auto-advance
// historically flipped any row that was not `done`/`archived`/`blocked`
// to `active`, so a stray `ready` execution that landed on the base (a
// re-dispatch race around the revision's PR push) would yank the base
// from Review into Doing the moment it started. `reconcile_revision_execution`
// band-aided this for engine-spawned *revision* rows; the base row had no
// equivalent guard, and the base kind (chore vs project_task) made no
// difference — both share the same dispatch machinery. The fix closes the
// hole at the source so both kinds are covered by one rule.

/// Create a `project_task` in `in_review` with a bound PR, mirroring
/// `make_in_review_chore` but for a project-member task. The project's
/// auto-design seed task is skipped so the project_task is itself the
/// chain root the revision is filed against.
fn make_in_review_project_task(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let project = db
        .create_project(CreateProjectInput {
            product_id: product_id.to_owned(),
            name: "Project for revision tests".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.to_owned())
                .project_id(project.id.clone())
                .name("Project task for revision tests")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![task.id, pr_url],
        )
        .unwrap();
    task.id
}

/// Shared body: with a revision filed against `base_id` (PR open, base in
/// Review), a fresh `ready` execution that lands on the base — the
/// re-dispatch race a completing revision can leave behind — must NOT
/// demote the base into `active`/Doing when it starts.
fn assert_started_execution_keeps_base_in_review(db: &WorkDb, base_id: &str) {
    // File a revision against the base so the base genuinely "has a
    // revision underway" — the precondition for the contract.
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    db.create_revision(revision_input(base_id), &checker).unwrap();
    assert_eq!(task_status(db, base_id), "in_review", "precondition");

    // Simulate the stray re-dispatch: a `ready` execution bound to the
    // base, then a worker claiming it. Construct historical state directly:
    // normal admission now refuses to create this duplicate.
    let kind = execution_kind_for_work_item(&db.connect().unwrap(), base_id).unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(base_id.to_owned())
                .kind(kind)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    assert_eq!(
        task_status(db, base_id),
        "in_review",
        "starting an execution against an in_review base must NOT demote it \
         out of Review into Doing — the revision rides the base's open PR",
    );
}

/// Base is a `chore`.
#[test]
fn revision_completion_keeps_base_chore_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-base-chore-in-review")).unwrap();
    let product_id = make_revision_product(&db, "base-chore-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/533";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);
    assert_started_execution_keeps_base_in_review(&db, &base_id);
}

/// Base is a `project_task`. Same machinery, same contract — the kind must
/// not change the outcome (the regression this guards against was a fix
/// applied to only one kind / only the revision row).
#[test]
fn revision_completion_keeps_base_project_task_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-base-pt-in-review")).unwrap();
    let product_id = make_revision_product(&db, "base-pt-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/534";
    let base_id = make_in_review_project_task(&db, &product_id, pr_url);
    assert_started_execution_keeps_base_in_review(&db, &base_id);
}

// ── Re-dispatching an in_review revision must reach `active` ───────────────

/// A `kind=revision` task that has settled to `in_review` (e.g. via
/// `reconcile_revision`'s "spawning attempt retired" path, or a worker that
/// exited without ever pushing) has no further revision child of its own —
/// unlike the base-protection tests above, there is nothing else carrying
/// the work forward. Re-dispatching it (`bossctl work start` on the
/// revision itself, or any engine-initiated re-dispatch) must advance it to
/// `active` so the kanban shows a live Doing card instead of a static
/// Review chip with an invisible worker underneath.
#[test]
fn redispatching_in_review_revision_advances_to_active() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-self-in-review-active")).unwrap();
    let product_id = make_revision_product(&db, "self-in-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/3042";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&base_id), &checker).unwrap();
    assert_eq!(revision.status, TaskStatus::Todo, "precondition");

    // Simulate the revision settling to `in_review` (e.g. its spawning
    // CI/conflict attempt retired without the revision ever pushing).
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();
    }
    assert_eq!(task_status(&db, &revision.id), "in_review", "precondition");

    // Re-dispatch the revision itself, exactly as `bossctl work start`
    // (or an engine-initiated re-dispatch) would.
    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    assert_eq!(
        task_status(&db, &revision.id),
        "active",
        "re-dispatching an in_review revision with no outstanding child must advance it \
         to active so the kanban Doing column reflects the live worker",
    );
}

/// After flat-parentage, filing a "revision of a revision" creates a *sibling* under
/// the chain root (not a nested child). Re-dispatching an `in_review`
/// revision must therefore still advance it to `active` — sequencing of
/// later siblings is handled by the chain-tail dependency gate, not by
/// nested parentage. Residual nested rows (pre-migration) still honour
/// the child guard in `start_execution_run_on_host`.
#[test]
fn redispatching_in_review_revision_with_later_sibling_advances_to_active() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-with-sibling-in-review")).unwrap();
    let product_id = make_revision_product(&db, "rev-with-sibling");
    let pr_url = "https://github.com/spinyfin/mono/pull/3044";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&base_id), &checker).unwrap();

    // Settle the revision to `in_review`, as in the sibling test above.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();
    }
    assert_eq!(task_status(&db, &revision.id), "in_review", "precondition");

    // File another revision "against" the first — stored as a sibling of
    // the first under the chain root, gated on the first via deps.
    let sibling = db.create_revision(revision_input(&revision.id), &checker).unwrap();
    assert_eq!(
        sibling.parent_task_id.as_deref(),
        Some(base_id.as_str()),
        "sibling must parent to the chain root, not the prior revision"
    );
    // r1 is still non-done (in_review), so the chain-tail gate blocks r2.
    assert!(
        matches!(task_status(&db, &sibling.id).as_str(), "todo" | "blocked"),
        "sibling must be non-terminal; got {}",
        task_status(&db, &sibling.id)
    );

    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    assert_eq!(
        task_status(&db, &revision.id),
        "active",
        "re-dispatching an in_review revision advances to active even when a later \
         sibling exists — siblings are sequenced by dependency edges, not nesting",
    );
}

/// Residual nested parentage (legacy nested rows) still defers: an `in_review`
/// revision with a non-terminal revision child must NOT advance to `active`.
#[test]
fn redispatching_in_review_revision_with_legacy_nested_child_stays_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-with-legacy-nested-child")).unwrap();
    let product_id = make_revision_product(&db, "rev-legacy-nested");
    let pr_url = "https://github.com/spinyfin/mono/pull/3045";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&base_id), &checker).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();
    }
    // Simulate a pre-flatten nested child: parent_task_id = revision.
    // insert_revision_row already sets status=todo; leave it non-terminal.
    let _child_id = insert_revision_row(&db, &product_id, &revision.id);
    assert_eq!(task_status(&db, &revision.id), "in_review", "precondition");

    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    assert_eq!(
        task_status(&db, &revision.id),
        "in_review",
        "legacy nested child still blocks the parent revision from advancing to active",
    );
}

/// A delivered base refuses fresh implementation admission even without a
/// revision child. Historical queued duplicates must also preserve Review
/// when they start; automated reviews use their dedicated admission path.
#[test]
fn redispatching_in_review_base_with_no_revision_stays_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("base-no-rev-in-review-active")).unwrap();
    let product_id = make_revision_product(&db, "base-no-rev");
    let pr_url = "https://github.com/spinyfin/mono/pull/3043";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);

    let error = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(base_id.clone()).build(),
            |_| false,
        )
        .unwrap_err();
    assert!(error.to_string().contains("bound PR"));
    assert!(db.list_executions(Some(&base_id)).unwrap().is_empty());
    // A historical queued duplicate must also leave the base in review
    // if it reaches the worker-start path after admission has been fixed.
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(base_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    assert_eq!(
        task_status(&db, &base_id),
        "in_review",
        "re-dispatching an in_review non-revision base must NOT advance it to active — \
         only a kind=revision task's own re-dispatch is the sanctioned continuation",
    );
}

// ── Transcript-path recording for conflict-resolution revision executions ──

/// Conflicting-revision regression guard: a conflict-resolution revision
/// execution that IS dispatched (while the `conflict_resolutions` attempt is
/// still active) must record `transcript_path` in `work_runs` when the
/// worker fires a hook with the path.
///
/// The failure mode: `set_run_transcript_path_if_unset` receives
/// `RowMissing` when there is no `work_runs` row for the execution (the
/// execution was abandoned before dispatch). This test verifies the HAPPY
/// path — when the attempt is active and the scheduler calls
/// `start_execution_run`, the `work_runs` row IS created, and the transcript
/// path CAN be recorded. A separate test covers the abandoned-before-dispatch
/// path (no `work_runs` row → `has_run_row_for_execution` returns false).
#[test]
fn conflict_resolution_revision_execution_records_transcript_path() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("crz-transcript-path")).unwrap();
    let product_id = make_revision_product(&db, "crz-transcript");
    let pr_url = "https://github.com/spinyfin/mono/pull/1291";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    // Insert a `conflict_resolutions` attempt (still `pending` / active).
    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 1291,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-sha-1".into()),
            head_sha_before: Some("head-sha-1".into()),
        })
        .unwrap()
        .unwrap();

    // Create the revision task as `conflict_watch::maybe_spawn_conflict_revision`
    // would (created_via = "merge-conflict:<crz_id>").
    let revision_id = insert_conflict_revision_row(&db, &product_id, &chore_id, &crz.id);
    db.set_conflict_resolution_revision_task_id(&crz.id, &revision_id)
        .unwrap();

    // Reconcile: attempt is still active → a `revision_implementation`
    // execution is created with status = `ready`.
    enable_autostart(&db, &revision_id);
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1, "one execution should be created");
    assert_eq!(execs[0].1, "ready");
    let exec_id = &execs[0].0;

    // Precondition: no work_runs row yet.
    assert!(
        !db.has_run_row_for_execution(exec_id).unwrap(),
        "precondition: no work_runs row before start_execution_run",
    );

    // Simulate the scheduler dispatching the execution.
    let (_, run) = db
        .start_execution_run(
            exec_id,
            "worker-conflict-1",
            "mono",
            "lease-crz-1",
            "mono-agent-064",
            "/tmp/mono-agent-064",
        )
        .unwrap();

    // Now a work_runs row exists.
    assert!(
        db.has_run_row_for_execution(exec_id).unwrap(),
        "work_runs row must exist after start_execution_run",
    );
    assert!(
        db.transcript_path_for_execution(exec_id).unwrap().is_none(),
        "transcript_path must be NULL at run start",
    );

    // Simulate the worker's first hook event reporting its transcript path.
    let transcript_path = "/tmp/mono-agent-064/.boss/session.jsonl";
    let outcome = db.set_run_transcript_path_if_unset(exec_id, transcript_path).unwrap();
    assert!(
        matches!(outcome, SetRunTranscriptPathOutcome::Updated),
        "set_run_transcript_path_if_unset must return Updated for a new run; got {outcome:?}",
    );

    // Confirm the path is readable via the execution-id namespace.
    let recorded = db.transcript_path_for_execution(exec_id).unwrap();
    assert_eq!(
        recorded.as_deref(),
        Some(transcript_path),
        "transcript_path must be retrievable via transcript_path_for_execution",
    );

    // The run row's id must match the run we started.
    let _ = run; // run.id is the work_runs id; path was keyed on execution_id, both must agree.
}

/// Companion test: a conflict-resolution revision execution that was abandoned
/// BEFORE the scheduler dispatched it has no `work_runs` row.
/// `has_run_row_for_execution` must return `false` so the `TailRunTranscript`
/// handler can surface a clear "never dispatched" message instead of the
/// generic "no transcript path recorded" error.
#[test]
fn abandoned_conflict_resolution_revision_execution_has_no_run_row() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("crz-abandoned-no-run")).unwrap();
    let product_id = make_revision_product(&db, "crz-abandoned");
    let pr_url = "https://github.com/spinyfin/mono/pull/1292";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let crz = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 1292,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-sha-2".into()),
            head_sha_before: Some("head-sha-2".into()),
        })
        .unwrap()
        .unwrap();
    let revision_id = insert_conflict_revision_row(&db, &product_id, &chore_id, &crz.id);
    db.set_conflict_resolution_revision_task_id(&crz.id, &revision_id)
        .unwrap();

    // First reconcile: attempt is active → execution created with status=ready.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1);
    let exec_id = &execs[0].0.clone();
    assert_eq!(execs[0].1, "ready");

    // Conflict resolves before the scheduler picks up the execution.
    db.mark_conflict_resolution_succeeded(&crz.id, None).unwrap();

    // Second reconcile: execution is abandoned (no worker ran).
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].1, "abandoned", "execution must be abandoned");

    // No work_runs row — the scheduler never called start_execution_run.
    assert!(
        !db.has_run_row_for_execution(exec_id).unwrap(),
        "abandoned execution must have no work_runs row; the TailRunTranscript handler \
         must surface NeverDispatched rather than KnownNoTranscript",
    );

    // transcript_path_for_execution must return None (consistent with current behaviour).
    assert!(
        db.transcript_path_for_execution(exec_id).unwrap().is_none(),
        "no transcript path must be recorded for an execution that was never dispatched",
    );
}

// ── Per-PR single-writer guard: live_execution_elsewhere_in_chain ──────────

/// A revision must see the chain root's live execution: the root (the task
/// that owns the PR) is a chain member, so a `running` execution on it blocks
/// any sibling revision's dispatch onto the shared jj backing store.
#[test]
fn live_execution_elsewhere_in_chain_finds_live_root_from_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-live-root-from-rev")).unwrap();
    let product_id = make_revision_product(&db, "live-root");
    let pr_url = "https://github.com/spinyfin/mono/pull/1577";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();

    // A live (running) resume on the chain root.
    let root_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    let found = db.live_execution_elsewhere_in_chain(&revision.id).unwrap();
    assert_eq!(
        found.map(|e| e.id),
        Some(root_exec.id),
        "a revision must observe the chain root's live implementation execution",
    );
}

/// Symmetrically, the chain root must see a revision's live execution — a
/// conflict-resolution worker rebasing the stack must block the root resume.
#[test]
fn live_execution_elsewhere_in_chain_finds_live_revision_from_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-live-rev-from-root")).unwrap();
    let product_id = make_revision_product(&db, "live-rev");
    let pr_url = "https://github.com/spinyfin/mono/pull/1815";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();

    let rev_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::WaitingHuman)
                .build(),
        )
        .unwrap();

    let found = db.live_execution_elsewhere_in_chain(&root_id).unwrap();
    assert_eq!(
        found.map(|e| e.id),
        Some(rev_exec.id),
        "the chain root must observe a revision's live execution",
    );
}

/// The work item's OWN execution and TERMINAL executions are ignored — only
/// a live execution on a DIFFERENT chain member counts.
#[test]
fn live_execution_elsewhere_in_chain_ignores_self_and_terminal() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-live-ignores")).unwrap();
    let product_id = make_revision_product(&db, "ignores");
    let pr_url = "https://github.com/spinyfin/mono/pull/300";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();

    // Live execution on the ROOT itself — must be excluded when scanning
    // from the root (it's the work item we're asking about).
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(root_id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    // A TERMINAL execution on the revision — must not count as live.
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(revision.id.clone())
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Completed)
            .build(),
    )
    .unwrap();

    assert!(
        db.live_execution_elsewhere_in_chain(&root_id).unwrap().is_none(),
        "scanning from the root must exclude the root's own live exec and the revision's terminal exec",
    );
}

/// A chore with no revisions is a single-member chain, so a live execution on
/// it never registers as an "elsewhere" sibling — the guard is a no-op and
/// preserves the historical per-work-item behaviour for chain-less work.
#[test]
fn live_execution_elsewhere_in_chain_noop_for_choreless_chain() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("chain-live-choreless")).unwrap();
    let product_id = make_revision_product(&db, "choreless");
    let chore_id = make_chore_root(&db, &product_id, "solo");

    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    assert!(
        db.live_execution_elsewhere_in_chain(&chore_id).unwrap().is_none(),
        "a chore with no revisions must report no chain sibling",
    );
}

// ── Reviewer-fallback single-live-worker guard ─────────────────────────────

/// Helper: a chore held in `active` (Doing) with a bound PR url.
fn make_active_chore_with_pr(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let id = make_in_review_chore(db, product_id, pr_url);
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![id],
    )
    .unwrap();
    id
}

/// The reviewer-fallback must NOT advance active→in_review while a live
/// IMPLEMENTATION execution is working the task (concurrent implementation): doing so
/// strands the implementation worker in the Review lane with no Doing card.
#[test]
fn reviewer_fallback_refuses_while_impl_exec_live() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reviewer-refuse-impl-live")).unwrap();
    let product_id = make_revision_product(&db, "refuse-impl");
    let pr_url = "https://github.com/spinyfin/mono/pull/1577";
    let chore_id = make_active_chore_with_pr(&db, &product_id, pr_url);

    // A stale/timed-out pr_review execution is what surfaces this task as a
    // fallback candidate — but a live implementation resume is also present.
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_id.clone())
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Abandoned)
            .build(),
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    let advanced = db.advance_pending_review_task_to_in_review(&chore_id).unwrap();
    assert!(
        !advanced,
        "must refuse to advance while a live implementation execution is working the task",
    );
    let task = query_task(&db.connect().unwrap(), &chore_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Active, "task must stay in Doing");
}

/// A live `pr_review` execution has not produced a result yet, so the
/// reviewer-fallback must keep its row in Doing.
#[test]
fn reviewer_fallback_keeps_live_reviewer_in_doing() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reviewer-advance-reviewer")).unwrap();
    let product_id = make_revision_product(&db, "advance-rev");
    let pr_url = "https://github.com/spinyfin/mono/pull/42";
    let chore_id = make_active_chore_with_pr(&db, &product_id, pr_url);

    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_id.clone())
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();

    let advanced = db.advance_pending_review_task_to_in_review(&chore_id).unwrap();
    assert!(
        !advanced,
        "a live pr_review execution must not advance before writing a result"
    );
    let task = query_task(&db.connect().unwrap(), &chore_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Active);
}

/// A cycle root in `in_review` MUST stay `in_review` when a `pr_review`
/// execution starts against it: per `tools/boss/docs/designs/work-kanban.md`'s
/// cycle-root status contract, a row that has reached Review stays there for
/// the life of its PR, including while an automated review pass runs
/// against it. The row stays in Review the whole time, and the derived
/// `ai_reviewing` / `ai_review_state` fields carry the "a pass is running"
/// signal instead of a status write.
#[test]
fn starting_pr_review_keeps_in_review_base_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-start-keeps-in-review")).unwrap();
    let product_id = make_revision_product(&db, "review-start-keeps-in-review");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/43");
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    db.start_execution_run(
        &review.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|card| card.id == chore_id).unwrap();
    assert_eq!(
        card.status,
        TaskStatus::InReview,
        "a pr_review execution starting must NEVER pull an in_review row back to Doing"
    );
    assert!(
        card.ai_reviewing,
        "the Review-lane card must still be able to tell a review pass is running"
    );
    assert_eq!(card.ai_review_state.as_deref(), Some("reviewing"));
}

/// `start_execution_run` still clears `autostart` for a `pr_review`
/// execution even though the row's status no longer moves — autostart's
/// single-shot consumption is independent of the status-advance guard.
#[test]
fn start_execution_run_pr_review_still_clears_autostart() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-start-clears-autostart")).unwrap();
    let product_id = make_revision_product(&db, "review-start-clears-autostart");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/44");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 1 WHERE id = ?1",
            rusqlite::params![chore_id],
        )
        .unwrap();

    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &review.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let task = query_task(&db.connect().unwrap(), &chore_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::InReview, "status must not move");
    assert!(!task.autostart, "autostart must still be consumed on run start");
}

/// An unrelated implementation execution must preserve `autostart` on a
/// Review-lane cycle root. Only `pr_review` consumes this flag without a
/// status advance; every other execution kind leaves it intact.
#[test]
fn start_execution_run_non_review_keeps_autostart_on_in_review_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("non-review-keeps-review-autostart")).unwrap();
    let product_id = make_revision_product(&db, "non-review-keeps-review-autostart");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/44");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 1 WHERE id = ?1",
            rusqlite::params![chore_id],
        )
        .unwrap();

    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &execution.id,
        "implementation-worker",
        "implementation-repo",
        "implementation-lease",
        "implementation-workspace",
        "/tmp/implementation-workspace",
    )
    .unwrap();

    let task = query_task(&db.connect().unwrap(), &chore_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::InReview, "status must not move");
    assert!(task.autostart, "non-review execution must not consume autostart");
}

/// A non-`pr_review` execution starting must behave exactly as before this
/// change: an ordinary `todo` task's status still advances to `active` when
/// its execution starts. This change only narrows the `in_review` guard for
/// `pr_review`; every other kind's happy path is untouched.
#[test]
fn start_execution_run_non_pr_review_still_advances_todo_to_active() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("non-pr-review-advances")).unwrap();
    let product_id = make_revision_product(&db, "non-pr-review-advances");
    let chore = create_test_chore_manual(&db, &product_id, "Ordinary chore");

    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .explicit_start(true)
                .work_item_id(chore.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(&exec.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();

    let task = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
    assert_eq!(
        task.status,
        TaskStatus::Active,
        "a non-pr_review execution starting must still advance an ordinary task to Doing"
    );
}

/// A `kind = 'revision'` row in `in_review` with a live non-terminal
/// revision child of its own is exactly the case the status-advance guard
/// above refuses to move — a duplicate/stray run must not act on a row that
/// already has a live child. `autostart` must stay symmetric with that: no
/// run was sanctioned to start against this row, so `autostart` must NOT be
/// consumed. The autostart and status guards differ only in the `pr_review`
/// disjunct and must remain symmetric.
#[test]
fn start_execution_run_does_not_clear_autostart_for_revision_with_live_child() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("rev-live-child-keeps-autostart")).unwrap();
    let product_id = make_revision_product(&db, "rev-live-child-autostart");
    let pr_url = "https://github.com/spinyfin/mono/pull/3046";
    let base_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&base_id), &checker).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', autostart = 1 WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();
    }
    // Legacy nested child: parent_task_id = revision, non-terminal status.
    let _child_id = insert_revision_row(&db, &product_id, &revision.id);
    assert_eq!(task_status(&db, &revision.id), "in_review", "precondition");

    let exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    db.start_execution_run(
        &exec.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    let task = query_task(&db.connect().unwrap(), &revision.id).unwrap().unwrap();
    assert_eq!(
        task.status,
        TaskStatus::InReview,
        "legacy nested child still blocks status advance"
    );
    assert!(
        task.autostart,
        "no run was sanctioned to start against a row a live child blocks — autostart must not be consumed"
    );
}

/// Runtime instrumentation counts every card without introducing per-card queries.
#[test]
fn get_work_tree_instrumented_reports_batched_task_runtimes() {
    let queries = measured_task_runtime_queries(1);
    for count in [5, 20] {
        assert_eq!(
            measured_task_runtime_queries(count),
            queries,
            "runtime queries for {count} cards"
        );
    }
}

fn measured_task_runtime_queries(count: usize) -> i64 {
    use boss_metrics::population_timing::{PopulationTrace, segment};
    use std::time::Instant;

    let db = crate::test_support::open_with_cached_schema(temp_db_path("pop-timing-batched")).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();

    for i in 0..count {
        let chore = create_test_chore(&db, product.id.clone(), format!("Chore {i}"));
        // Every card needs both execution and run data.
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.create_run(CreateRunInput {
            execution_id: execution.id.clone(),
            agent_id: "agent_1".to_owned(),
            status: Some("active".to_owned()),
            error_text: None,
            result_summary: None,
            transcript_path: None,
            artifacts_path: None,
            started_at: Some("100".to_owned()),
            finished_at: None,
        })
        .unwrap();
    }

    let mut trace = PopulationTrace::new(product.id.clone(), "req-batched", Some(1), Instant::now());
    let tree = db.get_work_tree_instrumented(&product.id, &mut trace).unwrap();
    assert_eq!(tree.chores.len(), count);
    assert_eq!(tree.task_runtimes.len(), count);

    let (_dur, rows, db_queries) = trace
        .segment_counts(segment::DB_TASK_RUNTIMES)
        .expect("db.task_runtimes segment must be recorded");
    assert_eq!(rows, Some(count as i64), "one runtime row per item");
    let queries = db_queries.expect("runtime statements must be measured");
    assert!(queries > 0);

    // The bulk chores query, by contrast, is a single statement — no
    // per-row count is attributed to it.
    let (_dur, chore_rows, chore_queries) = trace
        .segment_counts(segment::DB_CHORES)
        .expect("db.chores segment must be recorded");
    assert_eq!(chore_rows, Some(count as i64));
    assert_eq!(chore_queries, None);

    // The uninstrumented wrapper returns the identical tree with no trace.
    let plain = db.get_work_tree(&product.id).unwrap();
    assert_eq!(plain.chores.len(), count);
    queries
}

// ── Execution-status regression: revision rows must not jump to in_review ─────────
// while their execution is live.

/// Execution-status regression: `reconcile_revision_execution` must NOT create a
/// duplicate `ready` execution when the revision task already has a live
/// (`running` or `waiting_human`) execution. Before the fix the `_ =>` arm
/// fired for every reconcile tick while the execution was `waiting_human`
/// (because `waiting_human.can_reconcile()` is `false`, so neither of the two
/// update arms matched), producing an unbounded cascade of `ready` rows that
/// each spawned a fresh worker — up to 8+ concurrent workers on the same
/// revision task.
///
/// After the fix a new arm explicitly matches `is_live()` executions and
/// returns early without creating anything.
#[test]
fn reconcile_does_not_create_duplicate_execution_for_live_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-no-dup-live")).unwrap();
    let product_id = make_revision_product(&db, "no-dup-live");
    let pr_url = "https://github.com/spinyfin/mono/pull/1425";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    // First reconcile creates the initial ready execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1, "first reconcile must create exactly one execution");
    assert_eq!(execs[0].1, "ready");

    // Simulate pane spawn: coordinator sets task active, execution → waiting_human.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'waiting_human' WHERE id = ?1",
        rusqlite::params![execs[0].0],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![revision_id],
    )
    .unwrap();
    drop(conn);

    // Second reconcile — the live execution guard must prevent a duplicate.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs_after = executions_for(&db, &revision_id);
    assert_eq!(
        execs_after.len(),
        1,
        "reconcile must not create a duplicate execution while a live one exists: {execs_after:?}",
    );
    assert_eq!(
        task_status(&db, &revision_id),
        "active",
        "revision must remain active while its execution is live",
    );

    // Third reconcile: idempotent — still no duplicate.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs_third = executions_for(&db, &revision_id);
    assert_eq!(
        execs_third.len(),
        1,
        "repeated reconcile must remain idempotent for live revision: {execs_third:?}",
    );
}

/// Variant: same guard applies when the execution is `running` (not just
/// `waiting_human`). A running execution is also `is_live()` and must not
/// receive a duplicate.
#[test]
fn reconcile_does_not_create_duplicate_execution_for_running_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-no-dup-running")).unwrap();
    let product_id = make_revision_product(&db, "no-dup-running");
    let pr_url = "https://github.com/spinyfin/mono/pull/1426";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    // First reconcile creates the initial ready execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].1, "ready");

    // Simulate execution in running state.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        rusqlite::params![execs[0].0],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![revision_id],
    )
    .unwrap();
    drop(conn);

    // Reconcile must not create a duplicate.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs_after = executions_for(&db, &revision_id);
    assert_eq!(
        execs_after.len(),
        1,
        "reconcile must not create a duplicate execution while execution is running: {execs_after:?}",
    );
    assert_eq!(task_status(&db, &revision_id), "active");
}

/// All-terminal execution regression: the "no duplicate" guard must ALSO fire when
/// the task's latest live execution is a DIFFERENT kind — e.g. a `pr_review`
/// reviewing the revision's contribution to the parent PR. Before the
/// cross-kind guard none of the `RevisionImplementation`-keyed match arms
/// matched, so `reconcile_revision_execution` fell to `_ =>` and minted a
/// fresh `revision_implementation`. The redundant-spawn guard abandoned it,
/// leaving an `abandoned` duplicate as the task's NEWEST row — which then
/// shadowed the genuinely-completed revision in `agents status`.
#[test]
fn reconcile_does_not_create_duplicate_when_pr_review_live() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-no-dup-pr-review")).unwrap();
    let product_id = make_revision_product(&db, "no-dup-pr-review");
    let pr_url = "https://github.com/spinyfin/mono/pull/1500";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    let revision_id = insert_revision_row(&db, &product_id, &parent_id);

    // First reconcile creates the initial ready revision_implementation.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs = executions_for(&db, &revision_id);
    assert_eq!(execs.len(), 1, "first reconcile must create exactly one execution");
    let revision_exec_id = execs[0].0.clone();

    // Simulate: the revision worker ran and completed successfully, then a
    // pr_review execution was dispatched for the same revision task and is
    // now live (reviewer pane alive → running). The task stays `active`.
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        rusqlite::params![revision_exec_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![revision_id],
    )
    .unwrap();
    drop(conn);

    let pr_review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    // Force the pr_review to be unambiguously the latest row by created_at
    // (now_string is epoch-seconds granularity, so same-second creates would
    // otherwise tie and fall back to non-deterministic id string ordering).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = '9999999999' WHERE id = ?1",
            rusqlite::params![pr_review.id],
        )
        .unwrap();

    // Reconcile again — the cross-kind live guard must prevent a duplicate
    // revision_implementation while the pr_review is live.
    db.reconcile_product_executions(&product_id).unwrap();
    let execs_after = executions_for(&db, &revision_id);
    assert_eq!(
        execs_after.len(),
        2,
        "reconcile must not create a duplicate revision_implementation while a \
         live pr_review is attached: {execs_after:?}",
    );

    // And the runtime/agents-status view surfaces the live pr_review — never
    // a phantom. With no duplicate created there is nothing abandoned.
    let runtime = db.get_task_runtime(&revision_id).unwrap();
    assert_eq!(
        runtime.execution_id.as_deref(),
        Some(pr_review.id.as_str()),
        "runtime must point at the live pr_review, not a phantom",
    );
}

// `create_revision`'s default `effort_level` derivation for design-family
// chain roots (kind `design`/`investigation`, transitively through a
// revision chain) — unrelated to worker dispatch model selection, which
// resolves via the ordinary effort-level→model table (`effort.rs`) for
// every kind.

/// Create a project (auto-creating its `kind=design` seed task), mark that
/// design task "in review" with `pr_url`, and return the design task's id —
/// a design-family revision-chain-root fixture.
fn make_in_review_design_task(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product_id)
                .name("Design-family fixture project")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let design = db
        .list_tasks(product_id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("project should have an auto-created design task");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        params![design.id, pr_url],
    )
    .unwrap();
    design.id
}

/// Create an `investigation` task, mark it "in review" with `pr_url`, and
/// return its id — the other design-family kind, product-scoped (no
/// project needed).
fn make_in_review_investigation(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let task = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product_id)
                .name("Investigation fixture")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        params![task.id, pr_url],
    )
    .unwrap();
    task.id
}

// ── create_revision: design-family default effort ──────────────────────────

#[test]
fn create_revision_defaults_to_large_effort_for_design_task_parent() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("default-large-design")).unwrap();
    let product_id = make_revision_product(&db, "default-large-design");
    let design_id = make_in_review_design_task(&db, &product_id, "https://github.com/spinyfin/mono/pull/920");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&design_id), &checker).unwrap();
    assert_eq!(
        revision.effort_level,
        Some(boss_protocol::EffortLevel::Large),
        "a revision of a design task with no explicit --effort defaults to large"
    );
}

#[test]
fn create_revision_defaults_to_large_effort_for_investigation_parent() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("default-large-investigation")).unwrap();
    let product_id = make_revision_product(&db, "default-large-investigation");
    let investigation_id = make_in_review_investigation(&db, &product_id, "https://github.com/spinyfin/mono/pull/921");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&investigation_id), &checker).unwrap();
    assert_eq!(
        revision.effort_level,
        Some(boss_protocol::EffortLevel::Large),
        "a revision of an investigation task with no explicit --effort defaults to large"
    );
}

#[test]
fn create_revision_of_revision_of_design_task_still_defaults_to_large() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("default-large-chain")).unwrap();
    let product_id = make_revision_product(&db, "default-large-chain");
    let design_id = make_in_review_design_task(&db, &product_id, "https://github.com/spinyfin/mono/pull/922");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let r1 = db.create_revision(revision_input(&design_id), &checker).unwrap();
    assert_eq!(r1.effort_level, Some(boss_protocol::EffortLevel::Large));

    let r2 = db.create_revision(revision_input(&r1.id), &checker).unwrap();
    assert_eq!(
        r2.effort_level,
        Some(boss_protocol::EffortLevel::Large),
        "a revision-of-a-revision of a design task still defaults to large"
    );
}

#[test]
fn create_revision_explicit_effort_overrides_design_family_default() {
    // Effort-precedence regression: an explicit --effort must always win over the
    // design-family default, on either side (up or down).
    let db = crate::test_support::open_with_cached_schema(temp_db_path("explicit-overrides-default")).unwrap();
    let product_id = make_revision_product(&db, "explicit-overrides-default");
    let design_id = make_in_review_design_task(&db, &product_id, "https://github.com/spinyfin/mono/pull/923");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let input = CreateRevisionInput::builder()
        .parent_task_id(design_id)
        .description("mechanical doc-typo fix")
        .effort_level(boss_protocol::EffortLevel::Small)
        .build();
    let revision = db.create_revision(input, &checker).unwrap();
    assert_eq!(
        revision.effort_level,
        Some(boss_protocol::EffortLevel::Small),
        "an explicit --effort on a design-family revision must be stored verbatim"
    );
}

#[test]
fn create_revision_persists_explicit_effort_provenance_and_leaves_it_unset_when_omitted() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("revision-effort-provenance")).unwrap();
    let product_id = make_revision_product(&db, "revision-effort-provenance");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/925");
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    let without_provenance = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert!(without_provenance.effort_matched_rule.is_none());
    assert!(without_provenance.effort_reasons.is_none());

    let with_provenance = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent_id.clone())
                .description("persist explicit effort provenance")
                .effort_level(boss_protocol::EffortLevel::Medium)
                .effort_matched_rule("rule 8 (fallback)")
                .effort_reasons("touches CLI and engine")
                .build(),
            &checker,
        )
        .unwrap();
    assert_eq!(
        with_provenance.effort_matched_rule.as_deref(),
        Some("rule 8 (fallback)")
    );
    assert_eq!(
        with_provenance.effort_reasons.as_deref(),
        Some("touches CLI and engine")
    );

    let read_back = match db.get_work_item(&with_provenance.id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        item => panic!("expected revision task, got {item:?}"),
    };
    assert_eq!(read_back.effort_matched_rule, with_provenance.effort_matched_rule);
    assert_eq!(read_back.effort_reasons, with_provenance.effort_reasons);
}

#[test]
fn create_revision_still_defaults_to_small_for_non_design_family_parent() {
    // Regression guard: the design-family carve-out must not change the
    // existing default for ordinary chore/task parents (revision-tasks.md
    // §Q7). Covered indirectly by `create_revision_inherits_product_and_project_from_root`;
    // pinned here explicitly next to the design-family cases for contrast.
    let db = crate::test_support::open_with_cached_schema(temp_db_path("default-small-unchanged")).unwrap();
    let product_id = make_revision_product(&db, "default-small-unchanged");
    let pr_url = "https://github.com/spinyfin/mono/pull/924";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&chore_id), &checker).unwrap();
    assert_eq!(revision.effort_level, Some(boss_protocol::EffortLevel::Small));
}
