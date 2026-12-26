use crate::schema_init::table_has_column;
use crate::*;
use anyhow::ensure;

pub(crate) fn retry_requires_repair_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::CI_RETRY_REQUIRES_REPAIR_FLAG],
            |r| r.get(0),
        )
        .optional()?;
    Ok(!matches!(value.as_deref(), Some("false" | "0" | "off")))
}

pub(crate) fn reject_durable_flake_retry(conn: &Connection, attempt_id: &str) -> Result<()> {
    if retry_requires_repair_enabled(conn)?
        && let Some(attempt) = query_ci_remediation(conn, attempt_id)?
    {
        let failures = failed_flaky_changed_tests(&attempt.failed_checks);
        ensure!(
            failures.is_empty(),
            "{} requires a new commit: re-running the same commit cannot pass. Fix the test; an empty commit or weakening the check is not a repair. If already fixed on main, bring in that fix.",
            failures.join(", ")
        );
    }
    Ok(())
}

/// Names of durable changed-test flake failures captured for a repair.
pub fn failed_flaky_changed_tests(checks: &str) -> Vec<String> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(checks).unwrap_or_default();
    entries
        .iter()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?;
            let conclusion = entry.get("conclusion")?.as_str()?;
            boss_github::check_runs::is_failed_flaky_changed_test(name, conclusion).then(|| name.to_owned())
        })
        .collect()
}

/// Preserve historical attempts while allowing another check on the same head
/// to fail independently. Queue episodes retain their existing empty check key.
pub(crate) fn migrate(tx: &rusqlite::Connection) -> Result<()> {
    if table_has_column(tx, "ci_remediations", "failure_check")? {
        return Ok(());
    }
    tx.execute_batch("ALTER TABLE ci_remediations ADD COLUMN failure_check TEXT NOT NULL DEFAULT ''")?;
    let schema: String = tx.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'ci_remediations'",
        [],
        |row| row.get(0),
    )?;
    let indexes = tx
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'ci_remediations' AND sql IS NOT NULL",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let schema = schema
        .replacen("CREATE TABLE ci_remediations", "CREATE TABLE ci_remediations_new", 1)
        .replace(
            "UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind)",
            "UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind, failure_check)",
        );
    tx.execute_batch(&schema)?;
    tx.execute_batch(
        "INSERT INTO ci_remediations_new SELECT * FROM ci_remediations;
        DROP TABLE ci_remediations;
        ALTER TABLE ci_remediations_new RENAME TO ci_remediations;",
    )?;
    for index in indexes {
        tx.execute_batch(&index)?;
    }
    Ok(())
}

