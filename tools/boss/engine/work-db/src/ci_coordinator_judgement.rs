//! Durable storage and transactional helpers for background-coordinator CI
//! judgements: ambiguous job classification, fair-test attempt refund, and the
//! bounded one-extra-attempt-per-PR budget extension.

use boss_protocol::{
    CiAmbiguousClassificationRequest, CiCoordinatorClassification, CiExhaustedBudgetRequest,
    CiFairTestJudgementRequest, GatekeeperAction, GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState,
    GatekeeperTriggerKind,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::*;
use crate::gatekeeper::{
    GATEKEEPER_EVENT_SELECT, GatekeeperIngressOutcome, insert_gatekeeper_event_row, map_gatekeeper_action,
    map_gatekeeper_event, task_description_sha256,
};

pub(crate) const MIGRATION_ID: &str = "20261207_0045_ci_coordinator_judgement";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_coordinator_extra_attempts (
            id                  TEXT PRIMARY KEY,
            product_id          TEXT NOT NULL,
            work_item_id        TEXT NOT NULL,
            pr_url              TEXT NOT NULL,
            head_sha            TEXT NOT NULL,
            gatekeeper_event_id TEXT NOT NULL,
            granted             INTEGER NOT NULL,
            focus               TEXT,
            reason              TEXT NOT NULL,
            consumed_attempt_id TEXT,
            created_at          TEXT NOT NULL,
            UNIQUE (work_item_id, pr_url, head_sha)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_ci_coordinator_one_granted_per_pr
            ON ci_coordinator_extra_attempts (work_item_id, pr_url)
            WHERE granted = 1;",
    )?;
    Ok(())
}

/// Durable record of a coordinator extra-attempt decision on a PR.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiCoordinatorExtraAttempt {
    pub id: String,
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub gatekeeper_event_id: String,
    pub granted: bool,
    pub focus: Option<String>,
    pub reason: String,
    pub consumed_attempt_id: Option<String>,
    pub created_at: String,
}

/// State of a previously requested background-coordinator CI judgement.
#[derive(Debug, Clone)]
pub enum CiJudgementLookup {
    Pending {
        event_id: String,
    },
    Resolved {
        event: GatekeeperEvent,
        action: Option<GatekeeperAction>,
    },
    Fallback {
        event: GatekeeperEvent,
    },
}

/// Parsed coordinator verdict on an ambiguous CI failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAmbiguousClassification {
    pub event_id: String,
    pub classification: CiCoordinatorClassification,
    pub reason: String,
}

fn map_extra_attempt(row: &Row<'_>) -> rusqlite::Result<CiCoordinatorExtraAttempt> {
    Ok(CiCoordinatorExtraAttempt {
        id: row.get(0)?,
        product_id: row.get(1)?,
        work_item_id: row.get(2)?,
        pr_url: row.get(3)?,
        head_sha: row.get(4)?,
        gatekeeper_event_id: row.get(5)?,
        granted: row.get::<_, i64>(6)? != 0,
        focus: row.get(7)?,
        reason: row.get(8)?,
        consumed_attempt_id: row.get(9)?,
        created_at: row.get(10)?,
    })
}

pub(crate) fn has_granted_extra_attempt_in_tx(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM ci_coordinator_extra_attempts
              WHERE work_item_id = ?1 AND pr_url = ?2 AND granted = 1
         )",
        params![work_item_id, pr_url],
        |row| row.get(0),
    )?)
}

pub(crate) fn record_extra_attempt_in_tx(
    conn: &Connection,
    event: &GatekeeperEvent,
    req: &CiExhaustedBudgetRequest,
    granted: bool,
    focus: Option<&str>,
    reason: &str,
    now: &str,
) -> Result<CiCoordinatorExtraAttempt> {
    let id = next_id("ccea");
    conn.execute(
        "INSERT INTO ci_coordinator_extra_attempts (
            id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
            granted, focus, reason, consumed_attempt_id, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)",
        params![
            id,
            event.product_id,
            event.work_item_id,
            req.pr_url,
            req.head_sha,
            event.id,
            i64::from(granted),
            focus,
            reason,
            now,
        ],
    )?;
    Ok(conn.query_row(
        "SELECT id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                granted, focus, reason, consumed_attempt_id, created_at
           FROM ci_coordinator_extra_attempts
          WHERE id = ?1",
        [&id],
        map_extra_attempt,
    )?)
}

