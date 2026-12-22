//! Append-only storage and board/item projection for small-overage file-count
//! allowances (`limit < files <= ceil(limit * 1.1)`).
//!
//! Each allowance is recorded against the originating work item and, when that
//! item is a `Revision`, also mirrored onto its PR-owning chain root so the PR
//! card, review guide, and merge-gate surfaces always display the latest
//! cumulative overage plainly.

use std::collections::HashMap;

use boss_protocol::{FileCountAllowance, FileCountBypassSpec, Task, TaskKind};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::Result;
use crate::schema_init::table_exists;

pub(crate) const MIGRATION_ID: &str = "20261206_1730_file_count_small_overage_allowances";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_item_file_count_allowances (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             work_item_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             files INTEGER NOT NULL,
             file_limit INTEGER NOT NULL,
             execution_id TEXT NOT NULL,
             recorded_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_work_item_file_count_allowances_work_item_id_id
             ON work_item_file_count_allowances (work_item_id, id DESC);",
    )?;
    install_journal_triggers(conn)
}

/// Item-scoped `board_changes` triggers for `work_item_file_count_allowances`.
/// Named `board_changes_*` so `board_projection_schema::refine_triggers`
/// recreates them.
pub(super) fn install_journal_triggers(conn: &Connection) -> Result<()> {
    if table_exists(conn, "work_item_file_count_allowances")? && table_exists(conn, "board_changes")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_work_item_file_count_allowances_INSERT
             AFTER INSERT ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'work_item_file_count_allowances' WHERE NEW.work_item_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_work_item_file_count_allowances_UPDATE
             AFTER UPDATE OF work_item_id, files, file_limit, execution_id, recorded_at ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'work_item_file_count_allowances' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_work_item_file_count_allowances_DELETE
             AFTER DELETE ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'work_item_file_count_allowances' WHERE OLD.work_item_id IS NOT NULL;
             END;",
        )?;
    }
    Ok(())
}

/// Append a small-overage file-count allowance row for `work_item_id` inside
/// the caller's transaction. When `work_item_id` is a `Revision`, also
/// resolves its chain root and appends a matching row for the chain root so
/// the PR-owning root reflects the latest cumulative overage.
pub fn record_in_tx(
    tx: &Connection,
    work_item_id: &str,
    files: u32,
    limit: u32,
    execution_id: &str,
    recorded_at: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO work_item_file_count_allowances
             (work_item_id, files, file_limit, execution_id, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![work_item_id, files, limit, execution_id, recorded_at],
    )?;

    let kind: Option<String> = tx
        .query_row("SELECT kind FROM tasks WHERE id = ?1", [work_item_id], |row| row.get(0))
        .optional()?;
    if kind.as_deref() == Some(TaskKind::Revision.as_str()) {
        let root_id = crate::chain_helpers::chain_root(tx, work_item_id)?;
        if root_id != work_item_id {
            tx.execute(
                "INSERT INTO work_item_file_count_allowances
                     (work_item_id, files, file_limit, execution_id, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![root_id, files, limit, execution_id, recorded_at],
            )?;
        }
    }

    Ok(())
}

/// A delivered revision without a current-run allowance has passed the normal
/// file-count gate. Remove obsolete allowances on it and its PR-owning root.
/// A current-run acknowledgement remains visible for review and merge gates.
pub(crate) fn clear_previous_on_delivery(tx: &Connection, work_item_id: &str, execution_id: &str) -> Result<()> {
    let root_id = crate::chain_helpers::chain_root(tx, work_item_id)?;
    tx.execute(
        "DELETE FROM work_item_file_count_allowances
         WHERE work_item_id IN (?1, ?2)
           AND NOT EXISTS (
               SELECT 1 FROM work_item_file_count_allowances current
               WHERE current.work_item_id = work_item_file_count_allowances.work_item_id
                 AND current.execution_id = ?3
           )",
        params![work_item_id, root_id, execution_id],
    )?;
    Ok(())
}

fn build_allowance(files: u32, limit: u32, execution_id: String, recorded_at: String) -> Option<FileCountAllowance> {
    let spec = FileCountBypassSpec::new(files, limit);
    if !spec.is_within_small_overage() {
        return None;
    }
    Some(FileCountAllowance {
        files,
        limit,
        execution_id,
        recorded_at,
        summary: spec.small_overage_summary(),
    })
}

/// Return the latest recorded file-count allowance for `work_item_id`, if the
/// latest row is within the small-overage band.
pub fn latest_for_work_item(conn: &Connection, work_item_id: &str) -> Result<Option<FileCountAllowance>> {
    if !table_exists(conn, "work_item_file_count_allowances")? {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT files, file_limit, execution_id, recorded_at
             FROM work_item_file_count_allowances
             WHERE work_item_id = ?1
             ORDER BY id DESC
             LIMIT 1",
            [work_item_id],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(row
        .and_then(|(files, limit, execution_id, recorded_at)| build_allowance(files, limit, execution_id, recorded_at)))
}

/// Batched projection: attach each task/chore's latest `file_count_allowance`.
/// Errors are non-fatal (logged and ignored, leaving the field `None`).
pub(crate) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let ids: Vec<&str> = tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    if ids.is_empty() {
        return;
    }
    let allowances = match load_latest_batch(conn, &ids) {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach file_count_allowance; ignoring");
            return;
        }
    };
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        task.file_count_allowance = allowances.get(&task.id).cloned();
    }
}

