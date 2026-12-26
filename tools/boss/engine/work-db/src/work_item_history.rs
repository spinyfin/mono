//! Snapshot queries for unified chronological work-item history assembly.
//!
//! All reads are scoped to a work item's revision family (its chain root plus
//! every revision in the chain, including soft-deleted revisions) and its
//! bound PR. Timestamp normalization, event synthesis, and deterministic
//! ordering live in the pure `boss-work-item-history` crate.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use boss_engine_storage_values::work_item_history::{
    HistoryAttentionGroupRecord, HistoryAttentionItemRecord, HistoryAuditRow, HistoryDecisionRecord,
    HistoryExecutionRecord, HistoryGuideFailedAttemptRecord, HistoryGuideVersionRecord, HistoryOperatorQuestionRecord,
    HistoryReviewVerdictRecord, HistoryRunRecord, HistoryTaskRecord, WorkItemHistorySnapshot,
};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::WorkDb;

pub(crate) const TASK_SELECT_COLS: &str = "id, short_id, name, kind, status, blocked_reason, parent_task_id,
    created_at, updated_at, completed_at, deleted_at, archived_at, archived_by, archived_reason,
    created_via, pr_url, pr_head_sha, ci_required_state, ci_required_detail,
    external_ref_kind, external_ref_canonical_id, external_ref_raw, external_ref_upstream_title,
    origin_task_short_id, origin_pr_number, source_automation_id,
    doc_path, doc_repo_remote_url, doc_branch, revision_delivered_at";

pub(crate) fn map_history_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryTaskRecord> {
    let external_ref_kind: Option<String> = row.get(19)?;
    let external_ref_canonical_id: Option<String> = row.get(20)?;
    let external_ref_web_url = match (external_ref_kind.as_deref(), external_ref_canonical_id.as_deref()) {
        (Some(kind), Some(canonical_id)) => {
            let url = crate::mappers::derive_external_ref_web_url(kind, canonical_id);
            (!url.is_empty()).then_some(url)
        }
        _ => None,
    };
    Ok(HistoryTaskRecord {
        id: row.get(0)?,
        short_id: row.get(1)?,
        name: row.get(2)?,
        kind: row.get(3)?,
        status: row.get(4)?,
        blocked_reason: row.get(5)?,
        parent_task_id: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        completed_at: row.get(9)?,
        deleted_at: row.get(10)?,
        archived_at: row.get(11)?,
        archived_by: row.get(12)?,
        archived_reason: row.get(13)?,
        created_via: row.get(14)?,
        pr_url: row.get(15)?,
        pr_head_sha: row.get(16)?,
        ci_required_state: row.get(17)?,
        ci_required_detail: row.get(18)?,
        external_ref_kind,
        external_ref_canonical_id,
        external_ref_raw: row.get(21)?,
        external_ref_web_url,
        external_ref_upstream_title: row.get(22)?,
        origin_task_short_id: row.get(23)?,
        origin_pr_number: row.get(24)?,
        source_automation_id: row.get(25)?,
        doc_path: row.get(26)?,
        doc_repo_remote_url: row.get(27)?,
        doc_branch: row.get(28)?,
        revision_delivered_at: row.get(29)?,
        product_id: None,
        product_name: None,
        product_slug: None,
        source_automation_name: None,
    })
}

pub(crate) fn map_history_audit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryAuditRow> {
    let lower_bound: i64 = row.get(8)?;
    Ok(HistoryAuditRow {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        property: row.get(2)?,
        old_value: row.get(3)?,
        new_value: row.get(4)?,
        actor: row.get(5)?,
        changed_at: row.get(6)?,
        basis: row.get(7)?,
        age_is_lower_bound: lower_bound != 0,
        reason_code: row.get(9)?,
        detail: row.get(10)?,
        operation_id: row.get(11)?,
        execution_id: row.get(12)?,
        failure_error: row.get(13)?,
    })
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count).collect::<Vec<_>>().join(", ")
}

fn load_task(conn: &Connection, id: &str) -> Result<Option<HistoryTaskRecord>> {
    let sql = format!("SELECT {TASK_SELECT_COLS} FROM tasks WHERE id = ?1");
    Ok(conn.query_row(&sql, [id], map_history_task).optional()?)
}