/// Extract `pr_url` from a CI judgement event's `original_payload_json` so
/// resolution and fail-open passthrough can stage `PrReconcileRequested`.
pub(crate) fn ci_judgement_pr_url(event: &GatekeeperEvent) -> Option<String> {
    if !event.trigger_kind.is_ci_judgement() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&event.original_payload_json).ok()?;
    val.get("pr_url")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn event_matches_ci_key(
    trigger_kind: GatekeeperTriggerKind,
    payload_json: &str,
    head_sha: &str,
    secondary: &str,
) -> bool {
    match trigger_kind {
        GatekeeperTriggerKind::CiAmbiguousClassification => {
            serde_json::from_str::<CiAmbiguousClassificationRequest>(payload_json)
                .is_ok_and(|r| r.head_sha == head_sha && r.job_id == secondary)
        }
        GatekeeperTriggerKind::CiFairTestJudgement => serde_json::from_str::<CiFairTestJudgementRequest>(payload_json)
            .is_ok_and(|r| r.head_sha == head_sha && r.attempt_id == secondary),
        GatekeeperTriggerKind::CiExhaustedBudget => serde_json::from_str::<CiExhaustedBudgetRequest>(payload_json)
            .is_ok_and(|r| r.head_sha == head_sha && r.pr_url == secondary),
        _ => false,
    }
}

fn lookup_ci_judgement_in_conn(
    conn: &Connection,
    work_item_id: &str,
    trigger_kind: GatekeeperTriggerKind,
    head_sha: &str,
    secondary: &str,
) -> Result<Option<CiJudgementLookup>> {
    let mut stmt = conn.prepare(&format!(
        "{GATEKEEPER_EVENT_SELECT}
         WHERE work_item_id = ?1 AND trigger_kind = ?2
         ORDER BY CAST(created_at AS INTEGER) DESC, id DESC"
    ))?;
    let events = collect_rows(stmt.query_map(params![work_item_id, trigger_kind.as_str()], map_gatekeeper_event)?)?;
    let Some(event) = events
        .into_iter()
        .find(|ev| event_matches_ci_key(trigger_kind, &ev.original_payload_json, head_sha, secondary))
    else {
        return Ok(None);
    };
    if event.state.is_active() {
        return Ok(Some(CiJudgementLookup::Pending { event_id: event.id }));
    }
    if event.state == GatekeeperEventState::Resolved && event.disposition == Some(GatekeeperDisposition::Judged) {
        let action = conn
            .query_row(
                "SELECT id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at
                   FROM gatekeeper_actions
                  WHERE gatekeeper_event_id = ?1
                  ORDER BY CAST(created_at AS INTEGER) DESC, id DESC
                  LIMIT 1",
                [&event.id],
                map_gatekeeper_action,
            )
            .optional()?;
        return Ok(Some(CiJudgementLookup::Resolved { event, action }));
    }
    Ok(Some(CiJudgementLookup::Fallback { event }))
}

impl WorkDb {
    pub fn find_ci_ambiguous_judgement(
        &self,
        work_item_id: &str,
        head_sha: &str,
        job_id: &str,
    ) -> Result<Option<CiJudgementLookup>> {
        let conn = self.connect()?;
        lookup_ci_judgement_in_conn(
            &conn,
            work_item_id,
            GatekeeperTriggerKind::CiAmbiguousClassification,
            head_sha,
            job_id,
        )
    }

