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

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::cost_report_db::{COST_RECORD_COLUMNS, map_cost_run_record, map_staged_cost_run_record};
use crate::schema_init::table_has_column;
use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord, RecordedLaunchArm};
use boss_protocol::CREATED_VIA_CI_FIX_PREFIX;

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

/// A launched execution, as the launch record itself defines one: a driver or a
/// model was recorded. `e` is the `work_executions` alias.
const LAUNCHED: &str = "(e.driver IS NOT NULL OR e.model IS NOT NULL)";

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
    let root = chain_helpers::chain_root(conn, item)?;
    conn.execute(
        &format!(
            "UPDATE {table}
             SET first_head = COALESCE(first_head, CASE WHEN ?2 IS NOT baseline_head THEN ?2 END)
             WHERE work_item_id = ?1 AND first_ci IS NULL"
        ),
        params![root, head],
    )?;
    conn.execute(
        &format!(
            "UPDATE {table} SET first_ci = ?3
             WHERE work_item_id = ?1 AND first_ci IS NULL AND first_head = ?2 AND ?3 IN ('success', 'fail')"
        ),
        params![root, head, state],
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
fn fallback_counts_sql() -> String {
    format!(
        "{} SELECT roots.cycle_root_id, COUNT(DISTINCT r.id)
             FROM roots JOIN ci_remediations r ON r.work_item_id = roots.task_id
             WHERE EXISTS (SELECT 1 FROM work_executions e JOIN tasks t ON t.id = e.work_item_id
                 WHERE (e.work_item_id = r.revision_task_id OR (e.work_item_id = r.work_item_id AND e.kind = 'ci_remediation'))
                 AND json_valid(e.experiment_arms)
                 AND json_extract(e.experiment_arms, '$.ci_fix_detailed_brief') = 'treatment')
             AND CASE WHEN json_valid(r.failure_detail) THEN COALESCE(json_extract(r.failure_detail, '$.ok'), 0) ELSE 0 END != 1
             GROUP BY roots.cycle_root_id",
        family_cte_of_bound_roots()
    )
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LedgerFamily {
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
    /// Runs in the requested window with recorded launch arms and eligibility,
    /// independent of PR publication or the family opening date.
    pub fn experiment_event_records(
        &self,
        experiment: &str,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Vec<boss_engine_storage_values::ExperimentEventRecord>> {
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
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COST_RECORD_COLUMNS},
             (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id) AS review_role,
             t.created_via, we.experiment_arms, wr.experiment_matches
             FROM work_runs wr JOIN work_executions we ON we.id = wr.execution_id
             LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)
             WHERE {where_sql}
             ORDER BY CAST(wr.created_at AS INTEGER), wr.id"
        ))?;
        let mut records = stmt
            .query_map(rusqlite::params_from_iter(bound), |row| {
                let arms: Option<String> = row.get("experiment_arms")?;
                let measurement: Option<String> = row.get("experiment_matches")?;
                Ok(boss_engine_storage_values::ExperimentEventRecord {
                    run: map_staged_cost_run_record(row)?,
                    arm: arms
                        .as_deref()
                        .and_then(execution_launch_config::parse_arm_set)
                        .and_then(|set| set.get(experiment).cloned()),
                    experiment_matches: measurement
                        .as_deref()
                        .and_then(execution_launch_config::parse_experiment_matches),
                    investigation_routing: measurement
                        .as_deref()
                        .and_then(execution_launch_config::parse_investigation_routing_qualification),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(conn);
        crate::cost_report_db::fill_resolved_cost_drivers(self, records.iter_mut().map(|event| &mut event.run));
        Ok(records)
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
        let mut ci_runs = HashMap::new();
        let mut records = read_family_outcomes(&tx, experiment, since_epoch_s, until_epoch_s, &mut ci_runs)?;
        let roots: Vec<_> = records.iter().map(|f| f.family_root.as_str()).collect();
        let mut repair_totals = crate::ci_repair_outcomes::read_totals_for_roots(&tx, &roots)?;
        let ids = query_ensure::id_array(&roots);
        let mut fallbacks: HashMap<String, u64> = tx
            .prepare(&fallback_counts_sql())?
            .query_map([ids], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for family in &mut records {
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
        tx.commit()?;
        drop(conn);
        for family in &mut records {
            let mut runs = ci_runs.remove(&family.family_root).unwrap_or_default();
            self.resolve_cost_record_drivers(&mut runs);
            family.ci_fix_run_tokens = runs
                .iter()
                .filter_map(|run| {
                    let tokens = boss_usage_report::normalise_run_tokens(
                        run.driver.as_deref(),
                        boss_usage_report::RunTokens {
                            input: run.input_tokens,
                            output: run.output_tokens,
                            cache_creation: run.cache_creation_tokens,
                            cache_read: run.cache_read_tokens,
                        },
                    );
                    tokens.is_measured().then(|| tokens.known_total())
                })
                .collect();
        }
        let counts: Vec<_> = records
            .iter()
            .map(|family| (family.runs.len(), family.post_merge_runs.len()))
            .collect();
        let mut runs: Vec<_> = records
            .iter_mut()
            .flat_map(|family| {
                std::mem::take(&mut family.runs)
                    .into_iter()
                    .chain(std::mem::take(&mut family.post_merge_runs))
            })
            .collect();
        self.resolve_cost_record_drivers(&mut runs);
        let mut runs = runs.into_iter();
        // Restore each family's run partitions after the single batched resolution.
        for (family, (run_count, post_merge_count)) in records.iter_mut().zip(counts) {
            family.runs = runs.by_ref().take(run_count).collect();
            family.post_merge_runs = runs.by_ref().take(post_merge_count).collect();
        }
        Ok(records)
    }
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
    })
}

pub(crate) fn read_family_outcomes(
    conn: &Connection,
    experiment: Option<&str>,
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
    ci_runs: &mut CiFixRunMetrics,
) -> Result<Vec<FamilyOutcomeRecord>> {
    let families: Vec<LedgerFamily> = conn
        .prepare(
            "SELECT o.work_item_id, o.opened_at, o.first_driver, o.first_ci, o.merged_at, o.first_green_at,
                    CASE WHEN root.deleted_at IS NOT NULL THEN 'deleted'
                         WHEN root.pr_url IS NULL THEN 'no_pr' END
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             WHERE (?1 IS NULL OR CAST(o.opened_at AS INTEGER) >= ?1)
               AND (?2 IS NULL OR CAST(o.opened_at AS INTEGER) < ?2)
             ORDER BY CAST(o.opened_at AS INTEGER), o.work_item_id",
        )?
        .query_map(params![since_epoch_s, until_epoch_s], map_ledger_family)?
        .collect::<rusqlite::Result<_>>()?;
    // Non-experiment callers retain the published, live PR population.
    let families = families
        .into_iter()
        .filter(|f| experiment.is_some() || f.exclusion.is_none())
        .collect();
    read_family_outcomes_for_ledger(conn, families, experiment, true, ci_runs)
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
                         WHEN root.pr_url IS NULL THEN 'no_pr' END
             FROM pr_family_outcomes o JOIN tasks root ON root.id = o.work_item_id
             WHERE o.work_item_id IN (SELECT value FROM json_each(?1))
             ORDER BY CAST(o.opened_at AS INTEGER), o.work_item_id",
        )?
        .query_map([&ids], map_ledger_family)?
        .collect::<rusqlite::Result<_>>()?;
    read_family_outcomes_for_ledger(conn, families, None, include_runs, &mut HashMap::new())
}

fn read_family_outcomes_for_ledger(
    conn: &Connection,
    families: Vec<LedgerFamily>,
    experiment: Option<&str>,
    include_runs: bool,
    ci_runs: &mut CiFixRunMetrics,
) -> Result<Vec<FamilyOutcomeRecord>> {
    if families.is_empty() {
        return Ok(Vec::new());
    }

    let mut launch_arms: HashMap<String, Vec<RecordedLaunchArm>> = HashMap::new();
    let metric_roots: Vec<&str> = if let Some(experiment) = experiment {
        let all_roots: Vec<&str> = families.iter().map(|family| family.root.as_str()).collect();
        launch_arms = read_launch_arms(conn, &all_roots, experiment)?;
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
        mut followups,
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
    );

    if !metric_roots.is_empty() {
        let ids = query_ensure::id_array(&metric_roots);
        revisions = count_by_family(
            conn,
            &format!(
                "{} SELECT roots.cycle_root_id, COUNT(DISTINCT t.id)
                 FROM roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN tasks t ON t.id = roots.task_id AND t.kind = 'revision'
                 WHERE EXISTS (
                     SELECT 1 FROM work_executions e
                     WHERE e.work_item_id = t.id AND {LAUNCHED} AND {BEFORE_MERGE})
                 GROUP BY roots.cycle_root_id",
                family_cte_of_bound_roots()
            ),
            &ids,
        )?;
        let ci_fix_pattern = format!("{CREATED_VIA_CI_FIX_PREFIX}%");
        ci_fix_revisions = count_by_family_with_param(
            conn,
            &format!(
                "{} SELECT roots.cycle_root_id, COUNT(DISTINCT t.id)
                 FROM roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN tasks t ON t.id = roots.task_id AND t.kind = 'revision' AND t.created_via LIKE ?2
                 WHERE EXISTS (
                     SELECT 1 FROM work_executions e
                     WHERE e.work_item_id = t.id AND {LAUNCHED} AND {BEFORE_MERGE})
                 GROUP BY roots.cycle_root_id",
                family_cte_of_bound_roots()
            ),
            &ids,
            &ci_fix_pattern,
        )?;
        ci_remediation_execs = count_by_family_with_param(
            conn,
            &format!(
                "{} SELECT roots.cycle_root_id, COUNT(DISTINCT e.id)
                 FROM roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN tasks t ON t.id = roots.task_id
                 JOIN work_executions e ON e.work_item_id = roots.task_id
                 WHERE e.kind = 'ci_remediation'
                   AND NOT (t.kind = 'revision' AND COALESCE(t.created_via, '') LIKE ?2)
                   AND {LAUNCHED} AND {BEFORE_MERGE}
                 GROUP BY roots.cycle_root_id",
                family_cte_of_bound_roots()
            ),
            &ids,
            &ci_fix_pattern,
        )?;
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
        for (aggregate, counts) in [
            ("COALESCE(SUM(v.findings_count), 0)", &mut findings),
            ("COUNT(*)", &mut accepted_reviews),
        ] {
            *counts = count_by_family(
                conn,
                &format!(
                    "{} SELECT roots.cycle_root_id, {aggregate}
                 FROM roots
                 JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
                 JOIN pr_review_verdicts v ON v.work_item_id = roots.task_id
                 WHERE v.gate_outcome IN ({accepted})
                   AND (o.merged_at IS NULL OR CAST(v.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER))
                 GROUP BY roots.cycle_root_id",
                    family_cte_of_bound_roots()
                ),
                &ids,
            )?;
        }
        // A post-merge verdict records the follow-up it minted; one tombstoned as an
        // orphan of a superseded verdict does not count.
        followups = count_by_family(
            conn,
            "SELECT b.cycle_root_id, COUNT(DISTINCT v.revision_task_id)
             FROM pr_review_batches b
             JOIN pr_review_verdicts v ON v.batch_id = b.id
             JOIN tasks followup ON followup.id = v.revision_task_id AND followup.deleted_at IS NULL
             WHERE b.phase = 'post_merge' AND b.cycle_root_id IN (SELECT value FROM json_each(?1))
             GROUP BY b.cycle_root_id",
            &ids,
        )?;
        if include_runs {
            let loaded = read_family_runs(conn, &ids, experiment.is_some())?;
            runs = loaded.runs;
            post_merge_runs = loaded.post_merge_runs;
            run_experiment_matches = loaded.run_experiment_matches;
            run_investigation_routing_qualification = loaded.run_investigation_routing_qualification;
        }
        *ci_runs = read_ci_fix_run_metrics(conn, &ids, &ci_fix_pattern)?;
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
                .maybe_exclusion(family.exclusion)
                .maybe_opened_at_epoch_s(family.opened_at_epoch_s)
                .maybe_first_driver(family.first_driver)
                .launch_arms(launch_arms.remove(&root).unwrap_or_default())
                .merged(merged)
                .maybe_merged_at_epoch_s(merged_at_epoch_s)
                .maybe_first_ci(family.first_ci)
                .maybe_first_green_at_epoch_s(family.first_green_at_epoch_s)
                .ci_fix_loops(ci_fix_loops)
                .revisions(revisions.remove(&root).unwrap_or(0))
                .review_batches(review_batches.remove(&root).unwrap_or(0))
                .findings(findings.remove(&root).unwrap_or(0))
                .accepted_reviews(accepted_reviews.remove(&root).unwrap_or(0))
                .followups(followups.remove(&root).unwrap_or(0))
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

/// Run a `(family root, count)` query with the family roots bound as `?1` and
/// one additional string parameter bound as `?2`.
fn count_by_family_with_param(conn: &Connection, sql: &str, ids: &str, extra: &str) -> Result<HashMap<String, u64>> {
    Ok(conn
        .prepare(sql)?
        .query_map(params![ids, extra], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// For each of `roots`, what every launched execution of the family recorded
/// for `experiment` up to the family's merge: [`RecordedLaunchArm::Arm`] when
/// the arm set contained the key, [`RecordedLaunchArm::NotEnrolled`] when it
/// was a valid arm set without the key, and [`RecordedLaunchArm::NotRecorded`]
/// when `experiment_arms` was `NULL` or unreadable.
///
/// A family's executions are those of its work items and of the review guides
/// built from its PR, whose work item is a source comparison, not a task. A
/// launch after the merge is not enrolment: stopping an experiment must not
/// move a merged family into mixed.
fn read_launch_arms(
    conn: &Connection,
    roots: &[&str],
    experiment: &str,
) -> Result<HashMap<String, Vec<RecordedLaunchArm>>> {
    Ok(read_launch_arm_sets(conn, roots)?
        .into_iter()
        .map(|(root, family)| {
            let arms = family
                .launches
                .into_iter()
                .map(|launch| launch.arm(experiment))
                .collect();
            (root, arms)
        })
        .collect())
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

/// Every run of each family among `ids`, by family.
///
/// When `include_open_and_post_merge` is false (all-families readout without an
/// experiment), only merged families up to merge are read. When true (reading
/// an experiment), open families' runs up to now and post-merge reviewer runs
/// after merge are also loaded so `--reached-stage` can qualify open families
/// and post-merge experiments and report affected-stage per-run figures without
/// changing per-merged-family totals (post-merge runs are partitioned into
/// `post_merge_runs`).
fn read_family_runs(conn: &Connection, ids: &str, include_open_and_post_merge: bool) -> Result<LoadedFamilyRuns> {
    let mut runs: HashMap<String, Vec<CostRunRecord>> = HashMap::new();
    let mut post_merge_runs: HashMap<String, Vec<CostRunRecord>> = HashMap::new();
    let mut run_experiment_matches: HashMap<String, BTreeMap<String, Vec<String>>> = HashMap::new();
    let mut run_investigation_routing_qualification: HashMap<String, BTreeMap<String, bool>> = HashMap::new();
    let (ledger_filter, run_filter) = if include_open_and_post_merge {
        (
            "",
            "(o.merged_at IS NULL
              OR CAST(wr.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER)
              OR (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id) = 'post_merge_reviewer')",
        )
    } else {
        (
            " AND o.merged_at IS NOT NULL",
            "CAST(wr.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER)",
        )
    };
    for join in [task_execution_join("we"), guide_execution_join("we")] {
        let mut stmt = conn.prepare(&format!(
            "{} SELECT {COST_RECORD_COLUMNS},
                    (SELECT role FROM pr_review_batch_members WHERE execution_id = we.id) AS review_role,
                    t.created_via,
                    wr.experiment_matches AS run_experiment_matches,
                    o.merged_at AS family_merged_at,
                    roots.cycle_root_id AS family_cycle_root_id
             FROM roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id{ledger_filter}
             {join}
             JOIN work_runs wr ON wr.execution_id = we.id
             LEFT JOIN tasks t ON t.id = COALESCE(we.owner_task_id, we.work_item_id)
             WHERE {run_filter}",
            family_cte_of_bound_roots()
        ))?;
        let rows = stmt.query_map([ids], |row| {
            let run = map_staged_cost_run_record(row)?;
            let matches_text: Option<String> = row.get("run_experiment_matches")?;
            let merged_at: Option<String> = row.get("family_merged_at")?;
            let root: String = row.get("family_cycle_root_id")?;
            Ok((run, matches_text, merged_at, root))
        })?;
        for row in rows {
            let (run, matches_text, merged_at, root) = row?;
            if let Some(qualifies) = matches_text
                .as_deref()
                .and_then(execution_launch_config::parse_investigation_routing_qualification)
            {
                run_investigation_routing_qualification
                    .entry(root.clone())
                    .or_default()
                    .insert(run.run_id.clone(), qualifies);
            }
            if let Some(matched) = matches_text
                .as_deref()
                .and_then(execution_launch_config::parse_experiment_matches)
            {
                run_experiment_matches
                    .entry(root.clone())
                    .or_default()
                    .insert(run.run_id.clone(), matched);
            }
            let merged_at_s = merged_at.as_deref().and_then(|s| s.parse::<i64>().ok());
            if merged_at_s.is_some_and(|merged_s| run.created_at_epoch_s > merged_s) {
                post_merge_runs.entry(root).or_default().push(run);
            } else {
                runs.entry(root).or_default().push(run);
            }
        }
    }
    for family in runs.values_mut().chain(post_merge_runs.values_mut()) {
        family.sort_by(|a, b| (a.created_at_epoch_s, &a.run_id).cmp(&(b.created_at_epoch_s, &b.run_id)));
    }
    Ok(LoadedFamilyRuns {
        runs,
        post_merge_runs,
        run_experiment_matches,
        run_investigation_routing_qualification,
    })
}

/// Stored CI-fix runs partitioned by family for driver resolution after releasing the connection.
type CiFixRunMetrics = HashMap<String, Vec<CostRunRecord>>;

/// Stored cost records of CI-fix revision runs
/// and `ci_remediation` executions, up to merge (or now for an open PR).
fn read_ci_fix_run_metrics(conn: &Connection, ids: &str, ci_fix_pattern: &str) -> Result<CiFixRunMetrics> {
    let mut metrics: CiFixRunMetrics = HashMap::new();
    let queries = [
        format!(
            "{} SELECT {columns}, roots.cycle_root_id AS family_root
             FROM roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
             JOIN tasks t ON t.id = roots.task_id AND t.kind = 'revision' AND t.created_via LIKE ?2
             JOIN work_executions e ON e.work_item_id = t.id
             JOIN work_runs wr ON wr.execution_id = e.id
             WHERE {LAUNCHED} AND {BEFORE_MERGE}",
            family_cte_of_bound_roots(),
            columns = COST_RECORD_COLUMNS.replace("we.", "e.")
        ),
        format!(
            "{} SELECT {columns}, roots.cycle_root_id AS family_root
             FROM roots
             JOIN pr_family_outcomes o ON o.work_item_id = roots.cycle_root_id
             JOIN tasks t ON t.id = roots.task_id
             JOIN work_executions e ON e.work_item_id = roots.task_id
             JOIN work_runs wr ON wr.execution_id = e.id
             WHERE e.kind = 'ci_remediation'
               AND NOT (t.kind = 'revision' AND COALESCE(t.created_via, '') LIKE ?2)
               AND {LAUNCHED} AND {BEFORE_MERGE}",
            family_cte_of_bound_roots(),
            columns = COST_RECORD_COLUMNS.replace("we.", "e.")
        ),
    ];
    for sql in queries {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![ids, ci_fix_pattern], |row| {
                Ok((row.get::<_, String>("family_root")?, map_cost_run_record(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (root, run) in rows {
            metrics.entry(root).or_default().push(run);
        }
    }
    Ok(metrics)
}

#[cfg(test)]
#[path = "family_outcomes_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "family_outcomes_scale_tests.rs"]
mod scale_tests;
