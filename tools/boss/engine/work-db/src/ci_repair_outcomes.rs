//! Durable CI-repair measurements, independent of `ci_remediations.status`.
//!
//! A launched fix records the original failing head and the pushed repair
//! head. The merge poller's `update_task_pr_poll_state` observes the first
//! terminal CI result on that post-fix head (first write wins). Retrigger and
//! rebase-only attempts are stored with an exclusion so green and band-aid
//! rates omit them. Superseding the remediation row does not delete the
//! outcome. See `tools/boss/docs/ci-repair-outcomes.md`.

use std::collections::HashMap;

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261202_1600_ci_repair_outcomes";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_repair_outcomes (
            attempt_id        TEXT PRIMARY KEY,
            work_item_id      TEXT NOT NULL,
            revision_task_id  TEXT,
            attempt_kind      TEXT NOT NULL,
            exclusion         TEXT,
            original_head     TEXT NOT NULL,
            repair_head       TEXT,
            ci_result         TEXT,
            ci_in_flight      INTEGER NOT NULL DEFAULT 0,
            bandaid           TEXT NOT NULL,
            elapsed_ms        INTEGER,
            created_at        TEXT NOT NULL,
            updated_at        TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS ci_repair_outcomes_item_head
            ON ci_repair_outcomes (work_item_id, repair_head);",
    )?;
    Ok(())
}

/// Why a stored attempt is omitted from countable green / band-aid rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairExclusion {
    Retrigger,
    Rebase,
}

impl CiRepairExclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retrigger => "retrigger",
            Self::Rebase => "rebase",
        }
    }

    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("retrigger") => Some(Self::Retrigger),
            Some("rebase") => Some(Self::Rebase),
            _ => None,
        }
    }
}

/// First terminal CI result observed on the post-fix head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairCiResult {
    Success,
    Fail,
}

impl CiRepairCiResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Fail => "fail",
        }
    }

    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("success") => Some(Self::Success),
            Some("fail") => Some(Self::Fail),
            _ => None,
        }
    }
}

/// Suppression-only classification of the original-head → repair-head diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairBandaid {
    Detected,
    NotDetected,
    Unavailable,
}

impl CiRepairBandaid {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::NotDetected => "not_detected",
            Self::Unavailable => "unavailable",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "detected" => Self::Detected,
            "not_detected" => Self::NotDetected,
            _ => Self::Unavailable,
        }
    }
}

/// One stored CI-repair observation.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairOutcome {
    pub attempt_id: String,
    pub work_item_id: String,
    pub revision_task_id: Option<String>,
    pub attempt_kind: String,
    pub exclusion: Option<CiRepairExclusion>,
    pub original_head: String,
    pub repair_head: Option<String>,
    pub ci_result: Option<CiRepairCiResult>,
    #[builder(default)]
    pub ci_in_flight: bool,
    pub bandaid: CiRepairBandaid,
    pub elapsed_ms: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// Measured denominators for one family root, ready to group by experiment arm.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairOutcomeTotals {
    /// Attempts with `exclusion IS NULL`.
    #[builder(default)]
    pub countable: u64,
    #[builder(default)]
    pub excluded_retrigger: u64,
    #[builder(default)]
    pub excluded_rebase: u64,
    #[builder(default)]
    pub next_ci_green: u64,
    #[builder(default)]
    pub next_ci_red: u64,
    #[builder(default)]
    pub next_ci_unobserved: u64,
    #[builder(default)]
    pub bandaid_detected: u64,
    #[builder(default)]
    pub bandaid_not_detected: u64,
    #[builder(default)]
    pub bandaid_unavailable: u64,
    #[builder(default)]
    pub elapsed_ms: Vec<i64>,
}

impl CiRepairOutcomeTotals {
    /// Green + red. Unobserved rows are not in this denominator.
    pub fn next_ci_observed(&self) -> u64 {
        self.next_ci_green + self.next_ci_red
    }

    /// Detected + not-detected. Unavailable diffs are not in this denominator.
    pub fn bandaid_classified(&self) -> u64 {
        self.bandaid_detected + self.bandaid_not_detected
    }
}

/// Arguments for [`WorkDb::record_ci_repair_push`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairPush {
    pub attempt_id: String,
    pub work_item_id: String,
    pub revision_task_id: Option<String>,
    pub attempt_kind: String,
    pub original_head: String,
    pub repair_head: Option<String>,
    #[builder(default = CiRepairBandaid::Unavailable)]
    pub bandaid: CiRepairBandaid,
    pub execution_id: Option<String>,
}

