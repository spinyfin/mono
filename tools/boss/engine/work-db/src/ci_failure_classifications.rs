//! Durable ledger of pre-dispatch CI failure classifications (infrastructure vs
//! deterministic/indeterminate), Buildkite retry decisions, host + same-host
//! retry flags, and CI-fix attempt refunds.

use std::collections::HashMap;

use boss_protocol::{CiFailureClassification, CiOperationalNotice};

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
            retry_host          TEXT,
            retry_requested     INTEGER NOT NULL DEFAULT 0,
            same_host_retry     INTEGER NOT NULL DEFAULT 0,
            refunded_attempt_id TEXT,
            provider_url        TEXT,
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
    pub retry_host: Option<String>,
    #[builder(default)]
    pub retry_requested: bool,
    #[builder(default)]
    pub same_host_retry: bool,
    pub refunded_attempt_id: Option<String>,
    /// Buildkite (or other provider) job/build URL used to re-read the retry
    /// job's assigned host during later in-progress or green polls.
    pub provider_url: Option<String>,
}

/// Patch for reconciling a reserved or completed automatic retry.
#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct CiFailureClassificationPatch {
    pub decision: Option<String>,
    pub retry_job_id: Option<String>,
    pub host: Option<String>,
    pub prior_host: Option<String>,
    pub retry_host: Option<String>,
    pub same_host_retry: Option<bool>,
    pub refunded_attempt_id: Option<String>,
}

const SELECT_COLUMNS: &str = "id, work_item_id, pr_url, head_sha, check_name, build_id, job_id, host, \
    verdict, decision, matched_signature, signal_label, log_excerpt, retry_job_id, \
    retry_source_job_id, prior_host, retry_host, same_host_retry, refunded_attempt_id, created_at";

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
        retry_host: row.get(16)?,
        same_host_retry: row.get::<_, i64>(17)? != 0,
        refunded_attempt_id: row.get(18)?,
        display_summary: None,
        created_at: row.get(19)?,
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
                c.retry_source_job_id, c.prior_host, c.retry_host, c.same_host_retry, c.refunded_attempt_id, c.created_at,
                t.ci_required_detail, t.ci_required_state, t.status, t.deleted_at, t.pr_url, t.pr_head_sha,
                CASE WHEN EXISTS (
                    SELECT 1 FROM ci_failure_classifications successor
                     WHERE successor.work_item_id = c.work_item_id
                       AND successor.head_sha = c.head_sha
                       AND successor.job_id != c.job_id
                       AND (successor.job_id = c.retry_job_id
                            OR successor.retry_source_job_id = c.job_id)
                ) THEN 1 ELSE 0 END
           FROM (SELECT DISTINCT value AS id FROM json_each(?1)) r
           CROSS JOIN tasks t ON t.id = r.id
           CROSS JOIN ci_failure_classifications c ON c.work_item_id = t.id
          WHERE (NULLIF(t.pr_head_sha, '') IS NULL
                 OR c.head_sha = t.pr_head_sha
                 OR c.decision IN ('extra_attempt_granted', 'attempt_refunded'))
          ORDER BY c.work_item_id, c.created_at DESC, c.id DESC";
    let result: Result<(
        HashMap<String, Vec<CiFailureClassification>>,
        HashMap<String, Vec<CiFailureClassification>>,
    )> = (|| {
        let mut stmt = conn.prepare(SQL)?;
        let rows = stmt.query_map([&ids_json], |row| {
            let item = map_row(row)?;
            let ci_detail: Option<String> = row.get(20)?;
            let ci_state: Option<String> = row.get(21)?;
            let task_status: String = row.get(22)?;
            let task_deleted_at: Option<String> = row.get(23)?;
            let task_pr_url: Option<String> = row.get(24)?;
            let task_pr_head_sha: Option<String> = row.get(25)?;
            let has_successor = row.get::<_, i64>(26)? != 0;
            Ok((
                item,
                ci_detail,
                ci_state,
                task_status,
                task_deleted_at,
                task_pr_url,
                task_pr_head_sha,
                has_successor,
            ))
        })?;
        let mut by_item: HashMap<String, Vec<CiFailureClassification>> = HashMap::new();
        let mut active_by_item: HashMap<String, Vec<CiFailureClassification>> = HashMap::new();
        for row in rows {
            let (item, ci_detail, ci_state, task_status, task_deleted_at, task_pr_url, task_pr_head_sha, has_successor) =
                row?;
            if is_active_ci_infra(
                &item,
                ci_detail.as_deref(),
                ci_state.as_deref(),
                &task_status,
                task_deleted_at.as_deref(),
                task_pr_url.as_deref(),
                task_pr_head_sha.as_deref(),
                has_successor,
            ) {
                active_by_item
                    .entry(item.work_item_id.clone())
                    .or_default()
                    .push(item.clone());
            }
            let entry = by_item.entry(item.work_item_id.clone()).or_default();
            if entry.len() < MAX_ATTACHED_PER_ITEM {
                entry.push(item);
            }
        }
        Ok((by_item, active_by_item))
    })();
    match result {
        Ok((mut by_item, mut active_by_item)) => {
            for task in tasks.iter_mut().chain(chores.iter_mut()) {
                task.ci_failure_classifications = by_item.remove(&task.id).unwrap_or_default();
                // Same active-condition predicate as the fleet condition, so
                // closing a PR, advancing its head, turning required checks
                // green, or removing the check clears the card in this same
                // projection without an extra query.
                task.ci_operational_notice = active_by_item
                    .remove(&task.id)
                    .and_then(|rows| CiOperationalNotice::from_active_classifications(&rows));
            }
        }
        Err(err) => tracing::warn!(?err, "{caller}: failed to attach ci_failure_classifications; ignoring"),
    }
}

