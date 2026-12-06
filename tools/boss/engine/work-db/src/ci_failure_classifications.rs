//! Durable ledger of pre-dispatch CI failure classifications (infrastructure vs
//! deterministic/indeterminate), Buildkite retry decisions, host + same-host
//! retry flags, and CI-fix attempt refunds.

use std::collections::HashMap;

use boss_protocol::CiFailureClassification;

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261206_0515_ci_failure_classifications";

/// Maximum recent classification rows attached per card on board / single-item
/// reads.
const MAX_ATTACHED_PER_ITEM: usize = 5;

/// Maximum recent classification rows included on `CiBudgetSnapshot`.
pub(crate) const MAX_BUDGET_SNAPSHOT_CLASSIFICATIONS: usize = 10;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_failure_classifications (
            id                  TEXT PRIMARY KEY,
            product_id          TEXT NOT NULL,
            work_item_id        TEXT NOT NULL,
            pr_url              TEXT NOT NULL,
            head_sha            TEXT NOT NULL,
            check_name          TEXT NOT NULL,
            build_id            TEXT,
            job_id              TEXT NOT NULL,
            host                TEXT,
            verdict             TEXT NOT NULL,
            decision            TEXT NOT NULL,
            matched_signature   TEXT,
            signal_label        TEXT,
            log_excerpt         TEXT,
            retry_job_id        TEXT,
            retry_source_job_id TEXT,
            prior_host          TEXT,
            same_host_retry     INTEGER NOT NULL DEFAULT 0,
            refunded_attempt_id TEXT,
            created_at          TEXT NOT NULL,
            UNIQUE (work_item_id, head_sha, job_id)
        );
        CREATE INDEX IF NOT EXISTS idx_ci_failure_classifications_work_item
            ON ci_failure_classifications (work_item_id, created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_ci_failure_classifications_job_id
            ON ci_failure_classifications (work_item_id, job_id);",
    )?;
    Ok(())
}

/// Input for recording one pre-dispatch CI failure classification.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CiFailureClassificationInsertInput {
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub check_name: String,
    pub build_id: Option<String>,
    pub job_id: String,
    pub host: Option<String>,
    pub verdict: String,
    pub decision: String,
    pub matched_signature: Option<String>,
    pub signal_label: Option<String>,
    pub log_excerpt: Option<String>,
    pub retry_job_id: Option<String>,
    pub retry_source_job_id: Option<String>,
    pub prior_host: Option<String>,
    #[builder(default)]
    pub same_host_retry: bool,
    pub refunded_attempt_id: Option<String>,
}

const SELECT_COLUMNS: &str = "id, work_item_id, pr_url, head_sha, check_name, build_id, job_id, host, \
    verdict, decision, matched_signature, signal_label, log_excerpt, retry_job_id, \
    retry_source_job_id, prior_host, same_host_retry, refunded_attempt_id, created_at";

fn map_row(row: &Row<'_>) -> rusqlite::Result<CiFailureClassification> {
    let mut item = CiFailureClassification {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        pr_url: row.get(2)?,
        head_sha: row.get(3)?,
        check_name: row.get(4)?,
        build_id: row.get(5)?,
        job_id: row.get(6)?,
        host: row.get(7)?,
        verdict: row.get(8)?,
        decision: row.get(9)?,
        matched_signature: row.get(10)?,
        signal_label: row.get(11)?,
        log_excerpt: row.get(12)?,
        retry_job_id: row.get(13)?,
        retry_source_job_id: row.get(14)?,
        prior_host: row.get(15)?,
        same_host_retry: row.get::<_, i64>(16)? != 0,
        refunded_attempt_id: row.get(17)?,
        display_summary: None,
        created_at: row.get(18)?,
    };
    item.display_summary = Some(item.format_summary());
    Ok(item)
}

pub(crate) fn list_for_work_item_in_conn(
    conn: &Connection,
    work_item_id: &str,
    limit: usize,
) -> Result<Vec<CiFailureClassification>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLUMNS}
           FROM ci_failure_classifications
          WHERE work_item_id = ?1
          ORDER BY created_at DESC, id DESC
          LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![work_item_id, limit as i64], map_row)?;
    collect_rows(rows)
}