fn map_outcome(row: &Row<'_>) -> rusqlite::Result<CiRepairOutcome> {
    let exclusion: Option<String> = row.get(4)?;
    let ci_result: Option<String> = row.get(7)?;
    let in_flight: i64 = row.get(8)?;
    let bandaid: String = row.get(9)?;
    Ok(CiRepairOutcome {
        attempt_id: row.get(0)?,
        work_item_id: row.get(1)?,
        revision_task_id: row.get(2)?,
        attempt_kind: row.get(3)?,
        exclusion: CiRepairExclusion::parse(exclusion.as_deref()),
        original_head: row.get(5)?,
        repair_head: row.get(6)?,
        ci_result: CiRepairCiResult::parse(ci_result.as_deref()),
        ci_in_flight: in_flight != 0,
        bandaid: CiRepairBandaid::parse(&bandaid),
        elapsed_ms: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

const OUTCOME_COLUMNS: &str = "attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at";

fn read_outcome(conn: &Connection, attempt_id: &str) -> Result<Option<CiRepairOutcome>> {
    Ok(conn
        .query_row(
            &format!("SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes WHERE attempt_id = ?1"),
            [attempt_id],
            map_outcome,
        )
        .optional()?)
}

fn elapsed_ms_for_execution(conn: &Connection, execution_id: &str) -> Result<Option<i64>> {
    let elapsed: Option<i64> = conn
        .query_row(
            "SELECT CAST(
                 (CAST(COALESCE(wr.finished_at, we.finished_at) AS INTEGER)
                  - CAST(wr.started_at AS INTEGER)) * 1000 AS INTEGER)
             FROM work_runs wr
             JOIN work_executions we ON we.id = wr.execution_id
             WHERE wr.execution_id = ?1
               AND wr.started_at IS NOT NULL
               AND COALESCE(wr.finished_at, we.finished_at) IS NOT NULL
             ORDER BY wr.created_at DESC, wr.id DESC
             LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(elapsed.filter(|ms| *ms >= 0))
}

fn fill_elapsed_if_missing(conn: &Connection, attempt_id: &str, execution_id: Option<&str>) -> Result<()> {
    let Some(execution_id) = execution_id else {
        return Ok(());
    };
    let Some(elapsed) = elapsed_ms_for_execution(conn, execution_id)? else {
        return Ok(());
    };
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET elapsed_ms = COALESCE(elapsed_ms, ?2)
          WHERE attempt_id = ?1",
        params![attempt_id, elapsed],
    )?;
    Ok(())
}

pub(crate) fn record_push_in_tx(conn: &Connection, push: &CiRepairPush) -> Result<()> {
    let now = now_string();
    conn.execute(
        "INSERT OR IGNORE INTO ci_repair_outcomes (
            attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, NULL, 0, ?7, NULL, ?8, ?8)",
        params![
            push.attempt_id,
            push.work_item_id,
            push.revision_task_id,
            push.attempt_kind,
            push.original_head,
            push.repair_head,
            push.bandaid.as_str(),
            now,
        ],
    )?;
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET repair_head = COALESCE(?2, repair_head),
                revision_task_id = COALESCE(?3, revision_task_id),
                bandaid = CASE
                    WHEN bandaid = 'unavailable' AND ?4 != 'unavailable' THEN ?4
                    ELSE bandaid
                END,
                updated_at = ?5
          WHERE attempt_id = ?1
            AND ci_result IS NULL",
        params![
            push.attempt_id,
            push.repair_head,
            push.revision_task_id,
            push.bandaid.as_str(),
            now,
        ],
    )?;
    fill_elapsed_if_missing(conn, &push.attempt_id, push.execution_id.as_deref())?;
    Ok(())
}

