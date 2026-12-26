//! Following the activity events recorded in the task status ledger, so clients
//! can be told which products to refresh.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use boss_activity_ledger::ActivityTarget;
use boss_engine_storage_values::work_item_history::{ActivityFeedSnapshot, HistoryAuditRow, HistoryTaskRecord};
use rusqlite::{Connection, params, params_from_iter};

use crate::WorkDb;

/// Ledger rows one feed page may examine. The feed reads newest-first by
/// primary key, so this is a bounded page of the ledger, not a table walk.
pub const ACTIVITY_SCAN_LIMIT: usize = 2_000;
/// Extra history rows loaded per side of the scan window for the work-item
/// families in it. The documented ledger fixture holds 120,000 rows for 7,305
/// tasks (~16.4 rows/item), so a 2,000-row scan touches about 32,800 context
/// rows when every row belongs to a different item. Twice that is a clear
/// margin; each side of the window gets its own allowance.
pub const ACTIVITY_CONTEXT_LIMIT: usize = 64_000;

const ACTIVITY_PROPERTIES: [&str; 13] = [
    "status",
    "blocked_reason",
    "dispatch_failed_reason",
    "pr_url",
    "pr_draft_created",
    "pr_draft_published",
    "pr_draft_returned",
    "merge_intent",
    "deleted_at",
    "review_batch",
    "owner_question",
    "required_ci_failure",
    // Kept so a status transition's operation can name a dispatch failure.
    "autostart",
];

#[work_db_boundary::instrument]
impl WorkDb {
    /// Call `observer` for every write transaction this database commits. It
    /// runs inside SQLite's commit hook, so it must only signal.
    pub fn set_commit_observer(&self, observer: impl Fn() + Send + 'static) -> Result<()> {
        let conn = self.connect()?;
        conn.commit_hook(Some(move || {
            observer();
            false
        }));
        Ok(())
    }

    /// Where to start following activity events from.
    pub fn activity_cursor(&self) -> Result<i64> {
        let conn = self.connect()?;
        Ok(boss_activity_ledger::latest_row_id(&conn)?)
    }

    /// The work items with activity events newer than `after`, and the next
    /// cursor.
    pub fn activity_targets_after(&self, after: i64) -> Result<(i64, Vec<ActivityTarget>)> {
        let conn = self.connect()?;
        Ok(boss_activity_ledger::targets_after(&conn, after)?)
    }

    /// Read one bounded newest-first window of the task status ledger, plus
    /// the relevant history of the work-item families in it.
    pub fn activity_feed_snapshot(
        &self,
        before_id: Option<i64>,
        scan_limit: usize,
        context_limit: usize,
    ) -> Result<ActivityFeedSnapshot> {
        let conn = self.connect()?;
        let scan_limit = scan_limit.clamp(1, ACTIVITY_SCAN_LIMIT);
        let rows = scan_rows(&conn, before_id, scan_limit)?;
        let scan_first_id = rows.first().map(|row| row.id);
        let scan_last_id = rows.last().map(|row| row.id);
        let next_cursor = if rows.len() == scan_limit && scan_last_id.is_some_and(|id| id > 1) {
            scan_last_id
        } else {
            None
        };

        let mut tasks = load_scan_tasks(&conn, &rows)?;
        let family_ids: Vec<String> = tasks.keys().cloned().collect();
        let mut context_rows = context_rows(&conn, &family_ids, scan_first_id, context_limit)?;
        // The scan window is authoritative for every property; the context
        // query intentionally narrows to the properties activity reads.
        context_rows.extend(rows.iter().cloned());
        context_rows.sort_by_key(|row| row.id);
        context_rows.dedup_by_key(|row| row.id);

        Ok(ActivityFeedSnapshot::builder()
            .rows(rows)
            .context_rows(context_rows)
            .tasks(tasks.drain().map(|(_, task)| task).collect())
            .maybe_scan_first_id(scan_first_id)
            .maybe_scan_last_id(scan_last_id)
            .maybe_next_cursor(next_cursor)
            .build())
    }
}

