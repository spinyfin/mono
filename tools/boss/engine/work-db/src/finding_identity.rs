//! Bind owner decisions to the PR and the finding's contents, across runs.
use super::*;
use boss_pr_review::ParsedRevisionFinding;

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
