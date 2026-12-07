use super::*;
use crate::blocking::log_ci_remediation_abandoned;

pub(crate) enum CiRemediationInsertKind<'a> {
    Automatic,
    Granted { failure_check: &'a str },
}

fn automatic_failure_check(failure_kind: &str, attempt_kind: &str, failed_checks: &str) -> String {
    if failure_kind == "pr_branch_ci"
        && attempt_kind == "fix"
        && let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(failed_checks)
    {
        return entries
            .first()
            .and_then(|entry| entry.get("name"))
            .and_then(|name| name.as_str())
            .unwrap_or("")
            .to_owned();
    }
    String::new()
}

/// Shared `ci_remediations` insert + flaky-retrigger signal clear used by
/// automatic and human-granted writers so column lists cannot diverge.
pub(crate) fn insert_ci_remediation_row(
    tx: &rusqlite::Transaction<'_>,
    input: &CiRemediationInsertInput,
    queue_base_sha: Option<&str>,
    kind: CiRemediationInsertKind<'_>,
) -> Result<Option<CiRemediation>> {
    let id = next_id("cir");
    let now = now_string();
    let automatic_check = automatic_failure_check(&input.failure_kind, &input.attempt_kind, &input.failed_checks);
    let (or_ignore, failure_check, human_granted): (&str, &str, i64) = match &kind {
        CiRemediationInsertKind::Automatic => ("OR IGNORE", automatic_check.as_str(), 0),
        CiRemediationInsertKind::Granted { failure_check } => ("", failure_check, 1),
    };
    let sql = format!(
        "INSERT {or_ignore} INTO ci_remediations
            (id, product_id, work_item_id, pr_url, pr_number,
             head_branch, head_sha_at_trigger, attempt_kind,
             consumes_budget, failed_checks, status, created_at,
             failure_kind, before_commit_sha, queue_base_sha, failure_check, failure_detail,
             human_granted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', ?11, ?12, ?13, ?14, ?15,
            '{{\"ok\":false,\"reason\":\"not_gathered_on_path\"}}', ?16)"
    );
    let rows = tx.execute(
        &sql,
        params![
            id,
            input.product_id,
            input.work_item_id,
            input.pr_url,
            input.pr_number,
            input.head_branch,
            input.head_sha_at_trigger,
            input.attempt_kind,
            input.consumes_budget,
            input.failed_checks,
            now,
            input.failure_kind,
            input.before_commit_sha,
            queue_base_sha,
            failure_check,
            human_granted,
        ],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    tx.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason = ?3
            AND cleared_at IS NULL",
        params![
            input.work_item_id,
            now,
            boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED
        ],
    )?;
    query_ci_remediation(tx, &id)?
        .with_context(|| format!("unknown ci_remediation after insert: {id}"))
        .map(Some)
}

/// Unstamped granted rows older than this are retired as `grant_interrupted`.
pub const GRANT_CI_FIX_GATHER_BUDGET_SECS: i64 = 45;

fn abandon_stale_unstamped_granted_in_tx(conn: &Connection, work_item_id: Option<&str>) -> Result<usize> {
    let now = now_string();
    Ok(conn.execute(
        "UPDATE ci_remediations
            SET status         = 'abandoned',
                failure_reason = 'grant_interrupted',
                finished_at    = COALESCE(finished_at, ?2)
          WHERE human_granted = 1
            AND revision_task_id IS NULL
            AND status IN ('pending', 'running')
            AND CAST(created_at AS INTEGER) <= CAST(?2 AS INTEGER) - ?3
            AND (?1 IS NULL OR work_item_id = ?1)",
        params![work_item_id, now, GRANT_CI_FIX_GATHER_BUDGET_SECS],
    )?)
}

impl WorkDb {
    /// Insert a human-granted extra `fix` attempt after automatic repair is
    /// exhausted. Uses a distinct `failure_check` (`human-granted:<n>`) so the
    /// unique key does not collide with the last automatic attempt on the same
    /// head. The automatic budget is unchanged; charging still happens when
    /// [`Self::set_ci_remediation_revision_task_id`] stamps the revision.
    ///
    /// Refuses inside the Immediate transaction when another granted row for
    /// this work item is still pending without a revision, or a live CI-fix
    /// revision already exists, so two concurrent grants cannot both queue.
    /// Stale unstamped granted rows are retired first (`grant_interrupted`).
    pub fn insert_granted_ci_remediation(&self, input: CiRemediationInsertInput) -> Result<CiRemediation> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        abandon_stale_unstamped_granted_in_tx(&tx, Some(&input.work_item_id))?;
        let pending_grant: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ci_remediations
              WHERE work_item_id = ?1
                AND human_granted = 1
                AND revision_task_id IS NULL
                AND status IN ('pending', 'running')",
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        if pending_grant > 0 {
            bail!("a CI-fix revision is already queued or running for this pull request");
        }
        let live = live_chain_writer_sql("t");
        let live_revision: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM tasks t
                  WHERE t.parent_task_id = ?1
                    AND t.kind = 'revision'
                    AND t.created_via LIKE 'ci-fix:%'
                    AND {live}
                    AND t.deleted_at IS NULL"
            ),
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        if live_revision > 0 {
            bail!("a CI-fix revision is already queued or running for this pull request");
        }
        let prior_granted: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ci_remediations WHERE work_item_id = ?1 AND human_granted = 1",
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        let failure_check = format!("human-granted:{}", prior_granted + 1);
        let inserted = insert_ci_remediation_row(
            &tx,
            &input,
            None,
            CiRemediationInsertKind::Granted {
                failure_check: &failure_check,
            },
        )?
        .context("granted ci_remediation insert returned no row")?;
        tx.commit()?;
        Ok(inserted)
    }

    /// Abandon an unstamped human-granted row so a dropped gather can be
    /// retried. No-ops when the row already has a revision or is terminal.
    pub fn abandon_unstamped_granted_ci_remediation(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status         = 'abandoned',
                    failure_reason = ?2,
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND human_granted = 1
                AND revision_task_id IS NULL
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now],
        )?;
        let abandoned = finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)?;
        if let Some(attempt) = abandoned.as_ref() {
            log_ci_remediation_abandoned(attempt, reason);
        }
        Ok(abandoned)
    }

    /// Abandon unstamped human-granted rows older than the gather budget.
    /// The merge poller calls this each pass so a crash mid-grant cannot
    /// wedge Try again until the next insert.
    pub fn abandon_stale_unstamped_granted_ci_remediations(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = abandon_stale_unstamped_granted_in_tx(&tx, None)?;
        tx.commit()?;
        Ok(n)
    }

    /// Human-granted CI-fix attempts that actually spawned a revision.
    /// Abandoned grant rows (spawn refused) are excluded so the chip does
    /// not count a grant that never ran.
    pub fn count_granted_ci_attempts(&self, work_item_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ci_remediations
              WHERE work_item_id = ?1
                AND human_granted = 1
                AND revision_task_id IS NOT NULL",
            params![work_item_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }
}
