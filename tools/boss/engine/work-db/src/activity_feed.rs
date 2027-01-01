//! Following the activity events recorded in the task status ledger, so clients
//! can be told which products to refresh, and building bounded feed snapshots
//! for `GetActivityFeed` / `boss activity`.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use boss_activity_ledger::ActivityTarget;
use boss_engine_storage_values::work_item_history::{
    ActivityFeedSnapshot, HistoryAuditRow, HistoryOperatorQuestionRecord, HistoryTaskRecord,
    QUESTION_CARD_MERGE_DECISION_PREFIX, QUESTION_CARD_SCOPE_GATE_PREFIX,
};
use rusqlite::{Connection, params, params_from_iter};

use crate::WorkDb;
use crate::work_item_history::{
    HISTORY_AUDIT_COLUMNS, TASK_SELECT_COLS, load_operator_questions, map_history_audit_row, map_history_task,
};

/// Ledger rows one feed page may examine. The feed reads newest-first by
/// primary key, so this is a bounded page of the ledger, not a table walk.
pub const ACTIVITY_SCAN_LIMIT: usize = 2_000;
/// Extra history rows loaded per side of the scan window for the work-item
/// families in it. The documented synthetic ledger fixture holds 120,000 rows
/// for 7,305 tasks (~16.4 rows/item on average), so 32,800 rows is an
/// average-based estimate for 2,000 distinct items, not a worst case. Each
/// side of the window gets its own allowance. Hitting it halves the scan
/// window until the context fits; only a one-row window that still does not
/// fit returns an error, rather than silently truncating family history.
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
    ///
    /// When the families in a window carry more history than `context_limit`,
    /// the window is halved until the context fits, so the caller still gets
    /// a page and a cursor to continue from. History is never truncated: only
    /// a single-row window that cannot fit is an error.
    pub fn activity_feed_snapshot(
        &self,
        before_id: Option<i64>,
        scan_limit: usize,
        context_limit: usize,
    ) -> Result<ActivityFeedSnapshot> {
        let conn = self.connect()?;
        let mut scan_limit = scan_limit.clamp(1, ACTIVITY_SCAN_LIMIT);
        loop {
            if let Some(snapshot) = snapshot_for_window(&conn, before_id, scan_limit, context_limit)? {
                return Ok(snapshot);
            }
            if scan_limit == 1 {
                bail!(
                    "activity context cap ({context_limit} rows) exceeded for a single ledger row; \
                     its work-item family has more history than the feed can load"
                );
            }
            scan_limit = (scan_limit / 2).max(1);
        }
    }
}

/// The snapshot for one scan window, or `None` when the window's families
/// have more context than `context_limit`.
fn snapshot_for_window(
    conn: &Connection,
    before_id: Option<i64>,
    scan_limit: usize,
    context_limit: usize,
) -> Result<Option<ActivityFeedSnapshot>> {
    let rows = scan_rows(conn, before_id, scan_limit)?;
    let scan_first_id = rows.first().map(|row| row.id);
    let scan_last_id = rows.last().map(|row| row.id);
    let next_cursor = if rows.len() == scan_limit && scan_last_id.is_some_and(|id| id > 1) {
        scan_last_id
    } else {
        None
    };

    let mut tasks = load_scan_tasks(conn, &rows)?;
    let family_ids: Vec<String> = tasks.keys().cloned().collect();
    let operator_questions = load_operator_questions(conn, &family_ids)?;
    for related in load_related_question_card_tasks(conn, &tasks, &operator_questions)? {
        tasks.entry(related.id.clone()).or_insert(related);
    }
    let Some(mut context_rows) = context_rows(conn, &family_ids, scan_first_id, context_limit)? else {
        return Ok(None);
    };
    // The scan window is authoritative for every property; the context
    // query intentionally narrows to the properties activity reads.
    context_rows.extend(rows.iter().cloned());
    context_rows.sort_by_key(|row| row.id);
    context_rows.dedup_by_key(|row| row.id);

    Ok(Some(
        ActivityFeedSnapshot::builder()
            .rows(rows)
            .context_rows(context_rows)
            .tasks(tasks.drain().map(|(_, task)| task).collect())
            .operator_questions(operator_questions)
            .maybe_scan_first_id(scan_first_id)
            .maybe_scan_last_id(scan_last_id)
            .maybe_next_cursor(next_cursor)
            .build(),
    ))
}

