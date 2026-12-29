//! The family outcome ledger: what happened to every PR family, from its first
//! launch to its merge, and the query `boss cost experiment` reads it with.
//!
//! One row per PR family (the chain root work item and everything under it),
//! opened by the family's first launched execution and never by a later one:
//!
//! | Column          | Written by                                                              |
//! | --------------- | ----------------------------------------------------------------------- |
//! | `opened_at`     | the first launch, epoch seconds                                         |
//! | `first_driver`  | the first launch's driver                                               |
//! | `baseline_head` | the PR head already published when the family first launched            |
//! | `first_head`    | the first head published after that                                     |
//! | `first_ci`      | the first terminal CI result on `first_head`: `success` or `fail`       |
//! | `merged_at`     | the merge, from the merge poller or a worker that finds its PR merged   |
//! | `first_green_at`| the first moment the family was ready for review: CI green on a head published after `baseline_head`, with the root in review, no open revision, no block and a mergeable PR; epoch seconds |
//! | `green_tracked` | `1` for a family opened after `first_green_at` existed; older families stay `0` and are never stamped |
//!
//! It is the Sol comparison's ledger (`sol_pr_outcomes`) opened for every family
//! instead of the Sol-eligible ones. It is a second table, not a shared one,
//! because the two ledgers answer different questions about the same family: the
//! Sol ledger re-baselines at each Sol-eligible execution, so its first CI is
//! judged on the first head after *Sol* enrolled, which can be a later revision;
//! this one is judged on the first head after the family's first launch, which is
//! what a family-level experiment compares. A shared row could hold only one of
//! the two, and `boss cost sol` must keep reading what it always read.
//!
//! A family that launched before this ledger existed has no row and is never
//! tracked: its first launch is gone, and opening a row at a later execution
//! would call a mid-life family "new".

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::*;
use crate::cost_report_db::{COST_RECORD_COLUMNS, map_staged_cost_run_record};
use crate::schema_init::table_has_column;
use boss_engine_storage_values::{
    CostRunRecord, ExperimentEventRecord, FamilyEnrolmentRecord, FamilyOutcomeRecord, FollowupSignals,
    RecordedLaunchArm,
};
use boss_protocol::CREATED_VIA_CI_FIX_PREFIX;

mod escape_signals;

pub(crate) const MIGRATION_ID: &str = "20261127_2200_pr_family_outcomes";
pub(crate) const FIRST_GREEN_MIGRATION_ID: &str = "20261203_0100_family_outcomes_first_green_at";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_family_outcomes (
            work_item_id  TEXT PRIMARY KEY,
            opened_at     TEXT NOT NULL,
            first_driver  TEXT,
            baseline_head TEXT,
            first_head    TEXT,
            first_ci      TEXT,
            merged_at     TEXT
         )",
    )?;
    Ok(())
}

/// Add `first_green_at` (when the family first became ready for review) and
/// `green_tracked` (whether the family was opened late enough to be measured).
/// Families opened before these columns existed keep `green_tracked = 0`: their
/// start is not comparable, so they are left out of the start-to-ready
/// comparison, not back-filled by the next poll.
pub(crate) fn migrate_first_green_at(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "pr_family_outcomes", "first_green_at")? {
        conn.execute_batch("ALTER TABLE pr_family_outcomes ADD COLUMN first_green_at TEXT")?;
    }
    if !table_has_column(conn, "pr_family_outcomes", "green_tracked")? {
        conn.execute_batch("ALTER TABLE pr_family_outcomes ADD COLUMN green_tracked INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

/// A launched execution, as the launch record itself defines one: a model was
/// recorded at the first successful spawn. Driver may already be set from
/// allocation before that launch. `e` is the `work_executions` alias.
const LAUNCHED: &str = "(e.model IS NOT NULL AND e.model != '')";

/// Keep a launched execution (alias `e`) that started at or before the family's
/// merge. `o` is the `pr_family_outcomes` alias. Open families have no cutoff.
const BEFORE_MERGE: &str =
    "(o.merged_at IS NULL OR CAST(COALESCE(e.started_at, e.created_at) AS INTEGER) <= CAST(o.merged_at AS INTEGER))";

/// Open `execution`'s family in the ledger, if this is the family's first launch.
///
/// Called in the transaction that records the execution's first launch, so the
/// row is open the moment the work is known to have started. A no-op when the
/// family already has a row, when another execution of the family has already
/// launched (the family predates the ledger), and when the family's root is not
/// a task (an answer agent's comment, an automation).
pub(crate) fn open_at_first_launch(
    conn: &Connection,
    execution: &WorkExecution,
    driver: &str,
    now: &str,
) -> Result<()> {
    let root = chain_helpers::experiment_family_root(conn, &execution.kind, &execution.work_item_id)?;
    let open: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pr_family_outcomes WHERE work_item_id = ?1)",
        [&root],
        |row| row.get(0),
    )?;
    if open {
        return Ok(());
    }
    // `pr_head_sha` is NULL before a PR is published, which is the usual case at
    // a family's first launch; a row for the root says the task exists at all.
    let Some(head): Option<Option<String>> = conn
        .query_row("SELECT pr_head_sha FROM tasks WHERE id = ?1", [&root], |row| row.get(0))
        .optional()?
    else {
        return Ok(());
    };
    if family_has_earlier_launch(conn, &root, &execution.id)? {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO pr_family_outcomes (work_item_id, opened_at, first_driver, baseline_head, green_tracked)
         VALUES (?1, ?2, ?3, ?4, 1)",
        params![root, now, driver, head],
    )?;
    Ok(())
}

/// Idempotently stamp the family's merge time; a no-op for a family with no row.
/// Called wherever the Sol ledger's merge is: the merge poller, and the worker
/// completion that finds its PR already merged.
pub(crate) fn record_merge(conn: &Connection, work_item_id: &str, now: &str) -> Result<()> {
    ledger_record_merge(conn, "pr_family_outcomes", work_item_id, now)
}

/// Record only the first head published after the family's first launch, and
/// that head's first terminal CI result. A later head or a CI rerun cannot turn
/// a failed first attempt into a success, and the head that existed at the first
/// launch never counts. Two primary-key updates for a family with no row.
pub(crate) fn observe_ci(conn: &Connection, item: &str, head: Option<&str>, state: &str) -> Result<()> {
    ledger_observe_ci(conn, "pr_family_outcomes", item, head, state)
}

/// Stamp the first moment the family was ready for review: CI observed green
/// on a head published after the family's first launch, *and* the family
/// satisfies the same conditions the board's ready-for-review flag requires
/// (`review_section::is_ready_ignoring_mergeability` plus a `mergeable` PR):
/// the root is `in_review` with a PR, is not blocked, and has no revision that
/// can still change the PR (`todo`, `active` or `blocked`). A green CI while the
/// worker is still running, or while a revision is open, is not readiness.
///
/// Readiness is derived when the board is read and never stored, so this is
/// evaluated at every PR poll: the stamp lands on the first poll that sees the
/// family ready, which is at most one poll interval after readiness began. A
/// head that existed at the first launch never counts, a later poll does not
/// move the stamp, and a family opened before `green_tracked` existed is never
/// stamped. A no-op for a family with no row. `mergeable` is the mergeability
/// the poll is about to store.
pub(crate) fn observe_green(
    conn: &Connection,
    item: &str,
    head: Option<&str>,
    state: &str,
    mergeable: &str,
    now: &str,
) -> Result<()> {
    let Some(head) = head else { return Ok(()) };
    if state != "success" || !mergeable.eq_ignore_ascii_case("mergeable") {
        return Ok(());
    }
    let root = chain_helpers::chain_root(conn, item)?;
    conn.execute(
        "UPDATE pr_family_outcomes SET first_green_at = ?3
         WHERE work_item_id = ?1 AND first_green_at IS NULL AND green_tracked = 1
           AND ?2 IS NOT baseline_head
           AND EXISTS (
               SELECT 1 FROM tasks t
               WHERE t.id = ?1 AND t.deleted_at IS NULL AND t.status = 'in_review'
                 AND t.pr_url IS NOT NULL AND t.blocked_reason IS NULL
           )
           AND NOT EXISTS (
               WITH RECURSIVE open_revisions(id) AS (
                   SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision' AND deleted_at IS NULL
                   UNION
                   SELECT c.id FROM tasks c JOIN open_revisions r ON c.parent_task_id = r.id
                   WHERE c.kind = 'revision' AND c.deleted_at IS NULL
               )
               SELECT 1 FROM tasks r JOIN open_revisions o ON o.id = r.id
               WHERE r.status IN ('todo', 'active', 'blocked')
           )",
        params![root, head, now],
    )?;
    Ok(())
}