pub(crate) fn maybe_record_push_from_completion(
    conn: &Connection,
    execution: &WorkExecution,
    task: &Task,
    pr_head_after: Option<&str>,
) -> Result<()> {
    let repair_head = pr_head_after.map(str::trim).filter(|head| !head.is_empty());
    let Some(repair_head) = repair_head else {
        return Ok(());
    };
    let Some(attempt) = crate::queue_ci_evidence::attempt_for_execution(conn, &execution.id)? else {
        return Ok(());
    };
    let is_ci_fix_revision = task.kind == TaskKind::Revision && task.created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX);
    if execution.kind != ExecutionKind::CiRemediation && !is_ci_fix_revision {
        return Ok(());
    }
    record_push_in_tx(
        conn,
        &CiRepairPush {
            attempt_id: attempt.id.clone(),
            work_item_id: attempt.work_item_id.clone(),
            revision_task_id: attempt
                .revision_task_id
                .clone()
                .or_else(|| is_ci_fix_revision.then(|| task.id.clone())),
            attempt_kind: attempt.attempt_kind.clone(),
            original_head: attempt.head_sha_at_trigger.clone(),
            repair_head: Some(repair_head.to_owned()),
            bandaid: CiRepairBandaid::Unavailable,
            execution_id: Some(execution.id.clone()),
        },
    )
}

pub(crate) fn observe_ci(conn: &Connection, work_item_id: &str, head: Option<&str>, state: &str) -> Result<()> {
    let Some(head) = head.map(str::trim).filter(|head| !head.is_empty()) else {
        return Ok(());
    };
    let now = now_string();
    if state == "in_progress" || state == "pending" {
        conn.execute(
            "UPDATE ci_repair_outcomes
                SET ci_in_flight = 1,
                    updated_at = ?3
              WHERE work_item_id = ?1
                AND repair_head = ?2
                AND ci_result IS NULL",
            params![work_item_id, head, now],
        )?;
        return Ok(());
    }
    if state != "success" && state != "fail" {
        return Ok(());
    }
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET ci_result = ?3,
                ci_in_flight = 0,
                updated_at = ?4
          WHERE work_item_id = ?1
            AND repair_head = ?2
            AND ci_result IS NULL",
        params![work_item_id, head, state, now],
    )?;
    Ok(())
}

pub(crate) fn mark_exclusion_in_tx(
    conn: &Connection,
    attempt_id: &str,
    exclusion: CiRepairExclusion,
    attempt: &CiRemediation,
) -> Result<()> {
    let now = now_string();
    conn.execute(
        "INSERT OR IGNORE INTO ci_repair_outcomes (
            attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0, 'unavailable', NULL, ?8, ?8)",
        params![
            attempt_id,
            attempt.work_item_id,
            attempt.revision_task_id,
            attempt.attempt_kind,
            exclusion.as_str(),
            attempt.head_sha_at_trigger,
            attempt
                .head_sha_after
                .as_deref()
                .unwrap_or(attempt.head_sha_at_trigger.as_str()),
            now,
        ],
    )?;
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET exclusion = COALESCE(exclusion, ?2),
                updated_at = ?3
          WHERE attempt_id = ?1",
        params![attempt_id, exclusion.as_str(), now],
    )?;
    Ok(())
}

