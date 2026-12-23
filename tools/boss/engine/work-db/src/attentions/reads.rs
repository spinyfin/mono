//! Attention projections shared by standalone reads and the work-tree snapshot.
use super::*;

pub(super) fn list_groups(
    conn: &Connection,
    product_id: &str,
    project_id: Option<&str>,
    task_id: Option<&str>,
    kind: Option<&str>,
    state: Option<&str>,
) -> Result<Vec<AttentionGroup>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {GROUP_COLS} FROM attention_groups
             WHERE product_id = ?1
               AND (?2 IS NULL OR association_project_id = ?2)
               AND (?3 IS NULL OR association_task_id = ?3)
               AND (?4 IS NULL OR kind = ?4)
               AND (
                    (?5 IS NULL AND state IN ('open', 'partially_answered'))
                    OR state = ?5
               )
             ORDER BY created_at DESC, id DESC"
    ))?;
    let rows = stmt.query_map(
        params![product_id, project_id, task_id, kind, state],
        map_attention_group,
    )?;
    collect_rows(rows)
}

pub fn list_groups_with_members(
    conn: &Connection,
    product_id: &str,
    project_id: Option<&str>,
    task_id: Option<&str>,
    kind: Option<&str>,
    state: Option<&str>,
) -> Result<(Vec<AttentionGroup>, Vec<Attention>)> {
    let groups = list_groups(conn, product_id, project_id, task_id, kind, state)?;
    if groups.is_empty() {
        return Ok((groups, Vec::new()));
    }
    // A JSON array binds any number of group IDs without SQLite's parameter
    // limit. One member query, regardless of the number of groups.
    let ids = serde_json::to_string(&groups.iter().map(|group| &group.id).collect::<Vec<_>>())?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {ATTN_COLS} FROM attentions
         WHERE group_id IN (SELECT value FROM json_each(?1))
         ORDER BY group_id, ordinal ASC, id ASC"
    ))?;
    let members = collect_rows(stmt.query_map([ids], map_attention)?)?;
    Ok((groups, members))
}

impl WorkDb {
    /// Groups and members from a single read snapshot, in two SELECTs.
    pub fn list_attention_groups_with_members(
        &self,
        product_id: &str,
        project_id: Option<&str>,
        task_id: Option<&str>,
        kind: Option<&str>,
        state: Option<&str>,
    ) -> Result<(Vec<AttentionGroup>, Vec<Attention>)> {
        let mut connection = self.connect()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        list_groups_with_members(&tx, product_id, project_id, task_id, kind, state)
    }
}

/// Product tree attentions include origin candidate notices for task details.
/// Other kinds retain direct associations for the tracker-sync banner.
pub fn list_items(conn: &Connection, work_item_id: &str) -> Result<Vec<WorkAttentionItem>> {
    let mut stmt = conn.prepare(
        "SELECT id, execution_id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at, converted_task_id
         FROM work_attention_items WHERE work_item_id = ?1 OR (
             kind = 'deferred_scope_candidate_notice' AND status = 'open' AND work_item_id IN (
                 SELECT id FROM tasks WHERE product_id = ?1 AND deleted_at IS NULL
             )
         )
         ORDER BY created_at ASC, id ASC",
    )?;
    collect_rows(stmt.query_map([work_item_id], map_attention_item)?)
}

/// Work-item details also include spawn failures, resolving guides to their root task.
pub fn list_items_with_spawn_failures(conn: &Connection, work_item_id: &str) -> Result<Vec<WorkAttentionItem>> {
    let mut stmt = conn.prepare(
            "SELECT id, execution_id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at, converted_task_id
             FROM work_attention_items
             WHERE work_item_id = ?1 OR (work_item_id IS NULL AND kind IN ('pane_spawn_failed', 'execution_bookmark_recovery_retired') AND (
                 SELECT COALESCE(s.root_task_id, e.work_item_id)
                 FROM work_executions e
                 LEFT JOIN pr_review_guide_source_comparisons c
                   ON e.kind = 'pr_review_guide' AND c.id = e.work_item_id
                 LEFT JOIN pr_review_guide_source_series s ON s.id = c.series_id
                 WHERE e.id = work_attention_items.execution_id
             ) = ?1)
             ORDER BY created_at ASC, id ASC",
        )?;
    let rows = stmt.query_map([work_item_id], map_attention_item)?;
    collect_rows(rows)
}
