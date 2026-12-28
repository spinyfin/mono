use crate::blocking::log_ci_remediation_abandoned;
use crate::*;

pub(crate) enum CiRemediationInsertKind<'a> {
    Automatic,
    Granted {
        failure_check: &'a str,
    },
    /// Coordinator-granted extra attempt: `human_granted = 0` with a
    /// `coordinator-extra` `failure_check` discriminator so the unique key
    /// does not collide with the last automatic attempt on the same head.
    CoordinatorExtra,
}

fn first_failed_check_name(failure_kind: &str, attempt_kind: &str, failed_checks: &str) -> Option<String> {
    if failure_kind == "pr_branch_ci"
        && attempt_kind == "fix"
        && let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(failed_checks)
    {
        return Some(
            entries
                .first()
                .and_then(|entry| entry.get("name"))
                .and_then(|name| name.as_str())
                .unwrap_or("")
                .to_owned(),
        );
    }
    None
}

fn automatic_failure_check(failure_kind: &str, attempt_kind: &str, failed_checks: &str) -> String {
    first_failed_check_name(failure_kind, attempt_kind, failed_checks).unwrap_or_default()
}

fn coordinator_extra_failure_check(failure_kind: &str, attempt_kind: &str, failed_checks: &str) -> String {
    match first_failed_check_name(failure_kind, attempt_kind, failed_checks) {
        Some(name) => format!("coordinator-extra:{name}"),
        None => "coordinator-extra".to_owned(),
    }
}