/// Stamp merge on `table` (`pr_family_outcomes` or `sol_pr_outcomes`).
pub(crate) fn ledger_record_merge(conn: &Connection, table: &'static str, work_item_id: &str, now: &str) -> Result<()> {
    debug_assert_outcome_ledger(table);
    let root = chain_helpers::chain_root(conn, work_item_id)?;
    conn.execute(
        &format!("UPDATE {table} SET merged_at = COALESCE(merged_at, ?2) WHERE work_item_id = ?1"),
        params![root, now],
    )?;
    Ok(())
}

/// Record the first post-baseline head and that head's first terminal CI on `table`.
pub(crate) fn ledger_observe_ci(
    conn: &Connection,
    table: &'static str,
    item: &str,
    head: Option<&str>,
    state: &str,
) -> Result<()> {
    debug_assert_outcome_ledger(table);
    let Some(head) = head else { return Ok(()) };
    ledger_pin_first_head(conn, table, item, head)?;
    let root = chain_helpers::chain_root(conn, item)?;
    conn.execute(
        &format!(
            "UPDATE {table} SET first_ci = ?3
             WHERE work_item_id = ?1 AND first_ci IS NULL AND first_head = ?2 AND ?3 IN ('success', 'fail')"
        ),
        params![root, head, state],
    )?;
    Ok(())
}

/// Pin `head` as the family's first published head when none is pinned yet and
/// it is not the head that existed at the first launch. Idempotent.
pub(crate) fn ledger_pin_first_head(conn: &Connection, table: &'static str, item: &str, head: &str) -> Result<()> {
    debug_assert_outcome_ledger(table);
    let root = chain_helpers::chain_root(conn, item)?;
    conn.execute(
        &format!(
            "UPDATE {table}
             SET first_head = COALESCE(first_head, CASE WHEN ?2 IS NOT baseline_head THEN ?2 END)
             WHERE work_item_id = ?1 AND first_ci IS NULL"
        ),
        params![root, head],
    )?;
    Ok(())
}

fn debug_assert_outcome_ledger(table: &str) {
    debug_assert!(
        matches!(table, "pr_family_outcomes" | "sol_pr_outcomes"),
        "outcome ledger table must be a known identifier, got {table:?}"
    );
}

/// The review-family walk down from the owners `owners_sql` selects: the
/// `roots(task_id, cycle_root_id)` relation of every family member, tombstoned
/// revisions included. `owners_sql` is the body of an `IN (...)` list of root ids.
pub(crate) fn family_cte(owners_sql: &str) -> String {
    format!(
        "{}, roots AS (SELECT DISTINCT id AS task_id, root AS cycle_root_id FROM family)",
        review_badge::review_family_cte(owners_sql, review_badge::ReviewKey::Owner)
    )
}

/// `family_cte` over the families named by the JSON array bound as `?1`.
fn family_cte_of_bound_roots() -> String {
    family_cte("SELECT value FROM json_each(?1)")
}

/// Keep both correlated alternatives on the indexed execution owner column.
/// Mixing t.id and e.work_item_id here scans tasks and probes their executions for every repair.
#[cfg(test)]
fn fallback_counts_sql() -> String {
    format!("{} {}", family_cte_of_bound_roots(), fallback_counts_body("roots"))
}

fn fallback_counts_body(roots_source: &str) -> String {
    format!(
        "SELECT roots.cycle_root_id, COUNT(DISTINCT r.id)
             FROM {roots_source} roots JOIN ci_remediations r ON r.work_item_id = roots.task_id
             WHERE EXISTS (SELECT 1 FROM work_executions e JOIN tasks t ON t.id = e.work_item_id
                 WHERE (e.work_item_id = r.revision_task_id OR (e.work_item_id = r.work_item_id AND e.kind = 'ci_remediation'))
                 AND json_valid(e.experiment_arms)
                 AND json_extract(e.experiment_arms, '$.ci_fix_detailed_brief') = 'treatment')
             AND CASE WHEN json_valid(r.failure_detail) THEN COALESCE(json_extract(r.failure_detail, '$.ok'), 0) ELSE 0 END != 1
             GROUP BY roots.cycle_root_id"
    )
}

const TEMP_ALL_ROOTS: &str = "temp._family_roots";
const TEMP_METRIC_ROOTS: &str = "temp._metric_roots";

fn populate_temp_family_roots(conn: &Connection, roots: &[&str]) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp._family_roots;
         DROP TABLE IF EXISTS temp._metric_roots;
         CREATE TEMP TABLE _family_roots (
             task_id TEXT NOT NULL,
             cycle_root_id TEXT NOT NULL,
             PRIMARY KEY (task_id, cycle_root_id)
         ) WITHOUT ROWID;",
    )?;
    if roots.is_empty() {
        return Ok(());
    }
    let ids = query_ensure::id_array(roots);
    conn.execute(
        &format!(
            "{} INSERT INTO temp._family_roots(task_id, cycle_root_id)
             SELECT task_id, cycle_root_id FROM roots",
            family_cte_of_bound_roots()
        ),
        [&ids],
    )?;
    Ok(())
}