pub(crate) fn insert_classification_in_tx(
    tx: &Connection,
    input: CiFailureClassificationInsertInput,
) -> Result<CiFailureClassification> {
    let id = next_id("cfc");
    let now = now_string();
    let retry_requested = input.retry_requested
        || matches!(
            input.decision.as_str(),
            "pending_retry" | "retried" | "retried_and_refunded"
        );
    tx.execute(
        "INSERT OR IGNORE INTO ci_failure_classifications
            (id, product_id, work_item_id, pr_url, head_sha, check_name,
             build_id, job_id, host, verdict, decision, matched_signature,
             signal_label, log_excerpt, retry_job_id, retry_source_job_id,
             prior_host, retry_host, retry_requested, same_host_retry,
             refunded_attempt_id, provider_url, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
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
            input.retry_host,
            i64::from(retry_requested),
            i64::from(input.same_host_retry),
            input.refunded_attempt_id,
            input.provider_url,
            now,
        ],
    )?;
    Ok(tx.query_row(
        &format!(
            "SELECT {SELECT_COLUMNS}
               FROM ci_failure_classifications
              WHERE work_item_id = ?1 AND head_sha = ?2 AND job_id = ?3"
        ),
        params![input.work_item_id, input.head_sha, input.job_id],
        map_row,
    )?)
}

