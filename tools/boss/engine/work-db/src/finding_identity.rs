//! Bind owner decisions to the PR and the finding's contents, across runs.
use super::*;
use boss_pr_review::ParsedRevisionFinding;

pub(crate) const MIGRATION_ID: &str = "20261206_0051_finding_identity";

pub(crate) fn snapshot(finding: &ParsedRevisionFinding) -> Result<String> {
    // Reviewer ordering and unrelated PR commits do not change the decision.
    Ok(serde_json::to_string(&(
        &finding.title,
        &finding.detail,
        &finding.file,
        &finding.severity,
        &finding.required_resolution,
        &finding.resolution_rationale,
    ))?)
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !super::schema_init::table_has_column(conn, "pr_review_finding_dispositions", "finding_snapshot")? {
        conn.execute_batch("ALTER TABLE pr_review_finding_dispositions ADD COLUMN finding_snapshot TEXT;")?;
    }
    let mut stmt = conn.prepare(
        "SELECT d.id, d.finding_id, t.description FROM pr_review_finding_dispositions d
         JOIN tasks t ON t.id = d.work_item_id WHERE d.finding_snapshot IS NULL",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, finding_id, description) = row?;
        let findings = boss_pr_review::parse_revision_findings(&description);
        let mut matches = findings.iter().filter(|finding| finding.id == finding_id);
        if let Some(finding) = matches.next().filter(|_| matches.next().is_none()) {
            conn.execute(
                "UPDATE pr_review_finding_dispositions SET finding_snapshot = ?2 WHERE id = ?1",
                params![id, snapshot(finding)?],
            )?;
        }
    }
    let old_questions = conn
        .prepare(
            "SELECT DISTINCT confirmation_question_id FROM pr_review_finding_dispositions
         WHERE owner_answer IS NULL AND confirmation_question_id IS NOT NULL",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS pr_review_finding_identity_idx
         ON pr_review_finding_dispositions(pr_url, finding_id, finding_snapshot);
         UPDATE pr_review_finding_dispositions AS pending
         SET (owner_answer, owner_answered_at, confirmation_question_id, disposition, evidence, triggered_confirmation) =
             (SELECT decided.owner_answer, decided.owner_answered_at, decided.confirmation_question_id,
                     decided.disposition, decided.evidence, decided.triggered_confirmation
              FROM pr_review_finding_dispositions decided
              WHERE decided.pr_url = pending.pr_url AND decided.finding_id = pending.finding_id
                AND decided.finding_snapshot = pending.finding_snapshot AND decided.owner_answer IS NOT NULL
              ORDER BY decided.owner_answered_at DESC, decided.id DESC LIMIT 1)
         WHERE pending.owner_answer IS NULL AND EXISTS (
             SELECT 1 FROM pr_review_finding_dispositions decided
             WHERE decided.pr_url = pending.pr_url AND decided.finding_id = pending.finding_id
               AND decided.finding_snapshot = pending.finding_snapshot AND decided.owner_answer IS NOT NULL);",
    )?;
    for question in old_questions {
        let withdrawn = conn.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'finding_already_answered'
             WHERE id = ?1 AND status = 'open' AND NOT EXISTS (
                 SELECT 1 FROM pr_review_finding_dispositions
                 WHERE confirmation_question_id = ?1 AND owner_answer IS NULL)",
            [&question],
        )?;
        if withdrawn > 0 {
            crate::task_status_audit::execute(conn, "finding_identity_upgrade", "engine",
                "UPDATE tasks SET status = 'todo', autostart = 1, blocked_reason = NULL,
                    blocked_detail = NULL, last_status_actor = 'engine', updated_at = ?2
                 WHERE id = (SELECT work_item_id FROM operator_questions WHERE id = ?1)
                   AND deleted_at IS NULL AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'
                   AND NOT EXISTS (SELECT 1 FROM operator_questions q WHERE q.work_item_id = tasks.id AND q.status = 'open')",
                params![question, now_string()],
            )?;
        }
    }
    Ok(())
}

/// Reuse the decision for identical finding content, even if the worker uses
/// a new proposal key or the review round advances. Evidence stays exactly as
/// the owner saw it; a repeated proposal cannot broaden an accepted deferral.
pub(crate) fn prior_decision(
    conn: &Connection,
    pr_url: Option<&str>,
    finding_id: &str,
    snapshot: &str,
    work_item_id: &str,
) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT id FROM pr_review_finding_dispositions
         WHERE pr_url IS ?1 AND finding_id = ?2 AND finding_snapshot = ?3
           AND (?1 IS NOT NULL OR work_item_id = ?4)
           AND (owner_answer IS NOT NULL OR confirmation_question_id IS NOT NULL)
         ORDER BY owner_answered_at DESC, created_at DESC, id DESC LIMIT 1",
            params![pr_url, finding_id, snapshot, work_item_id],
            |row| row.get(0),
        )
        .optional()?)
}