fn drop_temp_family_roots(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp._metric_roots;
         DROP TABLE IF EXISTS temp._family_roots;",
    )?;
    Ok(())
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LedgerFamily {
    product_id: Option<String>,
    product_name: Option<String>,
    exclusion: Option<String>,
    root: String,
    opened_at_epoch_s: Option<i64>,
    first_driver: Option<String>,
    first_ci: Option<bool>,
    merged_at: Option<String>,
    first_green_at_epoch_s: Option<i64>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record a terminal required-CI result (`success` or `fail`) a worker
    /// observed for `head` through `boss pr checks`. Feeds the same ledger as the
    /// merge poller, so the family's first CI does not depend on which path sees
    /// the first head's result first. Only the family's first head counts.
    pub fn record_family_ci_observation(&self, work_item_id: &str, head: &str, state: &str) -> Result<()> {
        let conn = self.connect()?;
        observe_ci(&conn, work_item_id, Some(head), state)
    }

    /// Pin `head` as the family's first published head at publication, for every
    /// arm and independent of the work-item-history display flag, so a fix
    /// pushed while the worker is still live never replaces it. Idempotent; a
    /// no-op for a family with no ledger row.
    pub fn pin_family_first_head(&self, work_item_id: &str, head: &str) -> Result<()> {
        let conn = self.connect()?;
        ledger_pin_first_head(&conn, "pr_family_outcomes", work_item_id, head)
    }

    /// Whether `head` is the family's pinned first head and its first CI result is
    /// still unrecorded.
    pub fn family_first_ci_pending(&self, work_item_id: &str, head: &str) -> Result<bool> {
        let conn = self.connect()?;
        let root = chain_helpers::chain_root(&conn, work_item_id)?;
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pr_family_outcomes
                            WHERE work_item_id = ?1 AND first_head = ?2 AND first_ci IS NULL)",
            params![root, head],
            |row| row.get(0),
        )?)
    }

    /// Open families with a pinned first head whose first CI result is still
    /// unrecorded, as `(work_item_id, pr_url, first_head)`. What the engine
    /// re-arms its first-CI watch from after a restart.
    pub fn family_first_ci_unresolved(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT o.work_item_id, root.pr_url, o.first_head
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             WHERE o.first_head IS NOT NULL AND o.first_ci IS NULL AND o.merged_at IS NULL
               AND NULLIF(root.pr_url, '') IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Creation time of the first run ever launched with a treatment or control
    /// arm for `experiment`. `None` when no such launch was recorded. An arm
    /// later rewritten to `stopped` still counts: only those two become it.
    pub fn experiment_first_launch_epoch_s(&self, experiment: &str) -> Result<Option<i64>> {
        let conn = self.connect()?;
        // Walks runs oldest first and stops at the first match, so the cost does
        // not grow with everything launched since. It does grow with history
        // before the launch: every older run is scanned and its execution read,
        // and a key with no launch scans them all, on every call. A join would
        // let SQLite build a filter from every execution first; the scalar
        // subquery does not.
        Ok(conn
            .query_row(
                "SELECT CAST(wr.created_at AS INTEGER)
                 FROM work_runs wr INDEXED BY work_runs_created_at_idx
                 WHERE (SELECT CASE WHEN json_valid(we.experiment_arms)
                                    THEN json_extract(we.experiment_arms, '$.' || ?1) END
                        FROM work_executions we WHERE we.id = wr.execution_id) IN ('treatment', 'control', 'stopped')
                 ORDER BY CAST(wr.created_at AS INTEGER), wr.id
                 LIMIT 1",
                [experiment],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Runs in the requested window with recorded launch arms and eligibility,
    /// independent of PR publication or the family opening date.
    pub fn experiment_event_records(
        &self,
        experiment: &str,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Vec<ExperimentEventRecord>> {
        let conn = self.connect()?;
        let mut records = read_experiment_event_records_on_conn(&conn, experiment, since, until)?;
        drop(conn);
        crate::cost_report_db::fill_resolved_cost_drivers(self, records.iter_mut().map(|event| &mut event.run));
        Ok(records)
    }

    /// Read both family outcomes and experiment event records for one experiment
    /// in a single read transaction, sharing the `work_runs` read for all-time
    /// queries.
    pub fn experiment_comparison_records(
        &self,
        experiment: &str,
        since_epoch_s: Option<i64>,
        until_epoch_s: Option<i64>,
    ) -> Result<(Vec<FamilyOutcomeRecord>, Vec<ExperimentEventRecord>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let mut ci_runs = Vec::new();
        let mut events = Vec::new();
        let mut records = read_family_outcomes_impl(
            &tx,
            Some(experiment),
            since_epoch_s,
            until_epoch_s,
            &mut ci_runs,
            Some(&mut events),
        )?;
        attach_ci_repair_and_fallbacks(&tx, &mut records)?;
        attach_experiment_facts(&tx, &mut records)?;
        crate::provider_credits::attach_family_record_credits(&tx, &mut records, &mut events)?;
        drop_temp_family_roots(&tx)?;
        tx.commit()?;
        drop(conn);
        self.attach_ci_fix_run_tokens(&mut records, ci_runs);
        crate::cost_report_db::fill_resolved_cost_drivers(
            self,
            records
                .iter_mut()
                .flat_map(|family| family.runs.iter_mut().chain(family.post_merge_runs.iter_mut()))
                .chain(events.iter_mut().map(|event| &mut event.run)),
        );
        Ok((records, events))
    }

    /// Load canonical family enrolment evidence for the given family roots.
    /// `launch_arms` is deliberately read without
    /// the execution-start window: every launch up to the family's merge counts,
    /// including launches before the window, so family eligibility and
    /// arm-consistency are the same rules the family outcomes report uses.
    ///
    /// Roots with no `pr_family_outcomes` row have no launch history to read
    /// and are omitted; callers treat a missing record as not recorded.
    pub fn experiment_family_enrolment_records(
        &self,
        experiment: &str,
        family_roots: &[&str],
    ) -> Result<Vec<FamilyEnrolmentRecord>> {
        if family_roots.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connect()?;
        let requested: BTreeSet<String> = family_roots.iter().map(|root| (*root).to_owned()).collect();
        let requested_refs: Vec<&str> = requested.iter().map(String::as_str).collect();
        let first_drivers: HashMap<String, Option<String>> = conn
            .prepare(
                "SELECT work_item_id, first_driver FROM pr_family_outcomes
                 WHERE work_item_id IN (SELECT value FROM json_each(?1))",
            )?
            .query_map([query_ensure::id_array(&requested_refs)], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if first_drivers.is_empty() {
            return Ok(Vec::new());
        }
        let root_refs: Vec<&str> = first_drivers.keys().map(String::as_str).collect();
        // The family report's own set-based read: one roots table shared by the
        // launch scan, rather than re-deriving the family tree per statement.
        populate_temp_family_roots(&conn, &root_refs)?;
        let launch_arms = read_launch_arms_from_temp(&conn, experiment);
        let _ = drop_temp_family_roots(&conn);
        let mut launch_arms = launch_arms?.arms;
        Ok(first_drivers
            .into_iter()
            .map(|(root, first_driver)| FamilyEnrolmentRecord {
                launch_arms: launch_arms.remove(&root).unwrap_or_default(),
                family_root: root,
                first_driver,
            })
            .collect())
    }

    /// Every PR family in the ledger as outcome facts, oldest first.
    ///
    /// Optional `since_epoch_s` / `until_epoch_s` bound the family's first
    /// launch (`opened_at`) to the half-open interval
    /// `[since_epoch_s, until_epoch_s)`. Omitting both reads all-time.
    ///
    /// With `experiment`, every family in the window is returned with what
    /// each launched execution up to merge recorded for that experiment
    /// (`FamilyOutcomeRecord::launch_arms`); the arms are read, not judged, so
    /// mixed, stopped, not-enrolled and not-recorded families all come back
    /// for the builder to count. Metric and run queries are still skipped for
    /// families that never recorded the experiment. Without `experiment`,
    /// every family is read with empty `launch_arms`.
    ///
    /// With `experiment`, ledger families whose root has no PR or was deleted
    /// are returned with `exclusion` set to `no_pr` or `deleted` and carry no
    /// run or metric data. Without `experiment`, those families are omitted.
    /// Everything comes from one read transaction, so the figures describe a
    /// single moment.
    pub fn family_outcome_records(
        &self,
        experiment: Option<&str>,
        since_epoch_s: Option<i64>,
        until_epoch_s: Option<i64>,
    ) -> Result<Vec<FamilyOutcomeRecord>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let mut ci_runs = Vec::new();
        let mut records = read_family_outcomes_impl(&tx, experiment, since_epoch_s, until_epoch_s, &mut ci_runs, None)?;
        attach_ci_repair_and_fallbacks(&tx, &mut records)?;
        if experiment.is_some() {
            attach_experiment_facts(&tx, &mut records)?;
        }
        crate::provider_credits::attach_family_record_credits(&tx, &mut records, &mut [])?;
        drop_temp_family_roots(&tx)?;
        tx.commit()?;
        drop(conn);
        self.attach_ci_fix_run_tokens(&mut records, ci_runs);
        crate::cost_report_db::fill_resolved_cost_drivers(
            self,
            records
                .iter_mut()
                .flat_map(|family| family.runs.iter_mut().chain(family.post_merge_runs.iter_mut())),
        );
        Ok(records)
    }

    fn attach_ci_fix_run_tokens(&self, records: &mut [FamilyOutcomeRecord], mut ci_runs: Vec<CiFixRunRow>) {
        if ci_runs.is_empty() {
            return;
        }
        let mut unresolved_ids: Vec<&str> = ci_runs
            .iter()
            .filter(|row| {
                row.driver.as_deref().is_none_or(str::is_empty)
                    && !row
                        .execution_id
                        .starts_with(coordinator_usage::COORDINATOR_EXECUTION_ID_PREFIX)
                    && !row
                        .execution_id
                        .starts_with(boss_protocol::BG_COORDINATOR_EXECUTION_ID_PREFIX)
            })
            .map(|row| row.execution_id.as_str())
            .collect();
        if !unresolved_ids.is_empty() {
            unresolved_ids.sort_unstable();
            unresolved_ids.dedup();
            if let Ok(resolved) = self.get_execution_driver_slugs_lenient(&unresolved_ids) {
                for row in &mut ci_runs {
                    if row.driver.as_deref().is_none_or(str::is_empty)
                        && let Some(Some(slug)) = resolved.get(&row.execution_id)
                        && !slug.is_empty()
                    {
                        row.driver = Some(slug.clone());
                    }
                }
            }
        }
        let mut tokens_by_root: HashMap<String, Vec<i64>> = HashMap::new();
        for row in ci_runs {
            let tokens = boss_usage_report::normalise_run_tokens(row.driver.as_deref(), row.tokens);
            if tokens.is_measured() {
                tokens_by_root
                    .entry(row.family_root)
                    .or_default()
                    .push(tokens.known_total());
            }
        }
        for family in records {
            if let Some(tokens) = tokens_by_root.remove(&family.family_root) {
                family.ci_fix_run_tokens = tokens;
            }
        }
    }
}

/// What only an experiment comparison reads, shared by both family readers.
fn attach_experiment_facts(conn: &Connection, records: &mut [FamilyOutcomeRecord]) -> Result<()> {
    // The family ledger already records observed merges. Only unmerged
    // families need the terminal-disposition lookup; rereading merged roots
    // duplicates work across the full historical cohort.
    let roots: Vec<_> = records
        .iter()
        .filter(|record| !record.merged)
        .map(|record| record.family_root.as_str())
        .collect();
    let mut outcomes = crate::cost_report_db::attribution::root_pr_outcomes(conn, &roots)?;
    for record in records.iter_mut() {
        record.pr_outcome = if record.merged {
            Some("merged".to_owned())
        } else {
            outcomes.remove(&record.family_root)
        };
    }
    escape_signals::attach(conn, records, boss_engine_utils::epoch_time::now_epoch_secs())?;
    crate::cost_report_db::attribution::fill_family_review_rounds(conn, records)
}

fn attach_ci_repair_and_fallbacks(conn: &Connection, records: &mut [FamilyOutcomeRecord]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let roots: Vec<_> = records.iter().map(|f| f.family_root.as_str()).collect();
    let mut repair_totals = crate::ci_repair_outcomes::read_totals_for_roots(conn, &roots)?;
    let mut fallbacks: HashMap<String, u64> = conn
        .prepare(&fallback_counts_body(TEMP_ALL_ROOTS))?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for family in records {
        let totals = repair_totals.remove(&family.family_root).unwrap_or_default();
        family.ci_fix_succeeded = totals.next_ci_green;
        family.ci_fix_attempts = totals.next_ci_green + totals.next_ci_red;
        family.ci_fix_run_wall_ms = totals.elapsed_ms;
        family.ci_fix_bandaid_detected = totals.bandaid_detected;
        family.ci_fix_bandaid_measured = totals.bandaid_detected + totals.bandaid_not_detected;
        family.ci_fix_bandaid_unavailable = totals.bandaid_unavailable;
        family.ci_fix_unobserved = totals.next_ci_unobserved;
        family.ci_fix_retriggers = totals.excluded_retrigger;
        family.ci_fix_rebases = totals.excluded_rebase;
        family.ci_fix_no_push = totals.excluded_no_push;
        family.ci_fix_fallbacks = fallbacks.remove(&family.family_root).unwrap_or(0);
    }
    Ok(())
}

fn read_experiment_event_records_on_conn(
    conn: &Connection,
    experiment: &str,
    since: Option<i64>,
    until: Option<i64>,
) -> Result<Vec<ExperimentEventRecord>> {
    let mut clauses = vec!["we.experiment_arms IS NOT NULL"];
    let mut bound: Vec<i64> = Vec::new();
    if let Some(since_epoch_s) = since {
        clauses.push("CAST(wr.created_at AS INTEGER) >= ?");
        bound.push(since_epoch_s);
    }
    if let Some(until_epoch_s) = until {
        clauses.push("CAST(wr.created_at AS INTEGER) < ?");
        bound.push(until_epoch_s);
    }
    let where_sql = clauses.join(" AND ");
    let mut stmt = conn.prepare(&format!(
        "SELECT {COST_RECORD_COLUMNS},
                m.role,
                t.created_via,
                we.experiment_arms,
                wr.experiment_matches
         FROM work_runs wr
         JOIN work_executions we ON we.id = wr.execution_id
         LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)
         LEFT JOIN pr_review_batch_members m ON m.execution_id = we.id
         WHERE {where_sql}"
    ))?;
    let mut records = stmt
        .query_map(rusqlite::params_from_iter(bound), |row| {
            let run = map_staged_cost_run_record(row)?;
            let arms = row.get_ref(30)?.as_str_or_null()?;
            let measurement = row.get_ref(31)?.as_str_or_null()?;
            let (experiment_matches, investigation_routing) = measurement
                .map(execution_launch_config::parse_run_experiment_matches)
                .unwrap_or((None, None));
            Ok(ExperimentEventRecord {
                run,
                arm: arms
                    .and_then(|text| execution_launch_config::parse_arm_for_experiment(text, experiment))
                    .flatten()
                    .map(str::to_owned),
                experiment_matches,
                investigation_routing,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (run, arms) in crate::utility_call_usage::query_armed_utility_calls(conn, since, until)? {
        records.push(ExperimentEventRecord {
            arm: execution_launch_config::parse_arm_for_experiment(&arms, experiment)
                .flatten()
                .map(str::to_owned),
            run,
            experiment_matches: None,
            investigation_routing: None,
        });
    }
    records.sort_by(|a, b| (a.run.created_at_epoch_s, &a.run.run_id).cmp(&(b.run.created_at_epoch_s, &b.run.run_id)));
    Ok(records)
}

fn map_ledger_family(row: &rusqlite::Row<'_>) -> rusqlite::Result<LedgerFamily> {
    let opened_at: String = row.get(1)?;
    Ok(LedgerFamily {
        root: row.get(0)?,
        opened_at_epoch_s: opened_at.parse::<i64>().ok(),
        first_driver: row.get(2)?,
        first_ci: row.get::<_, Option<String>>(3)?.map(|state| state == "success"),
        merged_at: row.get(4)?,
        first_green_at_epoch_s: row.get::<_, Option<String>>(5)?.and_then(|at| at.parse::<i64>().ok()),
        exclusion: row.get(6)?,
        product_id: row.get(7)?,
        product_name: row.get(8)?,
    })
}

fn read_family_outcomes_impl(
    conn: &Connection,
    experiment: Option<&str>,
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
    ci_runs: &mut Vec<CiFixRunRow>,
    events_out: Option<&mut Vec<ExperimentEventRecord>>,
) -> Result<Vec<FamilyOutcomeRecord>> {
    let families: Vec<LedgerFamily> = conn
        .prepare(
            "SELECT o.work_item_id, o.opened_at, o.first_driver, o.first_ci, o.merged_at, o.first_green_at,
                    CASE WHEN root.deleted_at IS NOT NULL THEN 'deleted'
                         WHEN root.pr_url IS NULL THEN 'no_pr' END, root.product_id, product.name
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             LEFT JOIN products product ON product.id = root.product_id
             WHERE (?1 IS NULL OR CAST(o.opened_at AS INTEGER) >= ?1)
               AND (?2 IS NULL OR CAST(o.opened_at AS INTEGER) < ?2)
             ORDER BY CAST(o.opened_at AS INTEGER), o.work_item_id",
        )?
        .query_map(params![since_epoch_s, until_epoch_s], map_ledger_family)?
        .collect::<rusqlite::Result<_>>()?;
    // Non-experiment callers retain the published, live PR population.
    let families: Vec<LedgerFamily> = families
        .into_iter()
        .filter(|f| experiment.is_some() || f.exclusion.is_none())
        .collect();
    read_family_outcomes_for_ledger(
        conn,
        families,
        experiment,
        (since_epoch_s, until_epoch_s),
        true,
        ci_runs,
        events_out,
    )
}

/// Read family outcomes for a specific set of `roots`, optionally skipping
/// merged-family run loading when the caller does not consume `runs`.
pub(crate) fn read_family_outcomes_for_roots(
    conn: &Connection,
    roots: &[&str],
    include_runs: bool,
) -> Result<Vec<FamilyOutcomeRecord>> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let ids = query_ensure::id_array(roots);
    let families: Vec<LedgerFamily> = conn
        .prepare(
            "SELECT o.work_item_id, o.opened_at, o.first_driver, o.first_ci, o.merged_at, o.first_green_at,
                    CASE WHEN root.deleted_at IS NOT NULL THEN 'deleted'
                         WHEN root.pr_url IS NULL THEN 'no_pr' END, root.product_id, product.name
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             LEFT JOIN products product ON product.id = root.product_id
             WHERE o.work_item_id IN (SELECT value FROM json_each(?1))
             ORDER BY CAST(o.opened_at AS INTEGER), o.work_item_id",
        )?
        .query_map([&ids], map_ledger_family)?
        .collect::<rusqlite::Result<_>>()?;
    let result =
        read_family_outcomes_for_ledger(conn, families, None, (None, None), include_runs, &mut Vec::new(), None);
    let _ = drop_temp_family_roots(conn);
    result
}

fn read_family_outcomes_for_ledger(
    conn: &Connection,
    families: Vec<LedgerFamily>,
    experiment: Option<&str>,
    (since_epoch_s, until_epoch_s): (Option<i64>, Option<i64>),
    include_runs: bool,
    ci_runs: &mut Vec<CiFixRunRow>,
    events_out: Option<&mut Vec<ExperimentEventRecord>>,
) -> Result<Vec<FamilyOutcomeRecord>> {
    if families.is_empty() {
        if let (Some(exp), Some(events)) = (experiment, events_out) {
            *events = read_experiment_event_records_on_conn(conn, exp, since_epoch_s, until_epoch_s)?;
        }
        return Ok(Vec::new());
    }

    let all_roots: Vec<&str> = families.iter().map(|family| family.root.as_str()).collect();
    populate_temp_family_roots(conn, &all_roots)?;

    let mut launch_arms: HashMap<String, Vec<RecordedLaunchArm>> = HashMap::new();
    let mut settled_roots: HashSet<String> = HashSet::new();
    let metric_roots: Vec<&str> = if let Some(experiment) = experiment {
        let loaded_arms = read_launch_arms_from_temp(conn, experiment)?;
        launch_arms = loaded_arms.arms;
        settled_roots = loaded_arms.settled_roots;
        // Families that never recorded an enrolled arm still come back so the
        // builder counts `not_enrolled`, `not_applicable` and `not_recorded`,
        // but they never enter an arm so they cost the metric/run queries nothing.
        families
            .iter()
            .filter(|family| {
                family.exclusion.is_none()
                    && launch_arms.get(&family.root).is_some_and(|arms| {
                        arms.iter()
                            .any(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value != "not_applicable"))
                    })
            })
            .map(|family| family.root.as_str())
            .collect()
    } else {
        families
            .iter()
            .filter(|family| family.exclusion.is_none())
            .map(|family| family.root.as_str())
            .collect()
    };

    let (
        mut revisions,
        mut ci_fix_revisions,
        mut ci_remediation_execs,
        mut review_batches,
        mut findings,
        mut accepted_reviews,
        mut post_merge_reviews,
        mut post_merge_findings,
        mut followups,
        mut followups_confirmed,
        mut followups_rejected,
        mut runs,
        mut post_merge_runs,
        mut run_experiment_matches,
        mut run_investigation_routing_qualification,
    ) = (
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
    );

    if !metric_roots.is_empty() {
        let ids = query_ensure::id_array(&metric_roots);
        let metric_roots_table = if metric_roots.len() == all_roots.len() {
            TEMP_ALL_ROOTS
        } else {
            conn.execute_batch(
                "DROP TABLE IF EXISTS temp._metric_roots;
                 CREATE TEMP TABLE _metric_roots (
                     task_id TEXT NOT NULL,
                     cycle_root_id TEXT NOT NULL,
                     PRIMARY KEY (task_id, cycle_root_id)
                 ) WITHOUT ROWID;",
            )?;
            conn.execute(
                "INSERT INTO temp._metric_roots(task_id, cycle_root_id)
                 SELECT task_id, cycle_root_id FROM temp._family_roots
                 WHERE cycle_root_id IN (SELECT value FROM json_each(?1))",
                [&ids],
            )?;
            TEMP_METRIC_ROOTS
        };

        let ci_fix_pattern = format!("{CREATED_VIA_CI_FIX_PREFIX}%");
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT roots.cycle_root_id,
                        COUNT(DISTINCT t.id),
                        COUNT(DISTINCT CASE WHEN t.created_via LIKE ?1 THEN t.id END)
                 FROM {metric_roots_table} roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN tasks t ON t.id = roots.task_id AND t.kind = 'revision'
                 WHERE EXISTS (
                     SELECT 1 FROM work_executions e
                     WHERE e.work_item_id = t.id AND {LAUNCHED} AND {BEFORE_MERGE})
                 GROUP BY roots.cycle_root_id"
            ))?;
            for row in stmt.query_map([&ci_fix_pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, u64>(2)?))
            })? {
                let (root, rev_count, ci_fix_count) = row?;
                revisions.insert(root.clone(), rev_count);
                if ci_fix_count > 0 {
                    ci_fix_revisions.insert(root, ci_fix_count);
                }
            }
        }
        ci_remediation_execs = conn
            .prepare(&format!(
                "SELECT roots.cycle_root_id, COUNT(DISTINCT e.id)
                 FROM {metric_roots_table} roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN tasks t ON t.id = roots.task_id
                 JOIN work_executions e ON e.work_item_id = roots.task_id
                 WHERE e.kind = 'ci_remediation'
                   AND NOT (t.kind = 'revision' AND COALESCE(t.created_via, '') LIKE ?1)
                   AND {LAUNCHED} AND {BEFORE_MERGE}
                 GROUP BY roots.cycle_root_id"
            ))?
            .query_map([&ci_fix_pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        review_batches = count_by_family(
            conn,
            "SELECT cycle_root_id, COUNT(*) FROM pr_review_batches
             WHERE phase = 'pre_merge' AND cycle_root_id IN (SELECT value FROM json_each(?1))
             GROUP BY cycle_root_id",
            &ids,
        )?;
        let accepted = review_verdicts::INFORMATIVE_GATE_OUTCOMES
            .iter()
            .map(|outcome| format!("'{outcome}'"))
            .collect::<Vec<_>>()
            .join(",");
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT roots.cycle_root_id, COALESCE(SUM(v.findings_count), 0), COUNT(*)
                 FROM {metric_roots_table} roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN pr_review_verdicts v ON v.work_item_id = roots.task_id
                 WHERE v.gate_outcome IN ({accepted})
                   AND (o.merged_at IS NULL OR CAST(v.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER))
                 GROUP BY roots.cycle_root_id"
            ))?;
            for row in stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, u64>(2)?))
            })? {
                let (root, findings_count, accepted_count) = row?;
                findings.insert(root.clone(), findings_count);
                accepted_reviews.insert(root, accepted_count);
            }
        }
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT b.cycle_root_id, COALESCE(SUM(v.findings_count), 0), COUNT(*)
                 FROM pr_review_batches b
                 JOIN pr_review_verdicts v ON v.batch_id = b.id
                 WHERE b.phase = 'post_merge'
                   AND v.gate_outcome IN ({accepted})
                   AND b.cycle_root_id IN (SELECT value FROM json_each(?1))
                 GROUP BY b.cycle_root_id"
            ))?;
            for row in stmt.query_map([&ids], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, u64>(2)?))
            })? {
                let (root, findings_count, review_count) = row?;
                post_merge_findings.insert(root.clone(), findings_count);
                post_merge_reviews.insert(root, review_count);
            }
        }
        // A post-merge verdict records the follow-up it minted; one tombstoned as an
        // orphan of a superseded verdict does not count. Classify each live
        // follow-up as confirmed (done with a PR, or done without a
        // `no_changes_needed` close), rejected (archived, or closed
        // `no_changes_needed` with no PR), or still open.
        {
            let mut stmt = conn.prepare(
                "SELECT b.cycle_root_id,
                        COUNT(DISTINCT followup.id),
                        COUNT(DISTINCT CASE
                            WHEN followup.status = 'done'
                             AND (
                                 NULLIF(followup.pr_url, '') IS NOT NULL
                                 OR NOT EXISTS (
                                     SELECT 1 FROM work_executions e
                                     WHERE e.work_item_id = followup.id
                                       AND e.run_done_outcome = 'no_changes_needed'
                                 )
                             )
                            THEN followup.id END),
                        COUNT(DISTINCT CASE
                            WHEN followup.status = 'archived'
                              OR (
                                  followup.status = 'done'
                                  AND NULLIF(followup.pr_url, '') IS NULL
                                  AND EXISTS (
                                      SELECT 1 FROM work_executions e
                                      WHERE e.work_item_id = followup.id
                                        AND e.run_done_outcome = 'no_changes_needed'
                                  )
                              )
                            THEN followup.id END)
                 FROM pr_review_batches b
                 JOIN pr_review_verdicts v ON v.batch_id = b.id
                 JOIN tasks followup ON followup.id = v.revision_task_id AND followup.deleted_at IS NULL
                 WHERE b.phase = 'post_merge' AND b.cycle_root_id IN (SELECT value FROM json_each(?1))
                 GROUP BY b.cycle_root_id",
            )?;
            for row in stmt.query_map([&ids], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u64>(3)?,
                ))
            })? {
                let (root, total, confirmed, rejected) = row?;
                followups.insert(root.clone(), total);
                followups_confirmed.insert(root.clone(), confirmed);
                followups_rejected.insert(root, rejected);
            }
        }
        if include_runs {
            let loaded = match (
                experiment,
                events_out,
                since_epoch_s.is_none() && until_epoch_s.is_none(),
            ) {
                (Some(exp), Some(events), true) => {
                    read_family_runs_and_events_shared(conn, metric_roots_table, exp, events)?
                }
                (Some(exp), Some(events), false) => {
                    *events = read_experiment_event_records_on_conn(conn, exp, since_epoch_s, until_epoch_s)?;
                    read_family_runs_from_temp(conn, metric_roots_table, true)?
                }
                _ => read_family_runs_from_temp(conn, metric_roots_table, experiment.is_some())?,
            };
            runs = loaded.runs;
            post_merge_runs = loaded.post_merge_runs;
            run_experiment_matches = loaded.run_experiment_matches;
            run_investigation_routing_qualification = loaded.run_investigation_routing_qualification;
        } else if let (Some(exp), Some(events)) = (experiment, events_out) {
            *events = read_experiment_event_records_on_conn(conn, exp, since_epoch_s, until_epoch_s)?;
        }
        *ci_runs = read_ci_fix_run_metrics(conn, metric_roots_table, &ci_fix_pattern)?;
    } else if let (Some(exp), Some(events)) = (experiment, events_out) {
        *events = read_experiment_event_records_on_conn(conn, exp, since_epoch_s, until_epoch_s)?;
    }

    Ok(families
        .into_iter()
        .map(|family| {
            let root = family.root;
            let merged = family.merged_at.is_some();
            let merged_at_epoch_s = family.merged_at.as_deref().and_then(|s| s.parse::<i64>().ok());
            let ci_fix_loops =
                ci_fix_revisions.remove(&root).unwrap_or(0) + ci_remediation_execs.remove(&root).unwrap_or(0);
            FamilyOutcomeRecord::builder()
                .family_root(&root)
                .maybe_product_id(family.product_id)
                .maybe_product_name(family.product_name)
                .maybe_exclusion(family.exclusion)
                .maybe_opened_at_epoch_s(family.opened_at_epoch_s)
                .maybe_first_driver(family.first_driver)
                .launch_arms(launch_arms.remove(&root).unwrap_or_default())
                .has_terminal_execution(settled_roots.contains(&root))
                .merged(merged)
                .maybe_merged_at_epoch_s(merged_at_epoch_s)
                .maybe_first_ci(family.first_ci)
                .maybe_first_green_at_epoch_s(family.first_green_at_epoch_s)
                .ci_fix_loops(ci_fix_loops)
                .revisions(revisions.remove(&root).unwrap_or(0))
                .review_batches(review_batches.remove(&root).unwrap_or(0))
                .findings(findings.remove(&root).unwrap_or(0))
                .accepted_reviews(accepted_reviews.remove(&root).unwrap_or(0))
                .post_merge_reviews(post_merge_reviews.remove(&root).unwrap_or(0))
                .post_merge_findings(post_merge_findings.remove(&root).unwrap_or(0))
                .followups(followups.remove(&root).unwrap_or(0))
                .post_merge_followups_confirmed(followups_confirmed.remove(&root).unwrap_or(0))
                .post_merge_followups_rejected(followups_rejected.remove(&root).unwrap_or(0))
                .runs(runs.remove(&root).unwrap_or_default())
                .post_merge_runs(post_merge_runs.remove(&root).unwrap_or_default())
                .run_experiment_matches(run_experiment_matches.remove(&root).unwrap_or_default())
                .run_investigation_routing_qualification(
                    run_investigation_routing_qualification
                        .remove(&root)
                        .unwrap_or_default(),
                )
                .build()
        })
        .collect())
}