fn load_latest_batch(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, FileCountAllowance>> {
    if !table_exists(conn, "work_item_file_count_allowances")? {
        return Ok(HashMap::new());
    }
    // Most boards have no allowances. Avoid constructing and evaluating a
    // board-sized IN list when there is nothing to project.
    let has_allowances: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_item_file_count_allowances)",
        [],
        |row| row.get(0),
    )?;
    if !has_allowances {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT a.work_item_id, a.files, a.file_limit, a.execution_id, a.recorded_at
         FROM work_item_file_count_allowances a
         JOIN (
             SELECT work_item_id, MAX(id) AS max_id
             FROM work_item_file_count_allowances
             WHERE work_item_id IN ({placeholders})
             GROUP BY work_item_id
         ) latest ON latest.max_id = a.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, u32>(1)?,
            row.get::<_, u32>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (work_item_id, files, limit, execution_id, recorded_at) = row?;
        if let Some(allowance) = build_allowance(files, limit, execution_id, recorded_at) {
            map.insert(work_item_id, allowance);
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkDb;
    use crate::WorkDbTestCreators;
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use boss_protocol::{CreateRevisionInput, WorkItem};
    use std::path::PathBuf;

    fn unwrap_task(item: WorkItem) -> Task {
        match item {
            WorkItem::Chore(task) | WorkItem::Task(task) => task,
            other => panic!("expected task or chore, got {other:?}"),
        }
    }

    fn open_memory_db() -> (WorkDb, String, Task) {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let product = create_test_product_named(&db, "AllowanceTest");
        let root = create_test_chore_manual(&db, &product.id, "Primary change");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/repo/pull/42' WHERE id = ?1",
                [&root.id],
            )
            .unwrap();
        let root = unwrap_task(db.get_work_item(&root.id).unwrap());
        (db, product.id, root)
    }

    #[test]
    fn migration_creates_table_index_and_triggers_and_survives_refine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.db");
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let conn = db.connect().unwrap();

        // Undo only this named migration to simulate upgrading from a DB before it.
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS board_changes_work_item_file_count_allowances_INSERT;
             DROP TRIGGER IF EXISTS board_changes_work_item_file_count_allowances_UPDATE;
             DROP TRIGGER IF EXISTS board_changes_work_item_file_count_allowances_DELETE;
             DROP TABLE IF EXISTS work_item_file_count_allowances;",
        )
        .unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
        drop(conn);
        drop(db);

        let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = reopened.connect().unwrap();
        assert!(table_exists(&conn, "work_item_file_count_allowances").unwrap());

        let index_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_work_item_file_count_allowances_work_item_id_id')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(index_exists);

        crate::board_projection_schema::refine_triggers(&conn).unwrap();
        let trigger_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'board_changes_work_item_file_count_allowances_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(trigger_count, 3);
    }

    #[test]
    fn record_in_tx_and_latest_for_primary_and_revision_chain_root() {
        let (db, product_id, root) = open_memory_db();
        let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(root.id.clone())
                    .name("Follow-up revision")
                    .description("Address review feedback")
                    .build(),
                &checker,
            )
            .unwrap();

        {
            let conn = db.connect().unwrap();
            assert_eq!(latest_for_work_item(&conn, &root.id).unwrap(), None);

            record_in_tx(&conn, &root.id, 31, 30, "exec_primary", "2026-12-06T17:30:00Z").unwrap();
            let first = latest_for_work_item(&conn, &root.id).unwrap().unwrap();
            assert_eq!(first.files, 31);
            assert_eq!(first.limit, 30);
            assert_eq!(first.execution_id, "exec_primary");
            assert_eq!(first.recorded_at, "2026-12-06T17:30:00Z");
            assert_eq!(first.summary, "31 / 30 files: within small-overage allowance");

            // Recording on a revision inserts for both the revision and the chain root.
            record_in_tx(&conn, &revision.id, 33, 30, "exec_rev", "2026-12-06T17:35:00Z").unwrap();
            let rev_latest = latest_for_work_item(&conn, &revision.id).unwrap().unwrap();
            assert_eq!(rev_latest.files, 33);
            assert_eq!(rev_latest.execution_id, "exec_rev");
            assert_eq!(rev_latest.summary, "33 / 30 files: within small-overage allowance");

            let root_latest = latest_for_work_item(&conn, &root.id).unwrap().unwrap();
            assert_eq!(root_latest.files, 33);
            assert_eq!(root_latest.limit, 30);
            assert_eq!(root_latest.execution_id, "exec_rev");
            assert_eq!(root_latest.summary, "33 / 30 files: within small-overage allowance");
            clear_previous_on_delivery(&conn, &revision.id, "exec_rev").unwrap();
            assert_eq!(latest_for_work_item(&conn, &root.id).unwrap().unwrap().files, 33);
        }

        // Single-item read projection carries the allowance.
        let single_root = unwrap_task(db.get_work_item(&root.id).unwrap());
        assert_eq!(
            single_root.file_count_allowance.as_ref().map(|a| a.summary.as_str()),
            Some("33 / 30 files: within small-overage allowance")
        );

        // Board work-tree projection carries the allowance on both root and revision.
        let tree = db.get_work_tree(&product_id).unwrap();
        let tree_root = tree.chores.iter().find(|t| t.id == root.id).unwrap();
        assert_eq!(
            tree_root.file_count_allowance.as_ref().map(|a| a.summary.as_str()),
            Some("33 / 30 files: within small-overage allowance")
        );
        let tree_rev = tree.tasks.iter().find(|t| t.id == revision.id).unwrap();
        assert_eq!(
            tree_rev.file_count_allowance.as_ref().map(|a| a.summary.as_str()),
            Some("33 / 30 files: within small-overage allowance")
        );
    }

    #[test]
    fn delivery_without_a_new_allowance_clears_revision_and_root() {
        let (db, _, root) = open_memory_db();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(root.id.clone())
                    .name("Reduce the change")
                    .description("Return within the file limit")
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        record_in_tx(&conn, &revision.id, 31, 30, "exec_old", "2026-12-06T17:30:00Z").unwrap();
        clear_previous_on_delivery(&conn, &revision.id, "exec_trimmed").unwrap();
        assert_eq!(latest_for_work_item(&conn, &revision.id).unwrap(), None);
        assert_eq!(latest_for_work_item(&conn, &root.id).unwrap(), None);
    }

    #[test]
    fn latest_row_outside_small_overage_band_clears_allowance() {
        let (db, product_id, root) = open_memory_db();
        {
            let conn = db.connect().unwrap();
            record_in_tx(&conn, &root.id, 33, 30, "exec_over", "2026-12-06T17:30:00Z").unwrap();
            assert!(latest_for_work_item(&conn, &root.id).unwrap().is_some());

            // A subsequent in-limit count supersedes the prior overage.
            record_in_tx(&conn, &root.id, 29, 30, "exec_in_limit", "2026-12-06T17:35:00Z").unwrap();
            assert_eq!(latest_for_work_item(&conn, &root.id).unwrap(), None);
        }

        let single_root = unwrap_task(db.get_work_item(&root.id).unwrap());
        assert_eq!(single_root.file_count_allowance, None);

        let tree = db.get_work_tree(&product_id).unwrap();
        let tree_root = tree.chores.iter().find(|t| t.id == root.id).unwrap();
        assert_eq!(tree_root.file_count_allowance, None);

        // Counts above the small-overage band also do not surface as an allowance.
        {
            let conn = db.connect().unwrap();
            record_in_tx(&conn, &root.id, 34, 30, "exec_above", "2026-12-06T17:40:00Z").unwrap();
            assert_eq!(latest_for_work_item(&conn, &root.id).unwrap(), None);
        }
        let tree_after_above = db.get_work_tree(&product_id).unwrap();
        let tree_root_above = tree_after_above.chores.iter().find(|t| t.id == root.id).unwrap();
        assert_eq!(tree_root_above.file_count_allowance, None);
    }
}