fn load_related_question_card_tasks(
    conn: &Connection,
    tasks: &HashMap<String, HistoryTaskRecord>,
    questions: &[HistoryOperatorQuestionRecord],
) -> Result<Vec<HistoryTaskRecord>> {
    let mut ids = HashSet::new();
    for task in tasks.values() {
        let via = task.created_via.as_str();
        if let Some(rest) = via.strip_prefix(QUESTION_CARD_SCOPE_GATE_PREFIX)
            && let Some((cycle_root, _)) = rest.rsplit_once(':')
            && !cycle_root.is_empty()
        {
            ids.insert(cycle_root.to_owned());
        } else if let Some(rest) = via.strip_prefix(QUESTION_CARD_MERGE_DECISION_PREFIX)
            && let Some(owner) = rest.split(':').next()
            && !owner.is_empty()
        {
            ids.insert(owner.to_owned());
        }
    }
    for question in questions {
        if let Ok(parsed) = serde_json::from_str::<boss_protocol::OperatorQuestion>(&question.question_json)
            && let boss_protocol::OperatorAnswerType::PerItemChoice {
                subject: Some(subject), ..
            } = parsed.answer_type
            && let Some(id) = subject.work_item_id
        {
            ids.insert(id);
        }
    }
    ids.retain(|id| !tasks.contains_key(id));
    load_task_rows(conn, &ids.into_iter().collect::<Vec<_>>())
}

fn scan_rows(conn: &Connection, before_id: Option<i64>, limit: usize) -> Result<Vec<HistoryAuditRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {HISTORY_AUDIT_COLUMNS}
         FROM task_status_audit
         WHERE (?1 IS NULL OR id < ?1)
         ORDER BY id DESC
         LIMIT ?2"
    ))?;
    let rows = stmt
        .query_map(params![before_id, limit as i64], map_history_audit_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count).collect::<Vec<_>>().join(", ")
}

fn map_activity_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryTaskRecord> {
    let mut task = map_history_task(row)?;
    task.product_id = row.get::<_, Option<String>>("activity_product_id")?;
    task.product_name = row.get::<_, Option<String>>("activity_product_name")?;
    task.product_slug = row.get::<_, Option<String>>("activity_product_slug")?;
    task.source_automation_name = row.get::<_, Option<String>>("activity_source_automation_name")?;
    Ok(task)
}