fn load_tasks(conn: &Connection, ids: &[String]) -> Result<Vec<HistoryTaskRecord>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {TASK_SELECT_COLS} FROM tasks WHERE id IN ({}) ORDER BY created_at ASC, id ASC",
        placeholders(ids.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(ids.iter()), map_history_task)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_executions(conn: &Connection, family_ids: &[String]) -> Result<Vec<HistoryExecutionRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let sql = format!(
        "SELECT id, work_item_id, owner_task_id, kind, status, driver, model,
                run_done_outcome, terminal_cause, last_error,
                pr_url, pr_head_before, pr_head_after, revision_stop_contributed_head,
                created_at, started_at, finished_at, pr_head_recorded_at
         FROM work_executions
         WHERE work_item_id IN ({ph}) OR owner_task_id IN ({ph})
         ORDER BY created_at ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params_vec: Vec<&String> = family_ids.iter().chain(family_ids.iter()).collect();
    let mut rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            Ok(HistoryExecutionRecord {
                id: row.get(0)?,
                work_item_id: row.get(1)?,
                owner_task_id: row.get(2)?,
                kind: row.get(3)?,
                status: row.get(4)?,
                driver: row.get(5)?,
                model: row.get(6)?,
                run_done_outcome: row.get(7)?,
                terminal_cause: row.get(8)?,
                last_error: row.get(9)?,
                pr_url: row.get(10)?,
                pr_head_before: row.get(11)?,
                pr_head_after: row.get(12)?,
                revision_stop_contributed_head: row.get(13)?,
                created_at: row.get(14)?,
                started_at: row.get(15)?,
                finished_at: row.get(16)?,
                pr_head_recorded_at: row.get(17)?,
                stale_reap_last_progress_at: None,
                stale_reap_threshold_secs: None,
                stale_reap_path: None,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let reaps = load_stale_reaps(conn, &ids)?;
    for row in &mut rows {
        if let Some(reap) = reaps.get(&row.id) {
            row.stale_reap_last_progress_at = reap.last_progress_at.clone();
            row.stale_reap_threshold_secs = reap.threshold_secs;
            row.stale_reap_path = reap.path.clone();
        }
    }
    Ok(rows)
}

struct HistoryStaleReap {
    last_progress_at: Option<String>,
    threshold_secs: Option<i64>,
    path: Option<String>,
}

fn load_stale_reaps(conn: &Connection, execution_ids: &[String]) -> Result<HashMap<String, HistoryStaleReap>> {
    if execution_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ph = placeholders(execution_ids.len());
    let sql = format!(
        "SELECT execution_id,
                json_extract(details_json, '$.last_progress_at'),
                CAST(json_extract(details_json, '$.threshold_secs') AS INTEGER),
                reap_path
         FROM execution_guardrail_events
         WHERE event_kind = 'stale_reap' AND execution_id IN ({ph})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(execution_ids.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            HistoryStaleReap {
                last_progress_at: row.get(1)?,
                threshold_secs: row.get(2)?,
                path: row.get(3)?,
            },
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, reap) = row?;
        out.insert(id, reap);
    }
    Ok(out)
}

fn load_runs(conn: &Connection, execution_ids: &[String]) -> Result<Vec<HistoryRunRecord>> {
    if execution_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(execution_ids.len());
    let sql = format!(
        "SELECT wr.id, wr.execution_id, COALESCE(we.owner_task_id, we.work_item_id), we.kind,
                wr.status, we.driver, COALESCE(wr.model, we.model),
                wr.error_text, wr.result_summary, wr.transcript_path,
                wr.created_at, wr.started_at, wr.finished_at, wr.semantic_progress_at
         FROM work_runs wr
         JOIN work_executions we ON we.id = wr.execution_id
         WHERE wr.execution_id IN ({ph})
         ORDER BY wr.created_at ASC, wr.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(execution_ids.iter()), |row| {
            Ok(HistoryRunRecord {
                id: row.get(0)?,
                execution_id: row.get(1)?,
                work_item_id: row.get(2)?,
                execution_kind: row.get(3)?,
                status: row.get(4)?,
                driver: row.get(5)?,
                model: row.get(6)?,
                error_text: row.get(7)?,
                result_summary: row.get(8)?,
                transcript_path: row.get(9)?,
                created_at: row.get(10)?,
                started_at: row.get(11)?,
                finished_at: row.get(12)?,
                semantic_progress_at: row.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_audit_rows(conn: &Connection, family_ids: &[String]) -> Result<Vec<HistoryAuditRow>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let sql = format!(
        "SELECT id, work_item_id, property, old_value, new_value, actor, changed_at, basis,
                age_is_lower_bound, reason_code, detail, operation_id, execution_id, failure_error
         FROM task_status_audit
         WHERE work_item_id IN ({ph})
           AND property IN (
               'status', 'ci_required_state', 'pr_url', 'pr_head_sha', 'deleted_at',
               'merge_intent', 'execution_abandoned', 'review_guide_viewed', 'pr_head_published',
               'pr_draft_created', 'pr_draft_published', 'pr_draft_returned'
           )
         ORDER BY id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt
        .query_map(params_from_iter(family_ids.iter()), map_history_audit_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.extend(crate::park_wake::history_rows(conn, family_ids)?);
    Ok(rows)
}

fn load_review_verdicts(
    conn: &Connection,
    family_ids: &[String],
    pr_url: Option<&str>,
) -> Result<Vec<HistoryReviewVerdictRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let (pr_clause, params_vec): (String, Vec<String>) = match pr_url {
        Some(url) => {
            let mut p = family_ids.to_vec();
            p.push(url.to_owned());
            (
                " OR v.batch_id IN (SELECT id FROM pr_review_batches WHERE pr_url = ?)".to_owned(),
                p,
            )
        }
        None => (String::new(), family_ids.to_vec()),
    };
    let sql = format!(
        "SELECT v.id, v.execution_id, v.work_item_id, v.batch_id, v.head_sha,
                v.findings_count, v.revision_warranted, v.gate_outcome, v.revision_task_id,
                m.role, COALESCE(m.requested_driver, e.driver), COALESCE(m.resolved_model, e.model),
                v.created_at
         FROM pr_review_verdicts v
         LEFT JOIN pr_review_batch_members m ON m.execution_id = v.execution_id
         LEFT JOIN work_executions e ON e.id = v.execution_id
         WHERE v.work_item_id IN ({ph}){pr_clause}
         ORDER BY v.created_at ASC, v.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec.iter()), |row| {
            let rev_warranted: i64 = row.get(6)?;
            Ok(HistoryReviewVerdictRecord {
                id: row.get(0)?,
                execution_id: row.get(1)?,
                work_item_id: row.get(2)?,
                batch_id: row.get(3)?,
                head_sha: row.get(4)?,
                findings_count: row.get(5)?,
                revision_warranted: rev_warranted != 0,
                gate_outcome: row.get(7)?,
                revision_task_id: row.get(8)?,
                reviewer_role: row.get(9)?,
                reviewer_driver: row.get(10)?,
                reviewer_model: row.get(11)?,
                created_at: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_guide_versions(
    conn: &Connection,
    root_id: &str,
    pr_url: Option<&str>,
) -> Result<Vec<HistoryGuideVersionRecord>> {
    let mut stmt = conn.prepare(
        "SELECT v.id, v.series_id, v.comparison_id, v.attempt_id, s.canonical_pr_url,
                c.head_sha, a.driver, a.model, a.execution_id, v.prompt_version, v.generated_at
         FROM pr_review_guide_versions v
         JOIN pr_review_guide_source_series s ON s.id = v.series_id
         LEFT JOIN pr_review_guide_source_comparisons c ON c.id = v.comparison_id
         LEFT JOIN pr_review_guide_attempts a ON a.id = v.attempt_id
         WHERE s.root_task_id = ?1 OR (?2 IS NOT NULL AND s.canonical_pr_url = ?2)
         ORDER BY v.generated_at ASC, v.id ASC",
    )?;
    let rows = stmt
        .query_map(params![root_id, pr_url], |row| {
            Ok(HistoryGuideVersionRecord {
                id: row.get(0)?,
                series_id: row.get(1)?,
                comparison_id: row.get(2)?,
                attempt_id: row.get(3)?,
                pr_url: row.get(4)?,
                head_sha: row.get(5)?,
                driver: row.get(6)?,
                model: row.get(7)?,
                execution_id: row.get(8)?,
                prompt_version: row.get(9)?,
                generated_at: row.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_guide_failed_attempts(
    conn: &Connection,
    root_id: &str,
    pr_url: Option<&str>,
) -> Result<Vec<HistoryGuideFailedAttemptRecord>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.series_id, a.comparison_id, s.canonical_pr_url,
                c.head_sha, a.driver, a.model, a.execution_id, a.status, a.error,
                a.finished_at, a.created_at
         FROM pr_review_guide_attempts a
         JOIN pr_review_guide_source_series s ON s.id = a.series_id
         LEFT JOIN pr_review_guide_source_comparisons c ON c.id = a.comparison_id
         WHERE (s.root_task_id = ?1 OR (?2 IS NOT NULL AND s.canonical_pr_url = ?2))
           AND a.status IN ('failed', 'cancelled')
         ORDER BY COALESCE(a.finished_at, a.created_at) ASC, a.id ASC",
    )?;
    let rows = stmt
        .query_map(params![root_id, pr_url], |row| {
            Ok(HistoryGuideFailedAttemptRecord {
                id: row.get(0)?,
                series_id: row.get(1)?,
                comparison_id: row.get(2)?,
                pr_url: row.get(3)?,
                head_sha: row.get(4)?,
                driver: row.get(5)?,
                model: row.get(6)?,
                execution_id: row.get(7)?,
                status: row.get(8)?,
                error: row.get(9)?,
                finished_at: row.get(10)?,
                created_at: row.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_operator_questions(conn: &Connection, family_ids: &[String]) -> Result<Vec<HistoryOperatorQuestionRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let sql = format!(
        "SELECT id, work_item_id, execution_id, status, question_json, answer_json,
                answered_by, withdrawn_reason, created_at, answered_at, withdrawn_at
         FROM operator_questions
         WHERE work_item_id IN ({ph})
         ORDER BY created_at ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(family_ids.iter()), |row| {
            Ok(HistoryOperatorQuestionRecord {
                id: row.get(0)?,
                work_item_id: row.get(1)?,
                execution_id: row.get(2)?,
                status: row.get(3)?,
                question_json: row.get(4)?,
                answer_json: row.get(5)?,
                answered_by: row.get(6)?,
                withdrawn_reason: row.get(7)?,
                created_at: row.get(8)?,
                answered_at: row.get(9)?,
                withdrawn_at: row.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_attention_items(
    conn: &Connection,
    root_id: &str,
    family_ids: &[String],
    execution_ids: &[String],
) -> Result<Vec<HistoryAttentionItemRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let fam_ph = placeholders(family_ids.len());
    let (exec_clause, params_vec): (String, Vec<&String>) = if execution_ids.is_empty() {
        (String::new(), family_ids.iter().collect())
    } else {
        let exec_ph = placeholders(execution_ids.len());
        (
            format!(" OR wai.execution_id IN ({exec_ph})"),
            family_ids.iter().chain(execution_ids.iter()).collect(),
        )
    };
    let sql = format!(
        "SELECT wai.id, COALESCE(wai.work_item_id, we.owner_task_id, we.work_item_id),
                COALESCE(wai.execution_id, wai.source_execution_id),
                wai.kind, wai.status, wai.title, wai.converted_task_id,
                wai.created_at, wai.resolved_at
         FROM work_attention_items wai
         LEFT JOIN work_executions we ON we.id = wai.execution_id
         WHERE wai.work_item_id IN ({fam_ph}){exec_clause}
         ORDER BY wai.created_at ASC, wai.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            let work_item_id: Option<String> = row.get(1)?;
            Ok(HistoryAttentionItemRecord {
                id: row.get(0)?,
                work_item_id: work_item_id.unwrap_or_else(|| root_id.to_owned()),
                execution_id: row.get(2)?,
                kind: row.get(3)?,
                status: row.get(4)?,
                title: row.get(5)?,
                converted_task_id: row.get(6)?,
                created_at: row.get(7)?,
                resolved_at: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_attention_groups(
    conn: &Connection,
    root_id: &str,
    family_ids: &[String],
) -> Result<Vec<HistoryAttentionGroupRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let sql = format!(
        "SELECT g.id, g.short_id, COALESCE(g.association_task_id, g.source_task_id),
                g.kind, g.state,
                (SELECT COUNT(*) FROM attentions a WHERE a.group_id = g.id),
                (SELECT COUNT(*) FROM attentions a WHERE a.group_id = g.id AND a.answer_state != 'open'),
                g.dismissed_reason, g.produced_artifact_kind, g.produced_artifact_ref,
                g.created_at, g.actioned_at, g.dismissed_at
         FROM attention_groups g
         WHERE g.association_task_id IN ({ph}) OR g.source_task_id IN ({ph})
         ORDER BY g.created_at ASC, g.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params_vec: Vec<&String> = family_ids.iter().chain(family_ids.iter()).collect();
    let rows = stmt
        .query_map(params_from_iter(params_vec), |row| {
            let work_item_id: Option<String> = row.get(2)?;
            Ok(HistoryAttentionGroupRecord {
                id: row.get(0)?,
                short_id: row.get(1)?,
                work_item_id: work_item_id.unwrap_or_else(|| root_id.to_owned()),
                kind: row.get(3)?,
                state: row.get(4)?,
                member_count: row.get(5)?,
                answered_count: row.get(6)?,
                dismissed_reason: row.get(7)?,
                produced_artifact_kind: row.get(8)?,
                produced_artifact_ref: row.get(9)?,
                created_at: row.get(10)?,
                actioned_at: row.get(11)?,
                dismissed_at: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_decisions(conn: &Connection, family_ids: &[String]) -> Result<Vec<HistoryDecisionRecord>> {
    if family_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ph = placeholders(family_ids.len());
    let mut out = Vec::new();
    {
        let sql = format!(
            "SELECT id, short_id, related_work_item_id, kind, status, title, created_by, body, created_at
             FROM product_decisions
             WHERE related_work_item_id IN ({ph})
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(family_ids.iter()), |row| {
            Ok(HistoryDecisionRecord {
                id: row.get(0)?,
                short_id: row.get(1)?,
                work_item_id: row.get(2)?,
                source: "product_decision".to_owned(),
                kind: row.get(3)?,
                status: row.get(4)?,
                title: row.get(5)?,
                actor: row.get(6)?,
                detail: row.get(7)?,
                created_at: row.get(8)?,
                answered_at: None,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    {
        let sql = format!(
            "SELECT id, work_item_id, severity, answer, finding_title, scope_reason,
                    CAST(raised_at AS TEXT),
                    CASE WHEN answered_at IS NOT NULL THEN CAST(answered_at AS TEXT) ELSE NULL END
             FROM pr_review_scope_decisions
             WHERE work_item_id IN ({ph})
             ORDER BY raised_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(family_ids.iter()), |row| {
            Ok(HistoryDecisionRecord {
                id: row.get(0)?,
                short_id: None,
                work_item_id: row.get(1)?,
                source: "review_scope_decision".to_owned(),
                kind: row.get(2)?,
                status: row.get(3)?,
                title: row.get(4)?,
                actor: Some("human".to_owned()),
                detail: row.get(5)?,
                created_at: row.get(6)?,
                answered_at: row.get(7)?,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    {
        // Cross-product follow-ups are audited on the created item. Surface
        // who filed them and why on the originating item's history too.
        let sql = format!(
            "SELECT a.id,
                    json_extract(a.detail_json, '$.routed_target.originating_item'),
                    json_extract(a.detail_json, '$.routed_target.product_slug'),
                    json_extract(a.detail_json, '$.routed_target.repository'),
                    a.target_id,
                    a.created_at
             FROM gatekeeper_actions a
             WHERE a.action_kind = 'create_followup'
               AND json_extract(a.detail_json, '$.routed_target.cross_product') = 1
               AND json_extract(a.detail_json, '$.routed_target.originating_item') IN ({ph})
             ORDER BY a.created_at ASC, a.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(family_ids.iter()), |row| {
            let originating: String = row.get(1)?;
            let product_slug: Option<String> = row.get(2)?;
            let repository: Option<String> = row.get(3)?;
            let created_id: String = row.get(4)?;
            let title = format!(
                "Filed a follow-up in product `{}`{}",
                product_slug.as_deref().unwrap_or("another product"),
                repository
                    .as_deref()
                    .map(|repo| format!(" because it owns repository `{repo}`"))
                    .unwrap_or_default()
            );
            Ok(HistoryDecisionRecord {
                id: row.get(0)?,
                short_id: None,
                work_item_id: originating,
                source: "gatekeeper_routed_followup".to_owned(),
                kind: "create_followup".to_owned(),
                status: "filed".to_owned(),
                title,
                actor: Some(crate::gatekeeper_guard::ACTOR.to_owned()),
                detail: Some(format!("Created {created_id} from this item.")),
                created_at: row.get(5)?,
                answered_at: None,
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

impl WorkDb {
    /// Record when a worker's own push put `sha` on its PR, so history can date
    /// the head update by the publication rather than by when it was noticed.
    /// The first publication of a head wins.
    pub fn record_pr_head_published(&self, work_item_id: &str, sha: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
             SELECT ?1, 'pr_head_published', ?2, 'worker', strftime('%s', 'now'), 'worker_events::publication'
             WHERE NOT EXISTS (SELECT 1 FROM task_status_audit
                 WHERE work_item_id = ?1 AND property = 'pr_head_published' AND new_value = ?2)",
            params![work_item_id, sha],
        )?;
        // Pin the family's first published head at publication, for every arm,
        // so a later fix pushed while the worker is still live never replaces it.
        crate::family_outcomes::ledger_pin_first_head(&conn, "pr_family_outcomes", work_item_id, sha)?;
        Ok(())
    }

    /// Collect all raw records needed to assemble the unified chronological
    /// history for `work_item_id`, its revision family, and its bound PR.
    pub fn work_item_history_snapshot(&self, work_item_id: &str) -> Result<WorkItemHistorySnapshot> {
        let conn = self.connect()?;
        if load_task(&conn, work_item_id)?.is_none() {
            let is_container: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM products WHERE id = ?1)
                     OR EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                    [work_item_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if is_container {
                bail!("{work_item_id} is a product/project, not a task — history applies to work items");
            }
            bail!("work item not found: {work_item_id}");
        }

        let root_id = crate::chain_helpers::chain_root(&conn, work_item_id)?;
        let Some(root) = load_task(&conn, &root_id)? else {
            bail!("work item chain root not found: {root_id}");
        };
        let revision_ids = crate::chain_helpers::collect_chain_revision_ids_including_deleted(&conn, &root.id)?;
        let revisions = load_tasks(&conn, &revision_ids)?;

        let mut family_ids = Vec::with_capacity(1 + revisions.len());
        family_ids.push(root.id.clone());
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(root.id.clone());
        for rev in &revisions {
            if seen.insert(rev.id.clone()) {
                family_ids.push(rev.id.clone());
            }
        }

        let source_automation_name = root.source_automation_id.as_deref().and_then(|aid| {
            conn.query_row("SELECT name FROM automations WHERE id = ?1", [aid], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
        });

        let origin = match root.origin_task_short_id {
            Some(short_id) => {
                let sql = format!(
                    "SELECT {TASK_SELECT_COLS} FROM tasks \
                     WHERE short_id = ?1 AND product_id = (SELECT product_id FROM tasks WHERE id = ?2)"
                );
                conn.query_row(&sql, rusqlite::params![short_id, &root.id], map_history_task)
                    .optional()?
            }
            None => None,
        };
        let family_refs: Vec<&str> = family_ids.iter().map(String::as_str).collect();
        let pr_title = crate::review_scope_gate::recorded_pr_title(&conn, &family_refs)?;
        let executions = load_executions(&conn, &family_ids)?;
        let execution_ids: Vec<String> = executions.iter().map(|e| e.id.clone()).collect();
        let runs = load_runs(&conn, &execution_ids)?;
        let audit_rows = load_audit_rows(&conn, &family_ids)?;
        let review_verdicts = load_review_verdicts(&conn, &family_ids, root.pr_url.as_deref())?;
        let guide_versions = load_guide_versions(&conn, &root.id, root.pr_url.as_deref())?;
        let guide_failed_attempts = load_guide_failed_attempts(&conn, &root.id, root.pr_url.as_deref())?;
        let operator_questions = load_operator_questions(&conn, &family_ids)?;
        let attention_items = load_attention_items(&conn, &root.id, &family_ids, &execution_ids)?;
        let attention_groups = load_attention_groups(&conn, &root.id, &family_ids)?;
        let decisions = load_decisions(&conn, &family_ids)?;
        let pr_family_opened_at = conn
            .query_row(
                "SELECT opened_at FROM pr_family_outcomes WHERE work_item_id = ?1",
                [&root.id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();

        drop(conn);
        let (cost_records, cost_revisions_included) = self.cost_records_for_work_item_with_revisions(&root.id)?;

        Ok(WorkItemHistorySnapshot {
            requested_work_item_id: work_item_id.to_owned(),
            root,
            origin,
            pr_title,
            revisions,
            source_automation_name,
            executions,
            runs,
            audit_rows,
            review_verdicts,
            guide_versions,
            guide_failed_attempts,
            operator_questions,
            attention_items,
            attention_groups,
            decisions,
            pr_family_opened_at,
            cost_records,
            cost_revisions_included,
        })
    }
}

impl WorkDb {
    pub fn merge_click_historical_pr_bindings(&self, number: i64) -> anyhow::Result<Vec<(String, String)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, pr_url FROM tasks WHERE pr_url IS NOT NULL
             UNION SELECT work_item_id, pr_url FROM merge_intents
             UNION SELECT work_item_id, json_extract(new_value, '$.pr_url')
               FROM task_status_audit WHERE property = 'merge_intent' AND json_valid(new_value)
                 AND json_extract(new_value, '$.pr_url') IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        let mut bindings = Vec::new();
        for row in rows {
            let (id, url) = row?;
            if crate::pr_state::stored_pr_number(&url) == Some(number) {
                for revision in crate::chain_helpers::collect_chain_revision_ids_including_deleted(&conn, &id)? {
                    bindings.push((revision, url.clone()));
                }
                bindings.push((id, url));
            }
        }
        Ok(bindings)
    }
}

#[cfg(test)]
mod tests {
    use crate::WorkDbTestCreators;
    use boss_protocol::CreateChoreInput;

    use crate::test_support::{create_test_product_named, open_db};

    #[test]
    fn origin_lookup_scopes_short_id_to_root_product() {
        let (_dir, db) = open_db();
        let product_a = create_test_product_named(&db, "Product A");
        let product_b = create_test_product_named(&db, "Product B");

        let origin_a = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_a.id.clone())
                    .name("Origin in A")
                    .build(),
            )
            .unwrap();
        let origin_b = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_b.id.clone())
                    .name("Origin in B")
                    .build(),
            )
            .unwrap();
        assert_eq!(origin_a.short_id, origin_b.short_id);
        let shared_short_id = origin_b.short_id.expect("short_id assigned");

        let followup_b = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_b.id.clone())
                    .name("Follow-up in B")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET origin_task_short_id = ?1 WHERE id = ?2",
                rusqlite::params![shared_short_id, &followup_b.id],
            )
            .unwrap();
        }

        let snapshot = db.work_item_history_snapshot(&followup_b.id).unwrap();
        let origin = snapshot.origin.expect("origin resolved in same product");
        assert_eq!(origin.id, origin_b.id);
        assert_eq!(origin.name, "Origin in B");
    }

    #[test]
    fn external_ref_web_url_is_derived_from_kind_and_canonical_id() {
        let (_dir, db) = open_db();
        let product = create_test_product_named(&db, "Tracker Product");
        let gh_item = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("GitHub linked")
                    .build(),
            )
            .unwrap();
        let unknown_item = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name("Unknown tracker linked")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET external_ref_kind = 'github', external_ref_canonical_id = 'spinyfin/mono#12', external_ref_raw = '{\"issue_number\":12}' WHERE id = ?1",
                [&gh_item.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET external_ref_kind = 'jira', external_ref_canonical_id = 'BOSS-42', external_ref_raw = 'null' WHERE id = ?1",
                [&unknown_item.id],
            )
            .unwrap();
        }

        let gh_snapshot = db.work_item_history_snapshot(&gh_item.id).unwrap();
        assert_eq!(
            gh_snapshot.root.external_ref_web_url.as_deref(),
            Some("https://github.com/spinyfin/mono/issues/12")
        );

        let unknown_snapshot = db.work_item_history_snapshot(&unknown_item.id).unwrap();
        assert_eq!(unknown_snapshot.root.external_ref_web_url, None);
    }
}