fn scan_rows(conn: &Connection, before_id: Option<i64>, limit: usize) -> Result<Vec<HistoryAuditRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, work_item_id, property, old_value, new_value, actor, changed_at, basis,
                age_is_lower_bound, reason_code, detail, operation_id, execution_id, failure_error
         FROM task_status_audit
         WHERE (?1 IS NULL OR id < ?1)
         ORDER BY id DESC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![before_id, limit as i64], |row| {
            Ok(HistoryAuditRow::builder()
                .id(row.get(0)?)
                .work_item_id(row.get::<_, String>(1)?)
                .property(row.get::<_, String>(2)?)
                .maybe_old_value(row.get::<_, Option<String>>(3)?)
                .maybe_new_value(row.get::<_, Option<String>>(4)?)
                .actor(row.get::<_, String>(5)?)
                .changed_at(row.get::<_, String>(6)?)
                .basis(row.get::<_, String>(7)?)
                .age_is_lower_bound(row.get::<_, i64>(8)? != 0)
                .maybe_reason_code(row.get::<_, Option<String>>(9)?)
                .maybe_detail(row.get::<_, Option<String>>(10)?)
                .maybe_operation_id(row.get::<_, Option<String>>(11)?)
                .maybe_execution_id(row.get::<_, Option<String>>(12)?)
                .maybe_failure_error(row.get::<_, Option<String>>(13)?)
                .build())
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count).collect::<Vec<_>>().join(", ")
}

fn map_activity_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryTaskRecord> {
    let external_ref_kind: Option<String> = row.get::<_, Option<String>>(19)?;
    let external_ref_canonical_id: Option<String> = row.get::<_, Option<String>>(20)?;
    let external_ref_web_url = match (external_ref_kind.as_deref(), external_ref_canonical_id.as_deref()) {
        (Some(kind), Some(canonical_id)) => {
            let url = crate::mappers::derive_external_ref_web_url(kind, canonical_id);
            (!url.is_empty()).then_some(url)
        }
        _ => None,
    };
    Ok(HistoryTaskRecord::builder()
        .id(row.get::<_, String>(0)?)
        .maybe_short_id(row.get(1)?)
        .name(row.get::<_, String>(2)?)
        .kind(row.get::<_, String>(3)?)
        .status(row.get::<_, String>(4)?)
        .maybe_blocked_reason(row.get::<_, Option<String>>(5)?)
        .maybe_parent_task_id(row.get::<_, Option<String>>(6)?)
        .created_at(row.get::<_, String>(7)?)
        .updated_at(row.get::<_, String>(8)?)
        .maybe_completed_at(row.get::<_, Option<String>>(9)?)
        .maybe_deleted_at(row.get::<_, Option<String>>(10)?)
        .maybe_archived_at(row.get::<_, Option<String>>(11)?)
        .maybe_archived_by(row.get::<_, Option<String>>(12)?)
        .maybe_archived_reason(row.get::<_, Option<String>>(13)?)
        .created_via(row.get::<_, String>(14)?)
        .maybe_pr_url(row.get::<_, Option<String>>(15)?)
        .maybe_pr_head_sha(row.get::<_, Option<String>>(16)?)
        .maybe_ci_required_state(row.get::<_, Option<String>>(17)?)
        .maybe_ci_required_detail(row.get::<_, Option<String>>(18)?)
        .maybe_external_ref_kind(external_ref_kind)
        .maybe_external_ref_canonical_id(external_ref_canonical_id)
        .maybe_external_ref_raw(row.get::<_, Option<String>>(21)?)
        .maybe_external_ref_web_url(external_ref_web_url)
        .maybe_external_ref_upstream_title(row.get::<_, Option<String>>(22)?)
        .maybe_origin_task_short_id(row.get::<_, Option<i64>>(23)?)
        .maybe_origin_pr_number(row.get::<_, Option<i64>>(24)?)
        .maybe_source_automation_id(row.get::<_, Option<String>>(25)?)
        .maybe_doc_path(row.get::<_, Option<String>>(26)?)
        .maybe_doc_repo_remote_url(row.get::<_, Option<String>>(27)?)
        .maybe_doc_branch(row.get::<_, Option<String>>(28)?)
        .maybe_revision_delivered_at(row.get::<_, Option<String>>(29)?)
        .human_driven(row.get::<_, i64>(30)? != 0)
        .maybe_product_id(row.get::<_, Option<String>>(31)?)
        .maybe_product_name(row.get::<_, Option<String>>(32)?)
        .maybe_product_slug(row.get::<_, Option<String>>(33)?)
        .build())
}