pub(crate) fn refund_ci_attempt_by_id_in_tx(
    tx: &Connection,
    work_item_id: &str,
    attempt_id: &str,
    reason: &str,
    exclusion: CiRepairExclusion,
) -> Result<bool> {
    let rows = tx.execute(
        "UPDATE ci_remediations
            SET consumes_budget = 0,
                failure_reason  = COALESCE(failure_reason, ?2)
          WHERE id = ?1
            AND work_item_id = ?3
            AND consumes_budget = 1",
        params![attempt_id, reason, work_item_id],
    )?;
    if rows == 0 {
        return Ok(false);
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
    if let Some(attempt) = query_ci_remediation(tx, attempt_id)? {
        ci_repair_outcomes::mark_exclusion_in_tx(tx, attempt_id, exclusion, &attempt)?;
    }
    Ok(true)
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
        let stored = insert_classification_in_tx(&tx, input)?;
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
    /// retry of, matched strictly by job lineage: Buildkite `source_job_id`
    /// equals the prior row's `job_id`, or the prior row's `retry_job_id`
    /// equals the current job. Sibling jobs that share a build and check
    /// name are not treated as the same retry.
    ///
    /// Includes any row with `retry_requested = 1` (even if a retry timeout or
    /// error later rewrote `decision` to `fallback_retry_failed`), so an
    /// ambiguous provider outcome cannot allow a second automatic retry along
    /// the same lineage.
    pub fn find_prior_infra_retry(
        &self,
        work_item_id: &str,
        job_id: &str,
        source_job_id: Option<&str>,
    ) -> Result<Option<CiFailureClassification>> {
        let conn = self.connect()?;
        const RETRY_MATCH: &str =
            "(decision IN ('pending_retry', 'retried', 'retried_and_refunded') OR retry_requested = 1)";
        if let Some(source_id) = source_job_id.filter(|s| !s.is_empty())
            && let Some(row) = conn
                .query_row(
                    &format!(
                        "SELECT {SELECT_COLUMNS}
                           FROM ci_failure_classifications
                          WHERE work_item_id = ?1
                            AND job_id = ?2
                            AND {RETRY_MATCH}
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
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {SELECT_COLUMNS}
                       FROM ci_failure_classifications
                      WHERE work_item_id = ?1
                        AND retry_job_id = ?2
                        AND {RETRY_MATCH}
                      ORDER BY created_at DESC, id DESC
                      LIMIT 1"
                ),
                params![work_item_id, job_id],
                map_row,
            )
            .optional()?)
    }

    /// Reconcile a reserved or completed automatic-retry row in place.
    pub fn update_ci_failure_classification(
        &self,
        work_item_id: &str,
        head_sha: &str,
        job_id: &str,
        patch: CiFailureClassificationPatch,
    ) -> Result<Option<CiFailureClassification>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE ci_failure_classifications
                SET decision = COALESCE(?4, decision),
                    retry_job_id = COALESCE(?5, retry_job_id),
                    host = COALESCE(?6, host),
                    prior_host = COALESCE(?7, prior_host),
                    retry_host = COALESCE(?8, retry_host),
                    same_host_retry = COALESCE(?9, same_host_retry),
                    refunded_attempt_id = COALESCE(?10, refunded_attempt_id)
              WHERE work_item_id = ?1 AND head_sha = ?2 AND job_id = ?3",
            params![
                work_item_id,
                head_sha,
                job_id,
                patch.decision,
                patch.retry_job_id,
                patch.host,
                patch.prior_host,
                patch.retry_host,
                patch.same_host_retry.map(i64::from),
                patch.refunded_attempt_id,
            ],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let stored = tx.query_row(
            &format!(
                "SELECT {SELECT_COLUMNS}
                   FROM ci_failure_classifications
                  WHERE work_item_id = ?1 AND head_sha = ?2 AND job_id = ?3"
            ),
            params![work_item_id, head_sha, job_id],
            map_row,
        )?;
        tx.commit()?;
        Ok(Some(stored))
    }

    /// Outstanding automatic-retry rows for `(work_item_id, head_sha)` whose
    /// retry job's assigned host has not yet been observed (`retry_host IS
    /// NULL`), with the provider URL recorded at reservation time (for host
    /// reconciliation on in-progress and green polls).
    pub fn list_outstanding_infra_retries(
        &self,
        work_item_id: &str,
        head_sha: &str,
    ) -> Result<Vec<(CiFailureClassification, Option<String>)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {SELECT_COLUMNS}, provider_url
               FROM ci_failure_classifications
              WHERE work_item_id = ?1
                AND head_sha = ?2
                AND decision IN ('pending_retry', 'retried', 'retried_and_refunded')
                AND retry_host IS NULL
              ORDER BY created_at DESC, id DESC"
        ))?;
        let rows = stmt.query_map(params![work_item_id, head_sha], |row| {
            let item = map_row(row)?;
            let url: Option<String> = row.get(20)?;
            Ok((item, url))
        })?;
        collect_rows(rows)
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

    /// Active infrastructure CI failure classifications across currently open PRs.
    ///
    /// Seeks live open-PR tasks via `tasks_open_pr_idx` and probes
    /// `ci_failure_classifications` via `idx_ci_failure_classifications_work_item`.
    /// Expires a classification as soon as the owning task closes (`done` /
    /// `archived` / deleted / unbound PR), `pr_head_sha` advances past
    /// `c.head_sha`, `ci_required_state` reaches `'success'`, or
    /// `ci_required_detail` lists active checks that no longer include `c.check_name`.
    pub fn list_active_ci_infra_classifications(&self) -> Result<Vec<CiFailureClassification>> {
        let conn = self.connect()?;
        active_ci_infra_in_conn(&conn)
    }

    /// Recent classifications recorded for `check_name` across other PRs in the
    /// same product, freshest first.
    pub fn list_recent_product_ci_classifications(
        &self,
        product_id: &str,
        check_name: &str,
        exclude_work_item_id: &str,
        limit: usize,
    ) -> Result<Vec<CiFailureClassification>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {SELECT_COLUMNS}
               FROM ci_failure_classifications
              WHERE product_id = ?1
                AND check_name = ?2
                AND work_item_id != ?3
              ORDER BY created_at DESC, id DESC
              LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![product_id, check_name, exclude_work_item_id, limit as i64],
            map_row,
        )?;
        collect_rows(rows)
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
        self.refund_ci_attempt_for_infra_failure_inner(work_item_id, failing_head_sha, None)
    }

    /// Share the one-per-PR coordinator refund allowance with fair-test verdicts.
    pub fn refund_ci_attempt_for_coordinator_infra_failure(
        &self,
        classification: CiFailureClassificationInsertInput,
    ) -> Result<Option<String>> {
        self.refund_ci_attempt_for_infra_failure_inner(
            &classification.work_item_id,
            &classification.head_sha,
            Some(&classification),
        )
    }

    fn refund_ci_attempt_for_infra_failure_inner(
        &self,
        work_item_id: &str,
        failing_head_sha: &str,
        coordinator: Option<&CiFailureClassificationInsertInput>,
    ) -> Result<Option<String>> {
        if failing_head_sha.trim().is_empty() {
            return Ok(None);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(classification) = coordinator
            && coordinator_refund_used_in_tx(&tx, work_item_id, &classification.pr_url)?
        {
            return Ok(None);
        }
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
        if !refund_ci_attempt_by_id_in_tx(
            &tx,
            work_item_id,
            &attempt_id,
            if coordinator.is_some() {
                "coordinator_infra_refunded"
            } else {
                "infra_failure_refunded"
            },
            if coordinator.is_some() {
                CiRepairExclusion::CoordinatorFairTestRefund
            } else {
                CiRepairExclusion::InfraRefund
            },
        )? {
            tx.commit()?;
            return Ok(None);
        }
        if let Some(classification) = coordinator {
            let mut classification = classification.clone();
            classification.refunded_attempt_id = Some(attempt_id.clone());
            insert_classification_in_tx(&tx, classification)?;
        }
        tx.commit()?;
        Ok(Some(attempt_id))
    }

    /// Upsert a background-coordinator CI job retry into `ci_failure_classifications`
    /// so the PR card, merge popover, and `ci_infra_triage` reflect the fresh retry.
    pub fn upsert_bg_coordinator_ci_retry_classification(
        &self,
        input: CiFailureClassificationInsertInput,
    ) -> Result<CiFailureClassification> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = next_id("cfc");
        let now = now_string();
        tx.execute(
            "INSERT INTO ci_failure_classifications
                (id, product_id, work_item_id, pr_url, head_sha, check_name,
                 build_id, job_id, host, verdict, decision, matched_signature,
                 signal_label, log_excerpt, retry_job_id, retry_source_job_id,
                 prior_host, retry_host, retry_requested, same_host_retry,
                 refunded_attempt_id, provider_url, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 1, ?19, ?20, ?21, ?22)
             ON CONFLICT(work_item_id, head_sha, job_id) DO UPDATE SET
                 check_name        = excluded.check_name,
                 build_id          = COALESCE(excluded.build_id, ci_failure_classifications.build_id),
                 host              = COALESCE(excluded.host, ci_failure_classifications.host),
                 verdict           = excluded.verdict,
                 decision          = excluded.decision,
                 matched_signature = COALESCE(excluded.matched_signature, ci_failure_classifications.matched_signature),
                 signal_label      = COALESCE(excluded.signal_label, ci_failure_classifications.signal_label),
                 log_excerpt       = COALESCE(excluded.log_excerpt, ci_failure_classifications.log_excerpt),
                 retry_job_id      = COALESCE(excluded.retry_job_id, ci_failure_classifications.retry_job_id),
                 retry_requested   = 1,
                 provider_url      = COALESCE(excluded.provider_url, ci_failure_classifications.provider_url),
                 created_at        = excluded.created_at",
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
                input.retry_host,
                i64::from(input.same_host_retry),
                input.refunded_attempt_id,
                input.provider_url,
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

    /// Stored `(check_name, job_id, provider_url)` targets from `ci_failure_classifications`
    /// for `work_item_id` (optionally scoped to `head_sha`) when no `ci_remediations` row
    /// exists yet and sibling checks are in flight.
    pub fn stored_classification_failures_for_head(
        &self,
        work_item_id: &str,
        head_sha: Option<&str>,
    ) -> Result<Vec<(String, String, String)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT check_name, job_id, provider_url
               FROM ci_failure_classifications
              WHERE work_item_id = ?1
                AND (?2 IS NULL OR head_sha = ?2)
                AND provider_url IS NOT NULL
                AND TRIM(provider_url) != ''
              ORDER BY created_at DESC, id DESC
              LIMIT 10",
        )?;
        let rows = stmt.query_map(params![work_item_id, head_sha], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        collect_rows(rows)
    }
}