/// Run a `(family root, count)` query with the family roots bound as `?1`.
fn count_by_family(conn: &Connection, sql: &str, ids: &str) -> Result<HashMap<String, u64>> {
    Ok(conn
        .prepare(sql)?
        .query_map([ids], |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

struct LoadedLaunchArms {
    arms: HashMap<String, Vec<RecordedLaunchArm>>,
    settled_roots: HashSet<String>,
}

/// For each family in `temp._family_roots`, what every launched execution of
/// the family recorded for `experiment` up to the family's merge, and whether
/// at least one such execution has reached a terminal status.
fn read_launch_arms_from_temp(conn: &Connection, experiment: &str) -> Result<LoadedLaunchArms> {
    let task_join = task_execution_join("e");
    let guide_join = guide_execution_join("e");
    let mut stmt = conn.prepare(&format!(
        "SELECT roots.cycle_root_id, e.experiment_arms, e.id,
                CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), e.status
         FROM {TEMP_ALL_ROOTS} roots
         JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
         {task_join}
         WHERE {LAUNCHED} AND {BEFORE_MERGE}
         UNION ALL
         SELECT roots.cycle_root_id, e.experiment_arms, e.id,
                CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), e.status
         FROM {TEMP_ALL_ROOTS} roots
         JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
         {guide_join}
         WHERE {LAUNCHED} AND {BEFORE_MERGE}"
    ))?;
    let mut per_family: HashMap<String, Vec<(i64, String, RecordedLaunchArm)>> = HashMap::new();
    let mut settled_roots: HashSet<String> = HashSet::new();
    let rows = stmt.query_map([], |row| {
        let root: String = row.get(0)?;
        let arm = match row.get_ref(1)?.as_str_or_null()? {
            None => RecordedLaunchArm::NotRecorded,
            Some(text) => match execution_launch_config::parse_arm_for_experiment(text, experiment) {
                None => RecordedLaunchArm::NotRecorded,
                Some(None) => RecordedLaunchArm::NotEnrolled,
                Some(Some(value)) => RecordedLaunchArm::Arm(value.to_owned()),
            },
        };
        let execution_id: String = row.get(2)?;
        let started: i64 = row.get(3)?;
        let is_terminal = row
            .get_ref(4)?
            .as_str_or_null()?
            .and_then(|status| status.parse::<ExecutionStatus>().ok())
            .is_some_and(|status| status.is_terminal());
        Ok((root, started, execution_id, arm, is_terminal))
    })?;
    for row in rows {
        let (root, started, execution_id, arm, is_terminal) = row?;
        if is_terminal {
            settled_roots.insert(root.clone());
        }
        per_family.entry(root).or_default().push((started, execution_id, arm));
    }
    let arms = per_family
        .into_iter()
        .map(|(root, mut launches)| {
            launches.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
            (root, launches.into_iter().map(|(_, _, arm)| arm).collect())
        })
        .collect();
    Ok(LoadedLaunchArms { arms, settled_roots })
}

pub(crate) struct FamilyLaunches {
    pub first_driver: Option<String>,
    pub launches: Vec<LaunchArmSet>,
}

pub(crate) struct LaunchArmSet {
    pub execution_id: String,
    pub started: i64,
    pub arms: Option<std::collections::BTreeMap<String, String>>,
}

impl LaunchArmSet {
    pub(crate) fn arm(&self, key: &str) -> RecordedLaunchArm {
        match &self.arms {
            None => RecordedLaunchArm::NotRecorded,
            Some(set) => match set.get(key) {
                Some(arm) => RecordedLaunchArm::Arm(arm.clone()),
                None => RecordedLaunchArm::NotEnrolled,
            },
        }
    }
}

/// Shared launch population, ledger `first_driver`, and merge cutoff for cost
/// reports and run status, evaluated in one CTE statement.
pub(crate) fn read_launch_arm_sets(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, FamilyLaunches>> {
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = query_ensure::id_array(roots);
    let task_join = task_execution_join("e");
    let guide_join = guide_execution_join("e");
    let mut stmt = conn.prepare(&format!(
        "{} SELECT roots.cycle_root_id, e.experiment_arms, e.id,
                   CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), o.first_driver
         FROM roots
         JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
         {task_join}
         WHERE {LAUNCHED} AND {BEFORE_MERGE}
         UNION ALL
         SELECT roots.cycle_root_id, e.experiment_arms, e.id,
                CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), o.first_driver
         FROM roots
         JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
         {guide_join}
         WHERE {LAUNCHED} AND {BEFORE_MERGE}",
        family_cte_of_bound_roots()
    ))?;
    let rows = stmt.query_map([&ids], |row| {
        let text: Option<String> = row.get(1)?;
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(4)?,
            LaunchArmSet {
                execution_id: row.get(2)?,
                started: row.get(3)?,
                arms: text.as_deref().and_then(execution_launch_config::parse_arm_set),
            },
        ))
    })?;
    let mut families: HashMap<String, FamilyLaunches> = HashMap::new();
    for row in rows {
        let (root, first_driver, launch) = row?;
        let entry = families.entry(root).or_insert_with(|| FamilyLaunches {
            first_driver,
            launches: Vec::new(),
        });
        entry.launches.push(launch);
    }
    for family in families.values_mut() {
        family
            .launches
            .sort_by(|a, b| (a.started, &a.execution_id).cmp(&(b.started, &b.execution_id)));
    }
    Ok(families)
}

