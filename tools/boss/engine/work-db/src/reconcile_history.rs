//! Reconciliation diagnostics belong to the durable audit ledger, never the brief.
use super::*;

pub(super) const MIGRATION_ID: &str = "20261122_0423_reconcile_history";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record the complete reconciliation narrative for operator inspection via
    /// `list_task_field_audit`. This does not mutate the item or its timestamps.
    pub fn record_reconcile_audit(&self, work_item_id: &str, epoch: i64, detail: &str) -> Result<()> {
        self.get_work_item(work_item_id)?;
        let conn = self.connect()?;
        insert(&conn, work_item_id, epoch, detail, "reconciler")
    }
}

fn insert(conn: &Connection, id: &str, epoch: i64, detail: &str, basis: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO task_status_audit
            (work_item_id, property, actor, changed_at, basis, detail)
         VALUES (?1, ?2, 'engine', ?3, ?4, ?5)",
        params![id, RECONCILIATION_PROPERTY, epoch.to_string(), basis, detail],
    )?;
    Ok(())
}

fn partition_legacy_records(description: &str) -> (String, Vec<(i64, &str)>) {
    let mut protected = Vec::new();
    let mut scan_from = 0usize;
    while scan_from < description.len() {
        let slice = &description[scan_from..];
        let closed = boss_pr_template::closed_fenced_code_block_ranges(slice);
        protected.extend(closed.iter().map(|r| (scan_from + r.start)..(scan_from + r.end)));
        let all = boss_pr_template::fenced_code_block_ranges(slice);
        let Some(unclosed) = all.into_iter().find(|r| !closed.contains(r)) else {
            break;
        };
        // Resume after the unclosed opener line so later closed fences still
        // protect their contents.
        let next = slice[unclosed.start..]
            .find('\n')
            .map(|rel| scan_from + unclosed.start + rel + 1);
        match next {
            Some(pos) if pos > scan_from => scan_from = pos,
            _ => break,
        }
    }
    let mut brief = String::new();
    let mut records = Vec::new();
    // Appenders owned the newline BEFORE their record. Preserve all
    // other bytes, including authored trailing newlines and CRLF.
    let mut offset = 0usize;
    for (index, line) in description.split('\n').enumerate() {
        let start = offset;
        offset += line.len() + 1;
        let fenced = protected.iter().any(|range| start < range.end && offset > range.start);
        if !fenced && let Some(epoch) = legacy_epoch(line) {
            records.push((epoch, line));
            continue;
        }
        if index > 0 {
            brief.push('\n');
        }
        brief.push_str(line);
    }
    (brief, records)
}

/// Move legacy appended lines in the same startup transaction that removes
/// them from descriptions. Keep duplicates, full text (including old patch
/// paths), and original epochs; never infer an execution association.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    for table in ["products", "projects", "tasks"] {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, description FROM {table}
             WHERE description LIKE '%[engine-reconcile] epoch %'
                OR description LIKE '%[parking] epoch %'"
        ))?;
        let items = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, description) in items {
            let (brief, records) = partition_legacy_records(&description);
            if !records.is_empty() {
                for (epoch, line) in records {
                    insert(conn, &id, epoch, line, "legacy_description")?;
                }
                conn.execute(
                    &format!("UPDATE {table} SET description = ?2 WHERE id = ?1"),
                    params![id, brief],
                )?;
            }
        }
    }
    Ok(())
}

fn legacy_epoch(line: &str) -> Option<i64> {
    let rest = line
        .strip_prefix("[engine-reconcile] epoch ")
        .or_else(|| line.strip_prefix("[parking] epoch "))?;
    let (epoch, reason) = rest.split_once(": ")?;
    if reason.is_empty() || !reason.ends_with('.') {
        return None;
    }
    epoch.parse().ok()
}