fn activity_task_columns() -> String {
    let task_columns = TASK_SELECT_COLS
        .split(',')
        .map(|column| format!("t.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{task_columns}, t.product_id AS activity_product_id, p.name AS activity_product_name, p.slug AS activity_product_slug, a.name AS activity_source_automation_name"
    )
}

fn load_task_rows(conn: &Connection, ids: &[String]) -> Result<Vec<HistoryTaskRecord>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let columns = activity_task_columns();
    let sql = format!(
        "SELECT {columns} FROM tasks t
         LEFT JOIN products p ON p.id = t.product_id
         LEFT JOIN automations a ON a.id = t.source_automation_id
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
    let mut frontier: Vec<String> = rows
        .iter()
        .map(|row| row.work_item_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Walk up revision chains, then down to every revision of the roots the
    // scan touched, so a row from a revision resolves to its parent item.
    // Track ids whose children have already been queried: newly found
    // children are inserted into `tasks` immediately, and must still go
    // onto `next` so nested revisions are loaded too.
    let mut children_queried: HashSet<String> = HashSet::new();
    for _ in 0..crate::chain_helpers::MAX_CHAIN_DEPTH {
        let loaded = load_task_rows(conn, &frontier)?;
        let mut next = Vec::new();
        let mut children_parents = Vec::new();
        for task in loaded {
            if task.kind == "revision"
                && let Some(parent) = &task.parent_task_id
                && !tasks.contains_key(parent)
                && !frontier.contains(parent)
            {
                next.push(parent.clone());
            }
            if children_queried.insert(task.id.clone()) {
                children_parents.push(task.id.clone());
            }
            tasks.insert(task.id.clone(), task);
        }
        if !children_parents.is_empty() {
            let columns = activity_task_columns();
            let sql = format!(
                "SELECT {columns} FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 LEFT JOIN automations a ON a.id = t.source_automation_id
                 WHERE t.parent_task_id IN ({})",
                placeholders(children_parents.len())
            );
            let mut stmt = conn.prepare(&sql)?;
            let children = stmt
                .query_map(params_from_iter(children_parents.iter()), map_activity_task)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for child in children {
                if !children_queried.contains(&child.id) {
                    next.push(child.id.clone());
                }
                tasks.insert(child.id.clone(), child);
            }
        }
        next.sort();
        next.dedup();
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok(tasks)
}

fn context_rows(
    conn: &Connection,
    family_ids: &[String],
    scan_first_id: Option<i64>,
    limit: usize,
) -> Result<Option<Vec<HistoryAuditRow>>> {
    if family_ids.is_empty() {
        return Ok(Some(Vec::new()));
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
            "SELECT {HISTORY_AUDIT_COLUMNS}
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
        params_vec.push(((limit + 1) as i64).into());
        let rows = stmt
            .query_map(params_from_iter(params_vec), map_history_audit_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.len() > limit {
            return Ok(None);
        }
        out.extend(rows);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_chore, create_test_product, create_test_product_named, open_db};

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
        let loaded_root = snapshot.tasks.iter().find(|task| task.id == root.id).unwrap();
        assert_eq!(loaded_root.name, "Root");
        assert_eq!(loaded_root.product_id.as_deref(), Some(product.id.as_str()));
        assert_eq!(loaded_root.product_name.as_deref(), Some(product.name.as_str()));
        assert_eq!(loaded_root.product_slug.as_deref(), Some(product.slug.as_str()));
        assert_eq!(loaded_root.source_automation_name, None);
        assert!(snapshot.context_rows.iter().any(|row| row.id == 100));
    }

    #[test]
    fn context_walks_down_nested_revision_chains() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore(&db, &product.id, "Root");
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO tasks (id, product_id, kind, name, status, parent_task_id, created_at, updated_at)
             VALUES ('rev1', ?1, 'revision', 'First revision', 'todo', ?2, '1790000000', '1790000000'),
                    ('rev2', ?1, 'revision', 'Nested revision', 'todo', 'rev1', '1790000000', '1790000000')",
            params![product.id, root.id],
        )
        .unwrap();
        insert_audit(&conn, 100, &root.id, "status", "active");
        drop(conn);
        let snapshot = db.activity_feed_snapshot(None, 10, 100).unwrap();
        let ids: HashSet<_> = snapshot.tasks.iter().map(|task| task.id.as_str()).collect();
        assert!(ids.contains(root.id.as_str()), "missing root: {ids:?}");
        assert!(ids.contains("rev1"), "missing first-level revision: {ids:?}");
        assert!(ids.contains("rev2"), "missing nested revision: {ids:?}");
    }

    #[test]
    fn context_cap_hit_returns_an_error_instead_of_truncating_silently() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore(&db, &product.id, "Capped");
        let conn = db.connect().unwrap();
        conn.execute("DELETE FROM task_status_audit", []).unwrap();
        for id in 1..=5 {
            insert_audit(&conn, id, &root.id, "status", "todo");
        }
        drop(conn);
        let err = db.activity_feed_snapshot(None, 2, 2).unwrap_err();
        assert!(err.to_string().contains("context cap"), "unexpected error: {err}");
    }

    #[test]
    fn context_cap_hit_shrinks_the_scan_window_and_keeps_a_cursor() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let heavy = create_test_chore(&db, &product.id, "Heavy");
        let light = create_test_chore(&db, &product.id, "Light");
        let conn = db.connect().unwrap();
        conn.execute("DELETE FROM task_status_audit", []).unwrap();
        for id in 1..=4 {
            insert_audit(&conn, id, &heavy.id, "status", "todo");
        }
        insert_audit(&conn, 5, &light.id, "status", "todo");
        insert_audit(&conn, 6, &heavy.id, "status", "active");
        drop(conn);
        // Both items are in a two-row window (six context rows > 5), but the
        // single newest row's family fits.
        let snapshot = db.activity_feed_snapshot(None, 2, 5).unwrap();
        assert_eq!(snapshot.rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![6]);
        assert_eq!(snapshot.next_cursor, Some(6));
    }

    #[test]
    fn resolve_product_selector_accepts_id_slug_and_name() {
        let (_dir, db) = open_db();
        let product = create_test_product_named(&db, "Mono");
        assert_eq!(db.resolve_product_selector(&product.id).unwrap(), product.id);
        assert_eq!(db.resolve_product_selector("mono").unwrap(), product.id);
        assert_eq!(db.resolve_product_selector("MONO").unwrap(), product.id);
        assert_eq!(db.resolve_product_selector("Mono").unwrap(), product.id);
        assert!(
            db.resolve_product_selector("")
                .unwrap_err()
                .to_string()
                .contains("empty")
        );
        assert!(
            db.resolve_product_selector("missing")
                .unwrap_err()
                .to_string()
                .contains("unknown product")
        );
        let _other = create_test_product_named(&db, "Mono");
        assert!(
            db.resolve_product_selector("Mono")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }
}