    pub fn parse_resolved_ambiguous_judgement(lookup: &CiJudgementLookup) -> Option<ResolvedAmbiguousClassification> {
        let CiJudgementLookup::Resolved { event, action } = lookup else {
            return None;
        };
        let detail: serde_json::Value = serde_json::from_str(&action.as_ref()?.detail_json).ok()?;
        let raw_class = detail
            .get("resolution")
            .and_then(|r| r.get("classification"))
            .or_else(|| detail.get("classification"))
            .and_then(serde_json::Value::as_str)?;
        let classification: CiCoordinatorClassification = raw_class.parse().ok()?;
        let reason = detail
            .get("outcome")
            .and_then(|o| o.get("reason"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned)
            .or_else(|| event.decision_summary.clone())
            .or_else(|| {
                detail
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| classification.to_string());
        Some(ResolvedAmbiguousClassification {
            event_id: event.id.clone(),
            classification,
            reason,
        })
    }

    pub fn find_ci_fair_test_judgement(
        &self,
        work_item_id: &str,
        head_sha: &str,
        attempt_id: &str,
    ) -> Result<Option<CiJudgementLookup>> {
        let conn = self.connect()?;
        lookup_ci_judgement_in_conn(
            &conn,
            work_item_id,
            GatekeeperTriggerKind::CiFairTestJudgement,
            head_sha,
            attempt_id,
        )
    }

    pub fn find_ci_exhausted_budget_judgement(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
    ) -> Result<Option<CiJudgementLookup>> {
        let conn = self.connect()?;
        lookup_ci_judgement_in_conn(
            &conn,
            work_item_id,
            GatekeeperTriggerKind::CiExhaustedBudget,
            head_sha,
            pr_url,
        )
    }

    /// Enqueue one CI judgement `gatekeeper_events` row. Idempotent on
    /// `(work_item_id, trigger_kind, head_sha, key)`. When the background
    /// coordinator is currently unavailable, writes a `passthrough_unavailable`
    /// audit row and returns `GatekeeperIngressOutcome::Passthrough` so the
    /// caller falls back to deterministic behaviour immediately on the same sweep.
    pub fn enqueue_ci_judgement_event(
        &self,
        work_item_id: &str,
        trigger_kind: GatekeeperTriggerKind,
        head_sha: &str,
        secondary_key: &str,
        payload_json: &str,
    ) -> Result<GatekeeperIngressOutcome> {
        anyhow::ensure!(
            trigger_kind.is_ci_judgement(),
            "enqueue_ci_judgement_event requires a CI judgement trigger_kind, got {trigger_kind}"
        );
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(GatekeeperIngressOutcome::TaskMissing);
        };
        if let Some(existing) = lookup_ci_judgement_in_conn(&tx, work_item_id, trigger_kind, head_sha, secondary_key)? {
            tx.commit()?;
            return Ok(match existing {
                CiJudgementLookup::Pending { .. } => GatekeeperIngressOutcome::AlreadyActive,
                CiJudgementLookup::Resolved { event, .. } | CiJudgementLookup::Fallback { event } => {
                    GatekeeperIngressOutcome::Passthrough {
                        event_id: event.id,
                        disposition: event
                            .disposition
                            .unwrap_or(GatekeeperDisposition::PassthroughUnavailable),
                        operator_question_id: None,
                    }
                }
            });
        }
        let has_active: bool = tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM gatekeeper_events
                  WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating')
             )",
            [work_item_id],
            |row| row.get(0),
        )?;
        if has_active {
            tx.commit()?;
            return Ok(GatekeeperIngressOutcome::AlreadyActive);
        }
        let execution_id: String = tx
            .query_row(
                "SELECT id FROM work_executions
                  WHERE work_item_id = ?1
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        let now = now_string();
        let desc_sha = task_description_sha256(&task.description);
        let event_id = next_id("gk");
        if crate::bg_coordinator::unavailable(&tx)? {
            let event = GatekeeperEvent::builder()
                .id(event_id.clone())
                .work_item_id(task.id.clone())
                .product_id(task.product_id)
                .execution_id(execution_id)
                .trigger_kind(trigger_kind)
                .original_payload_json(payload_json)
                .task_snapshot_updated_at(task.updated_at)
                .task_description_sha256(desc_sha)
                .state(GatekeeperEventState::Passthrough)
                .disposition(GatekeeperDisposition::PassthroughUnavailable)
                .created_at(now.clone())
                .resolved_at(now)
                .build();
            insert_gatekeeper_event_row(&tx, &event)?;
            tx.commit()?;
            return Ok(GatekeeperIngressOutcome::Passthrough {
                event_id,
                disposition: GatekeeperDisposition::PassthroughUnavailable,
                operator_question_id: None,
            });
        }
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id)
            .execution_id(execution_id)
            .trigger_kind(trigger_kind)
            .original_payload_json(payload_json)
            .task_snapshot_updated_at(task.updated_at)
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Queued)
            .created_at(now)
            .build();
        insert_gatekeeper_event_row(&tx, &event)?;
        tx.commit()?;
        Ok(GatekeeperIngressOutcome::Queued {
            event_id,
            operator_question_id: None,
        })
    }

    /// Most recent budget-consuming CI-fix attempt whose pushed commit is
    /// `failing_head_sha` and has not yet been refunded.
    pub fn find_refundable_ci_attempt_for_head(
        &self,
        work_item_id: &str,
        failing_head_sha: &str,
    ) -> Result<Option<CiRemediation>> {
        if failing_head_sha.trim().is_empty() {
            return Ok(None);
        }
        let conn = self.connect()?;
        let candidate_id: Option<String> = conn
            .query_row(
                "SELECT c.id
                   FROM ci_remediations c
                  WHERE c.work_item_id = ?1
                    AND c.attempt_kind = 'fix'
                    AND c.consumes_budget = 1
                    AND c.head_sha_at_trigger != ?2
                    AND (
                        c.head_sha_after = ?2
                        OR EXISTS (
                            SELECT 1 FROM work_executions e
                             WHERE e.work_item_id = c.revision_task_id
                               AND e.pr_head_after = ?2
                        )
                    )
                  ORDER BY c.created_at DESC, c.id DESC
                  LIMIT 1",
                params![work_item_id, failing_head_sha],
                |row| row.get(0),
            )
            .optional()?;
        match candidate_id {
            Some(id) => query_ci_remediation(&conn, &id),
            None => Ok(None),
        }
    }

    pub fn has_granted_coordinator_extra_attempt(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        has_granted_extra_attempt_in_tx(&conn, work_item_id, pr_url)
    }

    pub fn unconsumed_coordinator_extra_attempt(
        &self,
        work_item_id: &str,
        pr_url: &str,
    ) -> Result<Option<CiCoordinatorExtraAttempt>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                        granted, focus, reason, consumed_attempt_id, created_at
                   FROM ci_coordinator_extra_attempts
                  WHERE work_item_id = ?1
                    AND pr_url = ?2
                    AND granted = 1
                    AND (consumed_attempt_id IS NULL OR EXISTS (
                        SELECT 1 FROM ci_remediations c WHERE c.id = consumed_attempt_id
                          AND c.revision_task_id IS NULL AND c.status IN ('pending', 'running')
                    ))",
                params![work_item_id, pr_url],
                map_extra_attempt,
            )
            .optional()?)
    }

    /// Grants whose remediation row is reserved but has no revision yet: the
    /// dispatch was interrupted between the two.
    pub fn list_reserved_coordinator_extra_attempts(&self) -> Result<Vec<CiCoordinatorExtraAttempt>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT g.id, g.product_id, g.work_item_id, g.pr_url, g.head_sha, g.gatekeeper_event_id,
                    g.granted, g.focus, g.reason, g.consumed_attempt_id, g.created_at
               FROM ci_coordinator_extra_attempts g
               JOIN ci_remediations c ON c.id = g.consumed_attempt_id
              WHERE g.granted = 1
                AND c.revision_task_id IS NULL
                AND c.status IN ('pending', 'running')",
        )?;
        collect_rows(stmt.query_map([], map_extra_attempt)?)
    }

    /// Atomically consume a coordinator-granted extra attempt and insert its
    /// `ci_remediations` row with a distinct `failure_check` discriminator so
    /// an unchanged head SHA does not collide with an earlier failed attempt.
    pub fn consume_coordinator_extra_attempt_and_insert_remediation(
        &self,
        grant_id: &str,
        input: CiRemediationInsertInput,
        queue_base_sha: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reserved: Option<String> = tx
            .query_row(
                "SELECT consumed_attempt_id FROM ci_coordinator_extra_attempts
              WHERE id = ?1 AND granted = 1",
                [grant_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(id) = reserved {
            let attempt = query_ci_remediation(&tx, &id)?
                .filter(|a| a.revision_task_id.is_none() && matches!(a.status.as_str(), "pending" | "running"));
            tx.commit()?;
            return Ok(attempt);
        }
        let eligible: bool = tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM ci_coordinator_extra_attempts
                  WHERE id = ?1 AND granted = 1 AND consumed_attempt_id IS NULL
             )",
            [grant_id],
            |row| row.get(0),
        )?;
        if !eligible {
            tx.commit()?;
            return Ok(None);
        }
        let Some(inserted) = crate::ci_remediation_insert::insert_ci_remediation_row(
            &tx,
            &input,
            queue_base_sha,
            crate::ci_remediation_insert::CiRemediationInsertKind::CoordinatorExtra,
        )?
        else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "UPDATE ci_coordinator_extra_attempts SET consumed_attempt_id = ?2
              WHERE id = ?1 AND consumed_attempt_id IS NULL",
            params![grant_id, inserted.id],
        )?;
        tx.commit()?;
        Ok(Some(inserted))
    }
}