const ACTIVITY_TASK_COLUMNS: &str = "t.id, t.short_id, t.name, t.kind, t.status, t.blocked_reason,
    t.parent_task_id, t.created_at, t.updated_at, t.completed_at, t.deleted_at, t.archived_at,
    t.archived_by, t.archived_reason, t.created_via, t.pr_url, t.pr_head_sha,
    t.ci_required_state, t.ci_required_detail, t.external_ref_kind,
    t.external_ref_canonical_id, t.external_ref_raw, t.external_ref_upstream_title,
    t.origin_task_short_id, t.origin_pr_number, t.source_automation_id, t.doc_path,
    t.doc_repo_remote_url, t.doc_branch, t.revision_delivered_at, t.human_driven,
    t.product_id, p.name, p.slug";

fn load_task_rows(conn: &Connection, ids: &[String]) -> Result<Vec<HistoryTaskRecord>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {ACTIVITY_TASK_COLUMNS} FROM tasks t
         LEFT JOIN products p ON p.id = t.product_id
         WHERE t.id IN ({})",
        placeholders(ids.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(ids.iter()), map_activity_task)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_scan_tasks(conn: &Connection, rows: &[HistoryAuditRow]) -> Result<HashMap<String, HistoryTaskRecord>> {
    let mut tasks: HashMap<String, HistoryTaskRecord> = HashMap::new();
    let mut missing: Vec<String> = rows
        .iter()
        .map(|row| row.work_item_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Walk up revision chains, then down to every revision of the roots the
    // scan touched, so a row from a revision resolves to its parent item.
    for _ in 0..16 {
        let loaded = load_task_rows(conn, &missing)?;
        let mut next = Vec::new();
        for task in loaded {
            if let Some(parent) = &task.parent_task_id
                && !tasks.contains_key(parent)
                && !missing.contains(parent)
            {
                next.push(parent.clone());
            }
            tasks.insert(task.id.clone(), task);
        }
        let known: Vec<String> = tasks.keys().cloned().collect();
        if !known.is_empty() {
            let sql = format!(
                "SELECT {ACTIVITY_TASK_COLUMNS} FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 WHERE t.parent_task_id IN ({})",
                placeholders(known.len())
            );
            let mut stmt = conn.prepare(&sql)?;
            let children = stmt
                .query_map(params_from_iter(known.iter()), map_activity_task)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for child in children {
                if !tasks.contains_key(&child.id) {
                    next.push(child.id.clone());
                }
                tasks.insert(child.id.clone(), child);
            }
        }
        next.retain(|id| !tasks.contains_key(id));
        next.sort();
        next.dedup();
        if next.is_empty() {
            break;
        }
        missing = next;
    }
    Ok(tasks)
}

fn context_rows(
    conn: &Connection,
    family_ids: &[String],
    scan_first_id: Option<i64>,
    limit: usize,
) -> Result<Vec<HistoryAuditRow>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let properties = ACTIVITY_PROPERTIES
        .iter()
        .map(|property| format!("'{property}'"))
        .collect::<Vec<_>>()
        .join(",");
    for (operator, order, bound) in [("<=", "DESC", scan_first_id), (">", "ASC", scan_first_id)] {
        if bound.is_none() && operator == ">" {
            continue;
        }
        let bound_clause = if bound.is_some() {
            format!("AND id {operator} ?")
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT id, work_item_id, property, old_value, new_value, actor, changed_at, basis,
                    age_is_lower_bound, reason_code, detail, operation_id, execution_id, failure_error
             FROM task_status_audit
             WHERE work_item_id IN ({})
               AND property IN ({properties})
               {bound_clause}
             ORDER BY id {order}
             LIMIT ?",
            placeholders(family_ids.len()),
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params_vec: Vec<rusqlite::types::Value> =
            family_ids.iter().cloned().map(rusqlite::types::Value::from).collect();
        if let Some(bound) = bound {
            params_vec.push(bound.into());
        }
        params_vec.push((limit as i64).into());
        let rows = stmt
            .query_map(params_from_iter(params_vec), |row| {
                Ok(HistoryAuditRow::builder()
                    .id(row.get(0)?)
                    .work_item_id(row.get::<_, String>(1)?)
                    .property(row.get::<_, String>(2)?)
                    .maybe_old_value(row.get::<_, Option<String>>(3)?)
                    .maybe_new_value(row.get::<_, Option<String>>(4)?)
                    .actor(row.get::<_, String>(5)?)
                    .changed_at(row.get::<_, String>(6)?)
                    .basis(row.get::<_, String>(7)?)
                    .age_is_lower_bound(row.get::<_, i64>(8)? != 0)
                    .maybe_reason_code(row.get::<_, Option<String>>(9)?)
                    .maybe_detail(row.get::<_, Option<String>>(10)?)
                    .maybe_operation_id(row.get::<_, Option<String>>(11)?)
                    .maybe_execution_id(row.get::<_, Option<String>>(12)?)
                    .maybe_failure_error(row.get::<_, Option<String>>(13)?)
                    .build())
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.extend(rows);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_chore, create_test_product, open_db};

    fn insert_audit(conn: &Connection, id: i64, item: &str, property: &str, new_value: &str) {
        conn.execute(
            "INSERT INTO task_status_audit
                (id, work_item_id, property, old_value, new_value, actor, changed_at, basis)
             VALUES (?1, ?2, ?3, NULL, ?4, 'engine', ?5, 'test')",
            params![id, item, property, new_value, (1_790_000_000 + id).to_string()],
        )
        .unwrap();
    }

    #[test]
    fn scans_are_bounded_and_cursors_have_no_gaps_or_repeats() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Activity");
        let conn = db.connect().unwrap();
        conn.execute("DELETE FROM task_status_audit", []).unwrap();
        for id in 1..=7 {
            insert_audit(&conn, id, &chore.id, "pr_head_sha", "head");
        }
        drop(conn);

        let first = db.activity_feed_snapshot(None, 3, 10).unwrap();
        assert_eq!(first.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![7, 6, 5]);
        assert_eq!(first.next_cursor, Some(5));
        let second = db.activity_feed_snapshot(first.next_cursor, 3, 10).unwrap();
        assert_eq!(second.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![4, 3, 2]);
        assert_eq!(second.next_cursor, Some(2));
        let third = db.activity_feed_snapshot(second.next_cursor, 3, 10).unwrap();
        assert_eq!(third.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(third.next_cursor, None);

        // New rows have ids above the first page's ceiling, so continuing from
        // a saved cursor never repeats or skips them.
        let conn = db.connect().unwrap();
        insert_audit(&conn, 8, &chore.id, "pr_head_sha", "head");
        insert_audit(&conn, 9, &chore.id, "pr_head_sha", "head");
        drop(conn);
        let after = db.activity_feed_snapshot(Some(5), 3, 10).unwrap();
        assert_eq!(after.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![4, 3, 2]);
        let fresh = db.activity_feed_snapshot(None, 3, 10).unwrap();
        assert_eq!(fresh.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![9, 8, 7]);
    }

    #[test]
    fn context_includes_the_revisions_and_parent_of_scanned_rows() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore(&db, &product.id, "Root");
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO tasks (id, product_id, kind, name, status, parent_task_id, created_at, updated_at)
             VALUES ('rev', ?1, 'revision', 'Revision', 'todo', ?2, '1790000000', '1790000000')",
            params![product.id, root.id],
        )
        .unwrap();
        insert_audit(&conn, 100, "rev", "status", "active");
        drop(conn);
        let snapshot = db.activity_feed_snapshot(None, 10, 100).unwrap();
        assert!(snapshot.tasks.iter().any(|task| task.id == "rev"));
        assert!(snapshot.tasks.iter().any(|task| task.id == root.id));
        assert!(snapshot.context_rows.iter().any(|row| row.id == 100));
    }
}