pub(crate) fn check_has_post_retry_classification(
    conn: &Connection,
    work_item_id: &str,
    head: &str,
    check: Option<&str>,
) -> Result<bool> {
    Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations c,
                json_each(CASE WHEN json_valid(c.failed_checks) THEN c.failed_checks ELSE '[]' END) old
             JOIN ci_failure_classifications f ON f.work_item_id = c.work_item_id
               AND f.head_sha = c.head_sha_at_trigger AND f.check_name = json_extract(old.value, '$.name')
             WHERE c.work_item_id = ?1 AND c.head_sha_at_trigger = ?2 AND c.status = 'retriggered'
               AND (?3 IS NULL OR f.check_name = ?3) AND f.decision IN ('dispatch_fix', 'fallback_retry_limit')
               AND (CAST(f.created_at AS INTEGER) > CAST(c.finished_at AS INTEGER)
                 OR (f.retry_source_job_id IS NOT NULL AND CAST(f.created_at AS INTEGER) >= CAST(c.finished_at AS INTEGER))))",
        params![work_item_id, head, check], |r| r.get(0),
    )?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Only a new result for a retried check proves that its retry finished.
    pub fn ci_retry_has_failed_again(&self, work_item_id: &str, head: &str, checks: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations c,
                json_each(CASE WHEN json_valid(c.failed_checks) THEN c.failed_checks ELSE '[]' END) old,
                json_each(CASE WHEN json_valid(?3) THEN ?3 ELSE '[]' END) fresh
             WHERE c.work_item_id = ?1 AND c.head_sha_at_trigger = ?2 AND c.status = 'retriggered'
             AND json_extract(old.value, '$.name') = json_extract(fresh.value, '$.name')
             AND ((COALESCE(json_extract(fresh.value, '$.target_url'), '') != ''
                   AND COALESCE(json_extract(old.value, '$.target_url'), '') != json_extract(fresh.value, '$.target_url'))
               OR EXISTS(SELECT 1 FROM ci_failure_classifications f
                 WHERE f.work_item_id = ?1 AND f.head_sha = ?2
                 AND f.check_name = json_extract(old.value, '$.name')
                 AND f.retry_source_job_id IS NOT NULL
                 AND f.decision IN ('dispatch_fix', 'fallback_retry_limit')
                 AND CAST(f.created_at AS INTEGER) >= CAST(c.finished_at AS INTEGER))))",
            params![work_item_id, head, checks],
            |r| r.get(0),
        )?)
    }

    pub fn ci_check_was_retried(&self, work_item_id: &str, head: &str, check: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations c,
                json_each(CASE WHEN json_valid(c.failed_checks) THEN c.failed_checks ELSE '[]' END) f
             WHERE c.work_item_id = ?1 AND c.head_sha_at_trigger = ?2 AND c.status = 'retriggered'
             AND json_extract(f.value, '$.name') = ?3)",
            params![work_item_id, head, check],
            |r| r.get(0),
        )?)
    }

    /// Unknown provider results require attention after the same 30-minute retry window.
    pub fn ci_check_retry_is_overdue(&self, work_item_id: &str, head: &str, check: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations c,
                json_each(CASE WHEN json_valid(c.failed_checks) THEN c.failed_checks ELSE '[]' END) f
             WHERE c.work_item_id = ?1 AND c.head_sha_at_trigger = ?2 AND c.status = 'retriggered'
             AND json_extract(f.value, '$.name') = ?3
             AND CAST(c.finished_at AS INTEGER) <= CAST(strftime('%s', 'now') AS INTEGER) - 1800)",
            params![work_item_id, head, check],
            |r| r.get(0),
        )?)
    }

    /// Once the retry child has a terminal classification, provider reads can stop.
    pub fn ci_check_has_post_retry_classification(&self, work_item_id: &str, head: &str, check: &str) -> Result<bool> {
        let conn = self.connect()?;
        check_has_post_retry_classification(&conn, work_item_id, head, Some(check))
    }

    pub fn ci_retry_requires_repair_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        retry_requires_repair_enabled(&conn)
    }

    /// Include terminal and pre-migration rows: observing an old failure again
    /// must not create another revision or consume another budget slot.
    pub fn ci_check_attempted(&self, work_item_id: &str, head: &str, check: &str) -> Result<bool> {
        let conn = self.connect()?;
        let retry_requires_repair = retry_requires_repair_enabled(&conn)?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations c,
                 json_each(CASE WHEN json_valid(c.failed_checks) THEN c.failed_checks ELSE '[]' END) f
              WHERE c.work_item_id = ?1 AND c.head_sha_at_trigger = ?2
                AND c.failure_kind = 'pr_branch_ci' AND c.attempt_kind = 'fix'
                AND (?4 = 0 OR c.status != 'retriggered')
                AND json_extract(CASE WHEN json_valid(f.value) THEN f.value ELSE '{}' END, '$.name') = ?3)",
            params![work_item_id, head, check, retry_requires_repair],
            |row| row.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_preserves_rows_indexes_and_independent_check_keys() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ci_remediations (
            id TEXT PRIMARY KEY, work_item_id TEXT, head_sha_at_trigger TEXT,
            attempt_kind TEXT, failed_checks TEXT,
            UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind));
            CREATE INDEX ci_remediations_work_item_idx ON ci_remediations(work_item_id);
            INSERT INTO ci_remediations VALUES ('old', 'task', 'head', 'fix', '[]');",
        )
        .unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        migrate(&tx).unwrap();
        migrate(&tx).unwrap();
        let count: i64 = tx
            .query_row("SELECT count(*) FROM ci_remediations WHERE id = 'old'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        let index: i64 = tx
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'ci_remediations_work_item_idx'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);
        for check in ["mac-app-build", "bazel-build-test"] {
            tx.execute(
                "INSERT INTO ci_remediations VALUES (?1, 'task', 'head', 'fix', '[]', ?1)",
                [check],
            )
            .unwrap();
        }
        assert!(
            tx.execute(
                "INSERT INTO ci_remediations VALUES ('duplicate', 'task', 'head', 'fix', '[]', 'mac-app-build')",
                []
            )
            .is_err()
        );
        tx.commit().unwrap();
    }
}