/// True when some launched execution of `root`'s family, other than
/// `execution_id`, already exists: a task execution or a review guide. Used so
/// a family that launched before this ledger existed is not opened mid-life.
fn family_has_earlier_launch(conn: &Connection, root: &str, execution_id: &str) -> Result<bool> {
    for join in [task_execution_join("e"), guide_execution_join("e")] {
        let found: bool = conn.query_row(
            &format!(
                "{} SELECT EXISTS (
                    SELECT 1 FROM roots {join}
                    WHERE roots.cycle_root_id = ?1 AND e.id != ?2 AND {LAUNCHED})",
                family_cte("?1")
            ),
            params![root, execution_id],
            |row| row.get(0),
        )?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Joins `roots` to the executions of its tasks, as `alias`.
fn task_execution_join(alias: &str) -> String {
    format!("JOIN work_executions {alias} ON {alias}.work_item_id = roots.task_id")
}

/// Joins `roots` to the review-guide executions of its families, as `alias`: a
/// guide records its owning task independently of source retention.
fn guide_execution_join(alias: &str) -> String {
    format!(
        "JOIN work_executions {alias} ON {alias}.owner_task_id = roots.task_id AND {alias}.kind = 'pr_review_guide'"
    )
}

struct LoadedFamilyRuns {
    runs: HashMap<String, Vec<CostRunRecord>>,
    post_merge_runs: HashMap<String, Vec<CostRunRecord>>,
    run_experiment_matches: HashMap<String, BTreeMap<String, Vec<String>>>,
    run_investigation_routing_qualification: HashMap<String, BTreeMap<String, bool>>,
}

/// Record one run into the family run maps.
fn push_family_run(
    loaded: &mut LoadedFamilyRuns,
    root: String,
    run: CostRunRecord,
    matched: Option<Vec<String>>,
    qualifies: Option<bool>,
    merged_at_s: Option<i64>,
) {
    if let Some(qualifies) = qualifies {
        loaded
            .run_investigation_routing_qualification
            .entry(root.clone())
            .or_default()
            .insert(run.run_id.clone(), qualifies);
    }
    if let Some(matched) = matched {
        loaded
            .run_experiment_matches
            .entry(root.clone())
            .or_default()
            .insert(run.run_id.clone(), matched);
    }
    if merged_at_s.is_some_and(|merged_s| run.created_at_epoch_s > merged_s) {
        loaded.post_merge_runs.entry(root).or_default().push(run);
    } else {
        loaded.runs.entry(root).or_default().push(run);
    }
}

/// Every run of each family in `roots_table`, by family.
///
/// When `include_open_and_post_merge` is false (all-families readout without an
/// experiment), only merged families up to merge are read. When true (reading
/// an experiment), open families' runs up to now and post-merge reviewer runs
/// after merge are also loaded so `--reached-stage` can qualify open families
/// and post-merge experiments and report affected-stage per-run figures without
/// changing per-merged-family totals (post-merge runs are partitioned into
/// `post_merge_runs`).
fn read_family_runs_from_temp(
    conn: &Connection,
    roots_table: &str,
    include_open_and_post_merge: bool,
) -> Result<LoadedFamilyRuns> {
    let mut loaded = LoadedFamilyRuns {
        runs: HashMap::new(),
        post_merge_runs: HashMap::new(),
        run_experiment_matches: HashMap::new(),
        run_investigation_routing_qualification: HashMap::new(),
    };
    let (ledger_filter, run_filter) = if include_open_and_post_merge {
        (
            "",
            "(o.merged_at IS NULL
              OR CAST(wr.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER)
              OR m.role = 'post_merge_reviewer')",
        )
    } else {
        (
            " AND o.merged_at IS NOT NULL",
            "CAST(wr.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER)",
        )
    };
    for join in [task_execution_join("we"), guide_execution_join("we")] {
        let mut stmt = conn.prepare(&format!(
            "SELECT {COST_RECORD_COLUMNS},
                    m.role,
                    t.created_via,
                    wr.experiment_matches,
                    o.merged_at,
                    roots.cycle_root_id
             FROM {roots_table} roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id{ledger_filter}
             {join}
             JOIN work_runs wr ON wr.execution_id = we.id
             LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)
             LEFT JOIN pr_review_batch_members m ON m.execution_id = we.id
             WHERE {run_filter}"
        ))?;
        let rows = stmt.query_map([], |row| {
            let run = map_staged_cost_run_record(row)?;
            let matches_text = row.get_ref(30)?.as_str_or_null()?;
            let (matched, qualifies) = matches_text
                .map(execution_launch_config::parse_run_experiment_matches)
                .unwrap_or((None, None));
            let merged_at_s = row.get_ref(31)?.as_str_or_null()?.and_then(|s| s.parse::<i64>().ok());
            let root: String = row.get(32)?;
            Ok((run, matched, qualifies, merged_at_s, root))
        })?;
        for row in rows {
            let (run, matched, qualifies, merged_at_s, root) = row?;
            push_family_run(&mut loaded, root, run, matched, qualifies, merged_at_s);
        }
    }
    for call in
        crate::utility_call_usage::query_family_utility_calls(conn, roots_table, !include_open_and_post_merge, false)?
    {
        let Some(root) = call.root else { continue };
        // Utility calls are never post-merge reviewers, so a call after merge
        // is outside the family's measured spend.
        if call
            .merged_at_s
            .is_some_and(|merged_s| call.run.created_at_epoch_s > merged_s)
        {
            continue;
        }
        push_family_run(&mut loaded, root, call.run, None, None, call.merged_at_s);
    }
    for family in loaded.runs.values_mut().chain(loaded.post_merge_runs.values_mut()) {
        family.sort_by(|a, b| (a.created_at_epoch_s, &a.run_id).cmp(&(b.created_at_epoch_s, &b.run_id)));
    }
    Ok(loaded)
}

