use super::*;
use boss_protocol::TaskCiOverallState;

const MIGRATION_ID: &str = "20261214_0125_ci_observed_head_sha";

/// Named-era upgrade test for `20261214_0125_ci_observed_head_sha`:
/// removing the ledger id and column, seeding rows with every combination of
/// `pr_head_sha` and `ci_required_state`, and re-opening `WorkDb` must add the
/// column and backfill `ci_observed_head_sha = pr_head_sha` only for rows that
/// had both a non-blank `pr_head_sha` and a non-null `ci_required_state`.
#[test]
fn ci_observed_head_sha_migration_backfills_polled_rows_and_is_idempotent() {
    let (_dir, path) = disk_db_path("ci-observed-head-sha-migration");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("CiObservedHeadMigration")
                .repo_remote_url("git@example.com:example/repo.git")
                .build(),
        )
        .unwrap();

    let make_chore = |name: &str| {
        db.create_chore(CreateChoreInput::builder().product_id(&product.id).name(name).build())
            .unwrap()
            .id
    };

    let polled = make_chore("Polled PR");
    let unpolled = make_chore("Unpolled PR with head");
    let blank_sha = make_chore("Blank head SHA");
    let null_sha = make_chore("Null head SHA");
    let no_pr = make_chore("No PR");

    {
        let conn = db.connect().unwrap();
        // Roll back only this named-era migration (column + ledger row).
        boss_activity_ledger::drop_for_upgrade_test(&conn).unwrap();
        conn.execute_batch(&format!(
            "ALTER TABLE tasks DROP COLUMN ci_observed_head_sha;
             DELETE FROM schema_migrations WHERE id = '{MIGRATION_ID}';"
        ))
        .unwrap();
        assert!(
            !crate::schema_init::table_has_column(&conn, "tasks", "ci_observed_head_sha").unwrap(),
            "pre-migration fixture must not have ci_observed_head_sha"
        );

        conn.execute(
            "UPDATE tasks
                SET pr_url = 'https://github.com/example/repo/pull/1',
                    pr_head_sha = 'sha-polled',
                    ci_required_state = 'pass',
                    pr_state_polled_at = '2026-12-13T12:00:00Z'
              WHERE id = ?1",
            [&polled],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks
                SET pr_url = 'https://github.com/example/repo/pull/2',
                    pr_head_sha = 'sha-unpolled',
                    ci_required_state = NULL
              WHERE id = ?1",
            [&unpolled],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks
                SET pr_url = 'https://github.com/example/repo/pull/3',
                    pr_head_sha = '   ',
                    ci_required_state = 'pass'
              WHERE id = ?1",
            [&blank_sha],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks
                SET pr_url = 'https://github.com/example/repo/pull/4',
                    pr_head_sha = NULL,
                    ci_required_state = 'fail'
              WHERE id = ?1",
            [&null_sha],
        )
        .unwrap();
    }
    drop(db);

    // Re-opening runs the pending migration.
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let observed_of = |db: &WorkDb, id: &str| -> Option<String> {
        db.connect()
            .unwrap()
            .query_row("SELECT ci_observed_head_sha FROM tasks WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    };

    let ledger_count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
            [MIGRATION_ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ledger_count, 1);

    assert_eq!(observed_of(&db, &polled).as_deref(), Some("sha-polled"));
    assert_eq!(observed_of(&db, &unpolled), None);
    assert_eq!(observed_of(&db, &blank_sha), None);
    assert_eq!(observed_of(&db, &null_sha), None);
    assert_eq!(observed_of(&db, &no_pr), None);

    // Verify the projected `ci_state` reflects the backfill: already-polled row
    // keeps its passing state, while unpolled row stays unknown.
    let polled_item = db.get_work_item(&polled).unwrap();
    let WorkItem::Chore(polled_task) = polled_item else {
        panic!("expected chore");
    };
    let polled_ci = polled_task.ci_state.expect("polled chore must project ci_state");
    assert_eq!(polled_ci.state, TaskCiOverallState::Passing);
    assert_eq!(polled_ci.head_sha.as_deref(), Some("sha-polled"));

    let unpolled_item = db.get_work_item(&unpolled).unwrap();
    let WorkItem::Chore(unpolled_task) = unpolled_item else {
        panic!("expected chore");
    };
    let unpolled_ci = unpolled_task.ci_state.expect("unpolled PR chore must project ci_state");
    assert_eq!(unpolled_ci.state, TaskCiOverallState::Unknown);
    assert_eq!(unpolled_ci.head_sha, None);

    // Re-running the migration when the column already exists must not
    // overwrite an existing `ci_observed_head_sha` after `pr_head_sha` moves.
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET pr_head_sha = 'sha-newer' WHERE id = ?1", [&polled])
            .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
    }
    drop(db);

    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(
        observed_of(&db, &polled).as_deref(),
        Some("sha-polled"),
        "migration replay must not overwrite an existing ci_observed_head_sha"
    );
}