/// Shared `ci_remediations` insert + flaky-retrigger signal clear used by
/// automatic, human-granted, and coordinator-granted writers so column lists
/// cannot diverge.
pub(crate) fn insert_ci_remediation_row(
    tx: &rusqlite::Transaction<'_>,
    input: &CiRemediationInsertInput,
    queue_base_sha: Option<&str>,
    kind: CiRemediationInsertKind<'_>,
) -> Result<Option<CiRemediation>> {
    let id = next_id("cir");
    let now = now_string();
    let mut automatic_check = automatic_failure_check(&input.failure_kind, &input.attempt_kind, &input.failed_checks);
    if matches!(kind, CiRemediationInsertKind::Automatic)
        && input.failure_kind == "pr_branch_ci"
        && input.attempt_kind == "fix"
        && super::ci_failure_identity::retry_requires_repair_enabled(tx)?
    {
        let retried: Option<String> = tx
            .query_row(
                "SELECT id FROM ci_remediations WHERE work_item_id = ?1
             AND head_sha_at_trigger = ?2 AND status = 'retriggered'
             ORDER BY created_at DESC, id DESC LIMIT 1",
                params![input.work_item_id, input.head_sha_at_trigger],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(retried) = retried {
            // Preserve the retry receipt and use one stable successor key. The
            // immediate transaction also protects against concurrent observers.
            let active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM ci_remediations WHERE work_item_id = ?1
                 AND status IN ('pending', 'running')) OR EXISTS(
                   SELECT 1 FROM work_executions e WHERE e.work_item_id = ?1
                   AND e.kind = 'ci_remediation'
                   AND e.status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human'))",
                [&input.work_item_id],
                |r| r.get(0),
            )?;
            if active {
                return Ok(None);
            }
            automatic_check = format!("after-retry:{retried}:{automatic_check}");
        }
    }
    let coordinator_check =
        coordinator_extra_failure_check(&input.failure_kind, &input.attempt_kind, &input.failed_checks);
    let (or_ignore, failure_check, human_granted): (&str, &str, i64) = match &kind {
        CiRemediationInsertKind::Automatic => ("OR IGNORE", automatic_check.as_str(), 0),
        CiRemediationInsertKind::Granted { failure_check } => ("", failure_check, 1),
        CiRemediationInsertKind::CoordinatorExtra => ("OR IGNORE", coordinator_check.as_str(), 0),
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

    /// Insert a coordinator-granted extra `fix` attempt. Uses a distinct
    /// `failure_check` (`coordinator-extra` / `coordinator-extra:<check>`) so
    /// the unique key does not collide with the last automatic attempt on the
    /// same head. `human_granted` stays 0; charging still happens when
    /// [`Self::set_ci_remediation_revision_task_id`] stamps the revision.
    ///
    /// Returns `Ok(None)` when `OR IGNORE` skips a unique-key collision.
    pub fn insert_coordinator_extra_ci_remediation(
        &self,
        input: CiRemediationInsertInput,
        queue_base_sha: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let inserted =
            insert_ci_remediation_row(&tx, &input, queue_base_sha, CiRemediationInsertKind::CoordinatorExtra)?;
        tx.commit()?;
        Ok(inserted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    const PR: &str = "https://github.com/foo/bar/pull/9";
    const FAILED_CHECKS: &str = r#"[{"name":"ci/test","conclusion":"FAILURE"}]"#;
    const DEFAULT_FAILURE_DETAIL: &str = r#"{"ok":false,"reason":"not_gathered_on_path"}"#;

    fn insert_input(product_id: String, work_item_id: String, head_sha: &str) -> CiRemediationInsertInput {
        CiRemediationInsertInput {
            product_id,
            work_item_id,
            pr_url: PR.into(),
            pr_number: 9,
            head_branch: "feature".into(),
            head_sha_at_trigger: head_sha.into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: FAILED_CHECKS.into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        }
    }

    fn stored_grant_fields(db: &WorkDb, id: &str) -> (i64, String, Option<String>, Option<String>) {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT human_granted, failure_check, failure_detail, queue_base_sha
                   FROM ci_remediations WHERE id = ?1",
                rusqlite::params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn coordinator_extra_insert_uses_shared_row_and_clears_flaky_signal() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "P-coord", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "chore-coord");
        let input = insert_input(product.id.clone(), chore.id.clone(), "head-same");

        let automatic = db.insert_ci_remediation(input.clone()).unwrap().expect("automatic");
        let (auto_granted, auto_check, auto_detail, _) = stored_grant_fields(&db, &automatic.id);
        assert_eq!(auto_granted, 0);
        assert_eq!(auto_check, "ci/test");
        assert_eq!(auto_detail.as_deref(), Some(DEFAULT_FAILURE_DETAIL));

        {
            let conn = db.connect().unwrap();
            crate::insert_helpers::upsert_task_blocked_signal(
                &conn,
                &chore.id,
                boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED,
                Some(&automatic.id),
                "1",
            )
            .unwrap();
        }
        assert!(db.has_active_ci_flaky_retrigger_signal(&chore.id).unwrap());

        let coordinator = db
            .insert_coordinator_extra_ci_remediation(input.clone(), Some("queue-base"))
            .unwrap()
            .expect("coordinator extra");
        let (coord_granted, coord_check, coord_detail, queue_base) = stored_grant_fields(&db, &coordinator.id);
        assert_eq!(coord_granted, 0);
        assert_eq!(coord_check, "coordinator-extra:ci/test");
        assert_eq!(coord_detail.as_deref(), Some(DEFAULT_FAILURE_DETAIL));
        assert_eq!(queue_base.as_deref(), Some("queue-base"));
        assert_eq!(coordinator.status, "pending");
        assert_eq!(coordinator.failure_detail.as_deref(), Some(DEFAULT_FAILURE_DETAIL));
        assert!(
            !db.has_active_ci_flaky_retrigger_signal(&chore.id).unwrap(),
            "coordinator extra must clear the flaky-retrigger signal"
        );

        let duplicate = db
            .insert_coordinator_extra_ci_remediation(input.clone(), Some("queue-base"))
            .unwrap();
        assert!(
            duplicate.is_none(),
            "OR IGNORE skips a second coordinator extra on the same unique key"
        );

        let granted = db.insert_granted_ci_remediation(input).unwrap();
        let (human_granted, human_check, human_detail, _) = stored_grant_fields(&db, &granted.id);
        assert_eq!(human_granted, 1);
        assert_eq!(human_check, "human-granted:1");
        assert_eq!(human_detail.as_deref(), Some(DEFAULT_FAILURE_DETAIL));
    }

    #[test]
    fn coordinator_extra_discriminator_falls_back_without_branch_ci_name() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "P-coord-fallback", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "chore-coord-fallback");
        let mut input = insert_input(product.id, chore.id, "head-mq");
        input.failure_kind = "merge_queue_rebounce".into();
        input.failed_checks = "[]".into();
        let inserted = db
            .insert_coordinator_extra_ci_remediation(input, None)
            .unwrap()
            .expect("coordinator extra");
        let (_, failure_check, _, _) = stored_grant_fields(&db, &inserted.id);
        assert_eq!(failure_check, "coordinator-extra");
    }
}