/// Attach recorded CI failure classifications to cards on board and single-item
/// reads. Scopes each card to its current `pr_head_sha` when known so stale
/// classifications from an older head do not linger on a newer head.
pub(super) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let ids: Vec<&str> = tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    if ids.is_empty() {
        return;
    }
    let Ok(ids_json) = serde_json::to_string(&ids) else {
        return;
    };
    const SQL: &str = "SELECT c.id, c.work_item_id, c.pr_url, c.head_sha, c.check_name, c.build_id, c.job_id, c.host,
                c.verdict, c.decision, c.matched_signature, c.signal_label, c.log_excerpt, c.retry_job_id,
                c.retry_source_job_id, c.prior_host, c.same_host_retry, c.refunded_attempt_id, c.created_at
           FROM (SELECT DISTINCT value AS id FROM json_each(?1)) r
           CROSS JOIN tasks t ON t.id = r.id
           CROSS JOIN ci_failure_classifications c ON c.work_item_id = t.id
          WHERE (NULLIF(t.pr_head_sha, '') IS NULL OR c.head_sha = t.pr_head_sha)
          ORDER BY c.work_item_id, c.created_at DESC, c.id DESC";
    let result: Result<HashMap<String, Vec<CiFailureClassification>>> = (|| {
        let mut stmt = conn.prepare(SQL)?;
        let rows = stmt.query_map([&ids_json], map_row)?;
        let mut by_item: HashMap<String, Vec<CiFailureClassification>> = HashMap::new();
        for row in rows {
            let item = row?;
            let entry = by_item.entry(item.work_item_id.clone()).or_default();
            if entry.len() < MAX_ATTACHED_PER_ITEM {
                entry.push(item);
            }
        }
        Ok(by_item)
    })();
    match result {
        Ok(mut by_item) => {
            for task in tasks.iter_mut().chain(chores.iter_mut()) {
                if let Some(list) = by_item.remove(&task.id) {
                    task.ci_failure_classifications = list;
                }
            }
        }
        Err(err) => tracing::warn!(?err, "{caller}: failed to attach ci_failure_classifications; ignoring"),
    }
}