fn add_to_totals(totals: &mut CiRepairOutcomeTotals, outcome: &CiRepairOutcome) {
    match outcome.exclusion {
        Some(CiRepairExclusion::Retrigger) => totals.excluded_retrigger += 1,
        Some(CiRepairExclusion::Rebase) => totals.excluded_rebase += 1,
        None => {
            totals.countable += 1;
            match outcome.ci_result {
                Some(CiRepairCiResult::Success) => totals.next_ci_green += 1,
                Some(CiRepairCiResult::Fail) => totals.next_ci_red += 1,
                None => totals.next_ci_unobserved += 1,
            }
            match outcome.bandaid {
                CiRepairBandaid::Detected => totals.bandaid_detected += 1,
                CiRepairBandaid::NotDetected => totals.bandaid_not_detected += 1,
                CiRepairBandaid::Unavailable => totals.bandaid_unavailable += 1,
            }
            if let Some(elapsed) = outcome.elapsed_ms {
                totals.elapsed_ms.push(elapsed);
            }
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record that a CI-fix attempt pushed `repair_head`. Idempotent: a later
    /// call can fill a missing repair head or replace `unavailable` band-aid
    /// while `ci_result` is still unset, and does not overwrite a terminal CI.
    pub fn record_ci_repair_push(&self, push: CiRepairPush) -> Result<CiRepairOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        record_push_in_tx(&tx, &push)?;
        let outcome = read_outcome(&tx, &push.attempt_id)?
            .with_context(|| format!("ci_repair_outcomes row missing after push: {}", push.attempt_id))?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Fill band-aid classification after a compare. Does not overwrite
    /// `detected` / `not_detected` with `unavailable`.
    pub fn set_ci_repair_bandaid(&self, attempt_id: &str, bandaid: CiRepairBandaid) -> Result<Option<CiRepairOutcome>> {
        let conn = self.connect()?;
        let now = now_string();
        conn.execute(
            "UPDATE ci_repair_outcomes
                SET bandaid = CASE
                        WHEN ?2 = 'unavailable' THEN bandaid
                        ELSE ?2
                    END,
                    updated_at = ?3
              WHERE attempt_id = ?1",
            params![attempt_id, bandaid.as_str(), now],
        )?;
        read_outcome(&conn, attempt_id)
    }

    pub fn ci_repair_outcome(&self, attempt_id: &str) -> Result<Option<CiRepairOutcome>> {
        let conn = self.connect()?;
        read_outcome(&conn, attempt_id)
    }

    pub fn ci_repair_outcome_for_execution(&self, execution_id: &str) -> Result<Option<CiRepairOutcome>> {
        let conn = self.connect()?;
        let Some(attempt) = crate::queue_ci_evidence::attempt_for_execution(&conn, execution_id)? else {
            return Ok(None);
        };
        read_outcome(&conn, &attempt.id)
    }

    pub fn list_ci_repair_outcomes_for_work_item(&self, work_item_id: &str) -> Result<Vec<CiRepairOutcome>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes
              WHERE work_item_id = ?1
              ORDER BY created_at ASC, attempt_id ASC"
        ))?;
        let rows = stmt.query_map([work_item_id], map_outcome)?;
        collect_rows(rows)
    }

    /// Measured counts keyed by family root. Roots with no rows are omitted.
    pub fn ci_repair_outcome_totals_for_roots(
        &self,
        root_ids: &[impl AsRef<str>],
    ) -> Result<HashMap<String, CiRepairOutcomeTotals>> {
        if root_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::to_string(&root_ids.iter().map(AsRef::as_ref).collect::<Vec<_>>())?;
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes
              WHERE work_item_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = stmt.query_map([&ids], map_outcome)?;
        let mut totals: HashMap<String, CiRepairOutcomeTotals> = HashMap::new();
        for row in rows {
            let outcome = row?;
            add_to_totals(totals.entry(outcome.work_item_id.clone()).or_default(), &outcome);
        }
        Ok(totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, FinishExecutionRunInput};

    const PR: &str = "https://github.com/foo/bar/pull/9";

    fn fixture(db: &WorkDb) -> (String, String, CiRemediation) {
        let product = create_test_product_with_repo(db, "Repair", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(db, product.id.clone(), "fix-ci");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        (chore.id, attempt.id.clone(), attempt)
    }

    fn poll(db: &WorkDb, item: &str, head: &str, state: &str) {
        db.update_task_pr_poll_state(
            item,
            PrPollStateInput {
                pr_head_sha: Some(head),
                ci_required_state: state,
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn push(db: &WorkDb, attempt: &CiRemediation, repair_head: &str, execution_id: Option<&str>) -> CiRepairOutcome {
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(attempt.id.clone())
                .work_item_id(attempt.work_item_id.clone())
                .maybe_revision_task_id(attempt.revision_task_id.clone())
                .attempt_kind(attempt.attempt_kind.clone())
                .original_head(attempt.head_sha_at_trigger.clone())
                .repair_head(repair_head.to_owned())
                .maybe_execution_id(execution_id.map(str::to_owned))
                .build(),
        )
        .unwrap()
    }

    fn live_ci_execution(db: &WorkDb, chore_id: &str) -> WorkExecution {
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore_id)
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:foo/bar.git")
                    .build(),
            )
            .unwrap();
        let (exec, run) = db
            .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
            .unwrap();
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        exec
    }

    #[test]
    fn push_in_flight_then_green_is_first_write_wins() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "in_progress");
        let mid = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert!(mid.ci_in_flight);
        assert_eq!(mid.ci_result, None);
        poll(&db, &chore, "repair", "success");
        poll(&db, &chore, "repair", "fail");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Success));
        assert!(!done.ci_in_flight);
        assert_eq!(done.original_head, "orig");
        assert_eq!(done.repair_head.as_deref(), Some("repair"));
    }

    #[test]
    fn push_in_flight_then_red_is_first_write_wins() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "in_progress");
        poll(&db, &chore, "repair", "fail");
        poll(&db, &chore, "repair", "success");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Fail));
    }

    #[test]
    fn retrigger_and_rebase_are_excluded_from_countable_rates() {
        let (_dir, db) = open_db();
        let (chore, _, fix) = fixture(&db);
        push(&db, &fix, "repair", None);
        poll(&db, &chore, "repair", "success");

        let retrigger = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fix.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig2".into(),
                attempt_kind: "retrigger".into(),
                consumes_budget: 0,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_retriggered(&retrigger.id).unwrap();
        let rebase = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fix.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig3".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_succeeded_via_rebase(&rebase.id, Some("rebased"))
            .unwrap();

        let retrigger_row = db.ci_repair_outcome(&retrigger.id).unwrap().unwrap();
        assert_eq!(retrigger_row.exclusion, Some(CiRepairExclusion::Retrigger));
        let rebase_row = db.ci_repair_outcome(&rebase.id).unwrap().unwrap();
        assert_eq!(rebase_row.exclusion, Some(CiRepairExclusion::Rebase));

        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 1);
        assert_eq!(row.excluded_retrigger, 1);
        assert_eq!(row.excluded_rebase, 1);
        assert_eq!(row.next_ci_green, 1);
        assert_eq!(row.next_ci_observed(), 1);
        assert_eq!(row.next_ci_unobserved, 0);
    }

    #[test]
    fn superseded_attempt_retains_its_outcome() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "fail");
        db.abandon_active_ci_remediations_for_work_item(&chore, "superseded_by_resolved_ci", true)
            .unwrap();
        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Fail));
        assert_eq!(outcome.repair_head.as_deref(), Some("repair"));
        let listed = db.list_ci_repair_outcomes_for_work_item(&chore).unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[test]
    fn bandaid_detected_not_detected_and_unavailable() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let row = push(&db, &attempt, "repair", None);
        assert_eq!(row.bandaid, CiRepairBandaid::Unavailable);
        db.set_ci_repair_bandaid(&attempt.id, CiRepairBandaid::Detected)
            .unwrap();
        db.set_ci_repair_bandaid(&attempt.id, CiRepairBandaid::Unavailable)
            .unwrap();
        assert_eq!(
            db.ci_repair_outcome(&attempt.id).unwrap().unwrap().bandaid,
            CiRepairBandaid::Detected
        );

        let second = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: attempt.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig-b".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(second.id.clone())
                .work_item_id(chore.clone())
                .attempt_kind("fix")
                .original_head("orig-b")
                .repair_head("repair-b")
                .bandaid(CiRepairBandaid::NotDetected)
                .build(),
        )
        .unwrap();
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.bandaid_detected, 1);
        assert_eq!(row.bandaid_not_detected, 1);
        assert_eq!(row.bandaid_classified(), 2);
        assert_eq!(row.bandaid_unavailable, 0);
    }

    #[test]
    fn elapsed_ms_uses_work_run_timestamps_not_agent_active_ms() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let exec = live_ci_execution(&db, &chore);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs
                    SET started_at = '1000', finished_at = '1010', agent_active_ms = 250
                  WHERE execution_id = ?1",
                [&exec.id],
            )
            .unwrap();
        let row = push(&db, &attempt, "repair", Some(&exec.id));
        assert_eq!(row.elapsed_ms, Some(10_000));
        let active: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT agent_active_ms FROM work_runs WHERE execution_id = ?1",
                [&exec.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active, 250);
        assert_ne!(row.elapsed_ms, Some(active));
    }

    #[test]
    fn record_worker_pr_completion_writes_the_push_and_poll_observes_it() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let exec = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();
        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("repair"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();
        let row = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(row.original_head, "orig");
        assert_eq!(row.repair_head.as_deref(), Some("repair"));
        assert_eq!(row.bandaid, CiRepairBandaid::Unavailable);
        poll(&db, &chore, "repair", "in_progress");
        poll(&db, &chore, "repair", "success");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Success));
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let agg = totals.get(&chore).unwrap();
        assert_eq!(agg.countable, 1);
        assert_eq!(agg.next_ci_green, 1);
        assert_eq!(agg.next_ci_unobserved, 0);
        assert_eq!(agg.bandaid_unavailable, 1);
    }

    #[test]
    fn unobserved_countable_attempts_are_a_measured_denominator() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 1);
        assert_eq!(row.next_ci_unobserved, 1);
        assert_eq!(row.next_ci_observed(), 0);
    }
}