/// Shared all-time read of both per-family runs and experiment event records in
/// a single pass over `work_executions`/`work_runs`.
fn read_family_runs_and_events_shared(
    conn: &Connection,
    roots_table: &str,
    experiment: &str,
    events_out: &mut Vec<ExperimentEventRecord>,
) -> Result<LoadedFamilyRuns> {
    let mut loaded = LoadedFamilyRuns {
        runs: HashMap::new(),
        post_merge_runs: HashMap::new(),
        run_experiment_matches: HashMap::new(),
        run_investigation_routing_qualification: HashMap::new(),
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {COST_RECORD_COLUMNS},
                m.role,
                t.created_via,
                we.experiment_arms,
                wr.experiment_matches,
                r.cycle_root_id,
                o.merged_at
         FROM work_executions we
         JOIN work_runs wr ON wr.execution_id = we.id
         LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)
         LEFT JOIN pr_review_batch_members m ON m.execution_id = we.id
         LEFT JOIN {roots_table} r
           ON r.task_id = COALESCE(CASE WHEN we.kind = 'pr_review_guide' THEN we.owner_task_id END, we.work_item_id)
         LEFT JOIN pr_family_outcomes o ON o.work_item_id = r.cycle_root_id
         WHERE we.experiment_arms IS NOT NULL OR r.cycle_root_id IS NOT NULL"
    ))?;
    let rows = stmt.query_map([], |row| {
        let run = map_staged_cost_run_record(row)?;
        let is_post_merge_reviewer = row.get_ref(28)?.as_str_or_null()? == Some("post_merge_reviewer");
        let arms_ref = row.get_ref(30)?.as_str_or_null()?;
        let has_arms = arms_ref.is_some();
        let arm = arms_ref
            .and_then(|text| execution_launch_config::parse_arm_for_experiment(text, experiment))
            .flatten()
            .map(str::to_owned);
        let matches_ref = row.get_ref(31)?.as_str_or_null()?;
        let (matched, qualifies) = matches_ref
            .map(execution_launch_config::parse_run_experiment_matches)
            .unwrap_or((None, None));
        let root: Option<String> = row.get(32)?;
        let merged_at_s = row.get_ref(33)?.as_str_or_null()?.and_then(|s| s.parse::<i64>().ok());
        Ok((
            run,
            is_post_merge_reviewer,
            has_arms,
            arm,
            matched,
            qualifies,
            root,
            merged_at_s,
        ))
    })?;
    for row in rows {
        let (run, is_post_merge_reviewer, has_arms, arm, matched, qualifies, root, merged_at_s) = row?;
        let include_in_family = root.is_some()
            && match merged_at_s {
                None => true,
                Some(merged_s) => run.created_at_epoch_s <= merged_s || is_post_merge_reviewer,
            };
        if has_arms {
            if include_in_family {
                let root = root.unwrap();
                events_out.push(ExperimentEventRecord {
                    run: run.clone(),
                    arm,
                    experiment_matches: matched.clone(),
                    investigation_routing: qualifies,
                });
                push_family_run(&mut loaded, root, run, matched, qualifies, merged_at_s);
            } else {
                events_out.push(ExperimentEventRecord {
                    run,
                    arm,
                    experiment_matches: matched,
                    investigation_routing: qualifies,
                });
            }
        } else if include_in_family {
            let root = root.unwrap();
            push_family_run(&mut loaded, root, run, matched, qualifies, merged_at_s);
        }
    }
    for call in crate::utility_call_usage::query_family_utility_calls(conn, roots_table, false, true)? {
        let arm = call
            .arms
            .as_deref()
            .and_then(|text| execution_launch_config::parse_arm_for_experiment(text, experiment))
            .flatten()
            .map(str::to_owned);
        let in_family = call.root.is_some()
            && call
                .merged_at_s
                .is_none_or(|merged_s| call.run.created_at_epoch_s <= merged_s);
        if call.arms.is_some() {
            events_out.push(ExperimentEventRecord {
                run: call.run.clone(),
                arm,
                experiment_matches: None,
                investigation_routing: None,
            });
        }
        if let (true, Some(root)) = (in_family, call.root) {
            push_family_run(&mut loaded, root, call.run, None, None, call.merged_at_s);
        }
    }
    for family in loaded.runs.values_mut().chain(loaded.post_merge_runs.values_mut()) {
        family.sort_by(|a, b| (a.created_at_epoch_s, &a.run_id).cmp(&(b.created_at_epoch_s, &b.run_id)));
    }
    events_out
        .sort_by(|a, b| (a.run.created_at_epoch_s, &a.run.run_id).cmp(&(b.run.created_at_epoch_s, &b.run.run_id)));
    Ok(loaded)
}