pub(crate) fn coordinator_refund_used_in_tx(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    pr_url: &str,
) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM ci_failure_classifications
          WHERE work_item_id = ?1 AND pr_url = ?2
            AND decision IN ('attempt_refunded', 'retried_and_refunded') AND matched_signature = ?3)",
        params![work_item_id, pr_url, boss_protocol::BG_COORDINATOR_CI_SIGNATURE],
        |row| row.get(0),
    )?)
}

fn check_still_present_in_detail(check_name: &str, ci_detail: Option<&str>) -> bool {
    let names = crate::unscheduled_wait::ci_check_names(ci_detail);
    names.is_empty() || names.iter().any(|name| name == check_name)
}

/// The active-condition predicate shared with
/// [`active_ci_infra_in_conn`], evaluated on columns already read by the
/// classification attach query. Keeping it here avoids a second query on
/// every board/item projection.
fn is_active_ci_infra(
    item: &CiFailureClassification,
    ci_detail: Option<&str>,
    ci_state: Option<&str>,
    task_status: &str,
    task_deleted_at: Option<&str>,
    task_pr_url: Option<&str>,
    task_pr_head_sha: Option<&str>,
    has_successor: bool,
) -> bool {
    !matches!(task_status, "done" | "archived")
        && task_deleted_at.is_none()
        && task_pr_url.is_some_and(|url| !url.is_empty())
        && item.verdict == "infra"
        && !has_successor
        && task_pr_head_sha.is_none_or(|head| head.is_empty() || item.head_sha == head)
        && ci_state != Some("success")
        && check_still_present_in_detail(&item.check_name, ci_detail)
}