impl WorkDb {
    /// Persist one pre-dispatch CI failure classification decision. Idempotent
    /// on `(work_item_id, head_sha, job_id)`: a repeat insert returns the
    /// existing row without overwriting it.
    pub fn record_ci_failure_classification(
        &self,
        input: CiFailureClassificationInsertInput,
    ) -> Result<CiFailureClassification> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = next_id("cfc");
        let now = now_string();
        tx.execute(
            "INSERT OR IGNORE INTO ci_failure_classifications
                (id, product_id, work_item_id, pr_url, head_sha, check_name,
                 build_id, job_id, host, verdict, decision, matched_signature,
                 signal_label, log_excerpt, retry_job_id, retry_source_job_id,
                 prior_host, same_host_retry, refunded_attempt_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                id,
                input.product_id,
                input.work_item_id,
                input.pr_url,
                input.head_sha,
                input.check_name,
                input.build_id,
                input.job_id,
                input.host,
                input.verdict,
                input.decision,
                input.matched_signature,
                input.signal_label,
                input.log_excerpt,
                input.retry_job_id,
                input.retry_source_job_id,
                input.prior_host,
                i64::from(input.same_host_retry),
                input.refunded_attempt_id,
                now,
            ],
        )?;
        let stored = tx.query_row(
            &format!(
                "SELECT {SELECT_COLUMNS}
                   FROM ci_failure_classifications
                  WHERE work_item_id = ?1 AND head_sha = ?2 AND job_id = ?3"
            ),
            params![input.work_item_id, input.head_sha, input.job_id],
            map_row,
        )?;
        tx.commit()?;
        Ok(stored)
    }

    /// Look up an already-recorded classification for `(work_item_id, head_sha, job_id)`.
    pub fn find_ci_failure_classification_by_job(
        &self,
        work_item_id: &str,
        head_sha: &str,
        job_id: &str,
    ) -> Result<Option<CiFailureClassification>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {SELECT_COLUMNS}
                       FROM ci_failure_classifications
                      WHERE work_item_id = ?1 AND head_sha = ?2 AND job_id = ?3"
                ),
                params![work_item_id, head_sha, job_id],
                map_row,
            )
            .optional()?)
    }

    /// Find the prior automatic infrastructure retry record that `job_id` is a
    /// retry of (matched by Buildkite `source_job_id`, stored `retry_job_id`,
    /// or same `(work_item_id, head_sha, build_id, check_name)` with a
    /// different job id).
    pub fn find_prior_infra_retry(
        &self,
        work_item_id: &str,
        head_sha: &str,
        job_id: &str,
        source_job_id: Option<&str>,
        build_id: Option<&str>,
        check_name: &str,
    ) -> Result<Option<CiFailureClassification>> {
        let conn = self.connect()?;
        if let Some(source_id) = source_job_id.filter(|s| !s.is_empty())
            && let Some(row) = conn
                .query_row(
                    &format!(
                        "SELECT {SELECT_COLUMNS}
                           FROM ci_failure_classifications
                          WHERE work_item_id = ?1
                            AND job_id = ?2
                            AND decision IN ('retried', 'retried_and_refunded')
                          ORDER BY created_at DESC, id DESC
                          LIMIT 1"
                    ),
                    params![work_item_id, source_id],
                    map_row,
                )
                .optional()?
        {
            return Ok(Some(row));
        }
        if let Some(row) = conn
            .query_row(
                &format!(
                    "SELECT {SELECT_COLUMNS}
                       FROM ci_failure_classifications
                      WHERE work_item_id = ?1
                        AND retry_job_id = ?2
                        AND decision IN ('retried', 'retried_and_refunded')
                      ORDER BY created_at DESC, id DESC
                      LIMIT 1"
                ),
                params![work_item_id, job_id],
                map_row,
            )
            .optional()?
        {
            return Ok(Some(row));
        }
        if let Some(bid) = build_id.filter(|s| !s.is_empty()) {
            return Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SELECT_COLUMNS}
                           FROM ci_failure_classifications
                          WHERE work_item_id = ?1
                            AND head_sha = ?2
                            AND build_id = ?3
                            AND check_name = ?4
                            AND job_id != ?5
                            AND decision IN ('retried', 'retried_and_refunded')
                          ORDER BY created_at DESC, id DESC
                          LIMIT 1"
                    ),
                    params![work_item_id, head_sha, bid, check_name, job_id],
                    map_row,
                )
                .optional()?);
        }
        Ok(None)
    }

    /// List recorded CI failure classifications for `work_item_id`, freshest first.
    pub fn list_ci_failure_classifications_for_work_item(
        &self,
        work_item_id: &str,
        limit: usize,
    ) -> Result<Vec<CiFailureClassification>> {
        let conn = self.connect()?;
        list_for_work_item_in_conn(&conn, work_item_id, limit)
    }

    /// Refund the most recent budget-consuming CI-fix attempt whose follow-up
    /// build on `failing_head_sha` failed purely due to infrastructure.
    ///
    /// Atomically flips that `ci_remediations` row's `consumes_budget` to `0`
    /// and decrements `tasks.ci_attempts_used` by 1 (clamped at 0). Idempotent:
    /// a second call for the same head returns `Ok(None)` without decrementing
    /// again.
    pub fn refund_ci_attempt_for_infra_failure(
        &self,
        work_item_id: &str,
        failing_head_sha: &str,
    ) -> Result<Option<String>> {
        if failing_head_sha.trim().is_empty() {
            return Ok(None);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidate_id: Option<String> = tx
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
        let Some(attempt_id) = candidate_id else {
            tx.commit()?;
            return Ok(None);
        };
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET consumes_budget = 0,
                    failure_reason  = COALESCE(failure_reason, 'infra_failure_refunded')
              WHERE id = ?1
                AND consumes_budget = 1",
            params![attempt_id],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        tx.execute(
            "UPDATE tasks
                SET ci_attempts_used = CASE
                        WHEN ci_attempts_used > 0 THEN ci_attempts_used - 1
                        ELSE 0
                    END
              WHERE id = ?1
                AND deleted_at IS NULL",
            params![work_item_id],
        )?;
        tx.commit()?;
        Ok(Some(attempt_id))
    }
}