/// Narrow projection of CI-fix runs for token normalisation after releasing the connection.
struct CiFixRunRow {
    family_root: String,
    execution_id: String,
    driver: Option<String>,
    tokens: boss_usage_report::RunTokens,
}

/// Stored token counts of CI-fix revision runs and `ci_remediation` executions,
/// up to merge (or now for an open PR).
fn read_ci_fix_run_metrics(conn: &Connection, roots_table: &str, ci_fix_pattern: &str) -> Result<Vec<CiFixRunRow>> {
    let mut rows_out = Vec::new();
    let queries = [
        format!(
            "SELECT roots.cycle_root_id, wr.execution_id, e.driver,
                    wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, wr.cache_read_tokens
             FROM {roots_table} roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
             JOIN tasks t ON t.id = roots.task_id AND t.kind = 'revision' AND t.created_via LIKE ?1
             JOIN work_executions e ON e.work_item_id = t.id
             JOIN work_runs wr ON wr.execution_id = e.id
             WHERE {LAUNCHED} AND {BEFORE_MERGE}"
        ),
        format!(
            "SELECT roots.cycle_root_id, wr.execution_id, e.driver,
                    wr.input_tokens, wr.output_tokens, wr.cache_creation_tokens, wr.cache_read_tokens
             FROM {roots_table} roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
             JOIN tasks t ON t.id = roots.task_id
             JOIN work_executions e ON e.work_item_id = roots.task_id
             JOIN work_runs wr ON wr.execution_id = e.id
             WHERE e.kind = 'ci_remediation'
               AND NOT (t.kind = 'revision' AND COALESCE(t.created_via, '') LIKE ?1)
               AND {LAUNCHED} AND {BEFORE_MERGE}"
        ),
    ];
    for sql in queries {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([ci_fix_pattern], |row| {
            Ok(CiFixRunRow {
                family_root: row.get(0)?,
                execution_id: row.get(1)?,
                driver: row.get(2)?,
                tokens: boss_usage_report::RunTokens {
                    input: row.get(3)?,
                    output: row.get(4)?,
                    cache_creation: row.get(5)?,
                    cache_read: row.get(6)?,
                },
            })
        })?;
        for row in rows {
            rows_out.push(row?);
        }
    }
    Ok(rows_out)
}

#[cfg(test)]
#[path = "family_outcomes_tests.rs"]
mod tests;

// Production-cardinality fixture: ignored in `:work_db_test`, run by `:work_db_scale_test`.
#[cfg(test)]
#[path = "family_outcomes_scale_tests.rs"]
mod scale_tests;