/// Query active infrastructure classifications for the fleet condition.
fn active_ci_infra_in_conn(conn: &Connection) -> Result<Vec<CiFailureClassification>> {
    let mut stmt = conn.prepare(
        "SELECT c.id, c.work_item_id, c.pr_url, c.head_sha, c.check_name, c.build_id, c.job_id, c.host,
                c.verdict, c.decision, c.matched_signature, c.signal_label, c.log_excerpt, c.retry_job_id,
                c.retry_source_job_id, c.prior_host, c.retry_host, c.same_host_retry, c.refunded_attempt_id,
                c.created_at, t.ci_required_detail
           FROM tasks t INDEXED BY tasks_open_pr_idx
           CROSS JOIN ci_failure_classifications c
             ON c.work_item_id = t.id
          WHERE t.status NOT IN ('done', 'archived')
            AND t.deleted_at IS NULL
            AND t.pr_url IS NOT NULL AND t.pr_url != ''
            AND c.verdict = 'infra'
            AND NOT EXISTS (
                SELECT 1 FROM ci_failure_classifications successor
                 WHERE successor.work_item_id = c.work_item_id
                   AND successor.head_sha = c.head_sha
                   AND successor.job_id != c.job_id
                   AND (successor.job_id = c.retry_job_id
                        OR successor.retry_source_job_id = c.job_id)
            )
            AND (NULLIF(t.pr_head_sha, '') IS NULL OR c.head_sha = t.pr_head_sha)
            AND COALESCE(t.ci_required_state, '') != 'success'
          ORDER BY c.created_at DESC, c.id DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        let item = map_row(row)?;
        let ci_detail: Option<String> = row.get(20)?;
        Ok((item, ci_detail))
    })?;
    let mut active = Vec::new();
    for row in rows {
        let (item, ci_detail) = row?;
        if check_still_present_in_detail(&item.check_name, ci_detail.as_deref()) {
            active.push(item);
        }
    }
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    fn seed_row(
        db: &WorkDb,
        work_item_id: &str,
        product_id: &str,
        job_id: &str,
        decision: &str,
        retry_job_id: Option<&str>,
    ) {
        db.record_ci_failure_classification(
            CiFailureClassificationInsertInput::builder()
                .product_id(product_id)
                .work_item_id(work_item_id)
                .pr_url("https://github.com/spinyfin/mono/pull/1")
                .head_sha("sha")
                .check_name("buildkite/mono/bazel-build-test")
                .build_id("99")
                .job_id(job_id)
                .verdict("infra")
                .decision(decision)
                .maybe_retry_job_id(retry_job_id.map(str::to_owned))
                .build(),
        )
        .unwrap();
    }

    #[test]
    fn prior_infra_retry_matches_job_lineage_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let product = create_test_product_with_repo(&db, "mono", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "PR chore");
        seed_row(&db, &chore.id, &product.id, "job-a", "retried", Some("job-a-retry"));
        seed_row(&db, &chore.id, &product.id, "job-b", "retried", Some("job-b-retry"));

        let via_source = db
            .find_prior_infra_retry(&chore.id, "job-a-retry", Some("job-a"))
            .unwrap()
            .expect("source_job_id lineage");
        assert_eq!(via_source.job_id, "job-a");

        let via_retry_id = db
            .find_prior_infra_retry(&chore.id, "job-b-retry", None)
            .unwrap()
            .expect("retry_job_id lineage");
        assert_eq!(via_retry_id.job_id, "job-b");

        let sibling = db.find_prior_infra_retry(&chore.id, "job-c", None).unwrap();
        assert!(
            sibling.is_none(),
            "sharing a build and check name must not count as a prior retry"
        );

        // An ambiguous timeout that rewrote pending_retry -> fallback_retry_failed
        // still retains retry_requested = 1 and counts against the lineage limit.
        seed_row(&db, &chore.id, &product.id, "job-timeout", "pending_retry", None);
        db.update_ci_failure_classification(
            &chore.id,
            "sha",
            "job-timeout",
            CiFailureClassificationPatch {
                decision: Some("fallback_retry_failed".into()),
                ..CiFailureClassificationPatch::default()
            },
        )
        .unwrap();
        let via_timeout = db
            .find_prior_infra_retry(&chore.id, "job-timeout-child", Some("job-timeout"))
            .unwrap()
            .expect("timed-out retry reservation must still count in lineage");
        assert_eq!(via_timeout.job_id, "job-timeout");
    }

    #[test]
    fn update_classification_reconciles_retry_host_and_clears_outstanding_queue() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let product = create_test_product_with_repo(&db, "mono", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "PR chore");
        seed_row(&db, &chore.id, &product.id, "job-1", "retried", Some("job-2"));
        seed_row(&db, &chore.id, &product.id, "job-3", "retried", Some("job-4"));
        assert_eq!(db.list_outstanding_infra_retries(&chore.id, "sha").unwrap().len(), 2);

        let same_host = db
            .update_ci_failure_classification(
                &chore.id,
                "sha",
                "job-1",
                CiFailureClassificationPatch {
                    same_host_retry: Some(true),
                    host: Some("rascal".into()),
                    retry_host: Some("rascal".into()),
                    ..CiFailureClassificationPatch::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(same_host.same_host_retry);
        assert_eq!(same_host.host.as_deref(), Some("rascal"));
        assert_eq!(same_host.retry_host.as_deref(), Some("rascal"));

        let diff_host = db
            .update_ci_failure_classification(
                &chore.id,
                "sha",
                "job-3",
                CiFailureClassificationPatch {
                    same_host_retry: Some(false),
                    host: Some("rascal".into()),
                    retry_host: Some("empiricist".into()),
                    ..CiFailureClassificationPatch::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(!diff_host.same_host_retry);
        assert_eq!(diff_host.retry_host.as_deref(), Some("empiricist"));

        // Once retry_host is persisted (same or different host), neither row is outstanding.
        let outstanding = db.list_outstanding_infra_retries(&chore.id, "sha").unwrap();
        assert!(outstanding.is_empty());
    }

    #[test]
    fn active_infra_expires_only_for_its_classified_retry_lineage() {
        for verdict in ["deterministic", "indeterminate", "infra"] {
            for link_by_source in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
                let product = create_test_product_with_repo(&db, "mono", Some("git@github.com:spinyfin/mono.git"));
                let chore = create_test_chore_manual(&db, product.id.clone(), "Open PR");
                db.connect().unwrap().execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/1', pr_head_sha = 'sha', ci_required_state = 'fail' WHERE id = ?1",
                    params![chore.id],
                ).unwrap();
                seed_row(
                    &db,
                    &chore.id,
                    &product.id,
                    "original",
                    "retried",
                    (!link_by_source).then_some("retry"),
                );
                seed_row(&db, &chore.id, &product.id, "sibling", "retried", None);
                assert_eq!(db.list_active_ci_infra_classifications().unwrap().len(), 2);
                db.record_ci_failure_classification(
                    CiFailureClassificationInsertInput::builder()
                        .product_id(&product.id)
                        .work_item_id(&chore.id)
                        .pr_url("https://github.com/spinyfin/mono/pull/1")
                        .head_sha("sha")
                        .check_name("buildkite/mono/bazel-build-test")
                        .job_id("retry")
                        .verdict(verdict)
                        .decision("fallback_retry_limit")
                        .maybe_retry_source_job_id(link_by_source.then_some("original"))
                        .build(),
                )
                .unwrap();
                let active = db.list_active_ci_infra_classifications().unwrap();
                assert!(active.iter().any(|row| row.job_id == "sibling"));
                assert!(!active.iter().any(|row| row.job_id == "original"));
                assert_eq!(active.len(), if verdict == "infra" { 2 } else { 1 });
            }
        }
    }

    #[test]
    fn active_ci_infra_classifications_appear_and_expire_on_green_head_or_close() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let product = create_test_product_with_repo(&db, "mono", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "Open PR chore");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'sha1', ci_required_state = 'fail' WHERE id = ?1",
                params![chore.id, "https://github.com/spinyfin/mono/pull/4310"],
            )
            .unwrap();
        }
        // Deterministic rows never appear as active infra conditions.
        db.record_ci_failure_classification(
            CiFailureClassificationInsertInput::builder()
                .product_id(&product.id)
                .work_item_id(&chore.id)
                .pr_url("https://github.com/spinyfin/mono/pull/4310")
                .head_sha("sha1")
                .check_name("buildkite/mono/lint")
                .job_id("job-det")
                .verdict("deterministic")
                .decision("dispatch_fix")
                .build(),
        )
        .unwrap();
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());

        // Infra row appears immediately.
        db.record_ci_failure_classification(
            CiFailureClassificationInsertInput::builder()
                .product_id(&product.id)
                .work_item_id(&chore.id)
                .pr_url("https://github.com/spinyfin/mono/pull/4310")
                .head_sha("sha1")
                .check_name("buildkite/mono/bazel-build-test")
                .job_id("job-infra")
                .host("rascal")
                .verdict("infra")
                .decision("retried")
                .matched_signature("disk_full")
                .signal_label("disk full")
                .log_excerpt("java.io.IOException: No space left on device")
                .build(),
        )
        .unwrap();
        let active = db.list_active_ci_infra_classifications().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].job_id, "job-infra");

        // When ci_required_detail lists only another failing check, the cleared check expires.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET ci_required_detail = ?2 WHERE id = ?1",
                params![chore.id, r#"[{"name":"buildkite/mono/lint","conclusion":"FAILURE"}]"#],
            )
            .unwrap();
        }
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());

        // Restoring the failing check in ci_required_detail makes it active again; green CI clears it.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET ci_required_detail = ?2 WHERE id = ?1",
                params![
                    chore.id,
                    r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE"}]"#
                ],
            )
            .unwrap();
        }
        assert_eq!(db.list_active_ci_infra_classifications().unwrap().len(), 1);
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET ci_required_state = 'success', ci_required_detail = NULL WHERE id = ?1",
                params![chore.id],
            )
            .unwrap();
        }
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());

        // Advancing pr_head_sha expires older-head classifications even if the new head is failing.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET pr_head_sha = 'sha2', ci_required_state = 'fail' WHERE id = ?1",
                params![chore.id],
            )
            .unwrap();
        }
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());

        // Closing the task (`done`) also expires classifications on that head.
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET pr_head_sha = 'sha1', status = 'done' WHERE id = ?1",
                params![chore.id],
            )
            .unwrap();
        }
        assert!(db.list_active_ci_infra_classifications().unwrap().is_empty());
    }

    #[test]
    fn card_operational_notice_clears_with_the_same_active_condition_predicate() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let product = create_test_product_with_repo(&db, "mono", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "Open PR chore");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4310', pr_head_sha = 'sha1', ci_required_state = 'fail', ci_required_detail = ?2 WHERE id = ?1",
                params![chore.id, r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE"}]"#],
            )
            .unwrap();
        }
        db.record_ci_failure_classification(
            CiFailureClassificationInsertInput::builder()
                .product_id(&product.id)
                .work_item_id(&chore.id)
                .pr_url("https://github.com/spinyfin/mono/pull/4310")
                .head_sha("sha1")
                .check_name("buildkite/mono/bazel-build-test")
                .job_id("job-infra")
                .host("rascal")
                .verdict("infra")
                .decision("retried")
                .matched_signature("disk_full")
                .signal_label("disk full")
                .build(),
        )
        .unwrap();

        let conn = db.connect().unwrap();
        let mut task = chore.clone();
        attach(&conn, std::slice::from_mut(&mut task), &mut [], "test");
        let notice = task.ci_operational_notice.as_ref().expect("active card notice");
        assert!(notice.summary.contains("host:rascal"));
        assert!(notice.summary.contains("buildkite/mono/bazel-build-test"));
        assert_eq!(notice.handling, "No action needed — retrying");
        assert!(!notice.owner_action_required);

        // The engine's active-condition predicate owns clearing: once the
        // classified check disappears from required detail, the card notice
        // clears even if the historical classification row remains attached.
        conn.execute(
            "UPDATE tasks SET ci_required_detail = ?2 WHERE id = ?1",
            params![chore.id, r#"[{"name":"buildkite/mono/lint","conclusion":"FAILURE"}]"#],
        )
        .unwrap();
        attach(&conn, std::slice::from_mut(&mut task), &mut [], "test");
        assert!(task.ci_operational_notice.is_none());

        conn.execute(
            "UPDATE tasks SET ci_required_detail = ?2, ci_required_state = 'success' WHERE id = ?1",
            params![
                chore.id,
                r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"SUCCESS"}]"#
            ],
        )
        .unwrap();
        attach(&conn, std::slice::from_mut(&mut task), &mut [], "test");
        assert!(task.ci_operational_notice.is_none());
    }
}
