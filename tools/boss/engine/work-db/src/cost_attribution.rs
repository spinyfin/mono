//! Read-only provenance shared by cost rows, window and review-yield.
use super::*;
use boss_engine_storage_values::FamilyOutcomeRecord;
use boss_protocol::{CostAttribution, ReviewBatchPhase, ReviewYieldPhase};

/// The same decided-review count for both reporting surfaces, independent of
/// the requested time window. Failed batches and stale verdicts do not advance it.
pub(crate) fn prior_verdicts_sql() -> String {
    let stale = crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD;
    format!(
        "(SELECT COUNT(*) FROM pr_review_batches earlier
        CROSS JOIN pr_review_verdicts ev ON ev.batch_id = earlier.id
        WHERE earlier.cycle_root_id = b.cycle_root_id AND earlier.phase = 'pre_merge'
          AND ev.gate_outcome <> '{stale}'
          AND (CAST(earlier.created_at AS INTEGER) < CAST(b.created_at AS INTEGER)
            OR (CAST(earlier.created_at AS INTEGER) = CAST(b.created_at AS INTEGER) AND earlier.id < b.id)))"
    )
}

/// Membership wins over task provenance: reviewing a revision is a new round,
/// implementing it belongs to the round that minted it. Only implementation
/// executions inherit the remediation link; later CI/conflict work does not.
/// Work minted by accepting held scope findings carries the verdict's proposal
/// id in `created_via` instead of being recorded as its `revision_task_id`.
/// A legacy duplicate verdict link is resolved to its first recorded producer.
pub(crate) fn batch_for_execution_sql() -> &'static str {
    "COALESCE((SELECT m.batch_id FROM pr_review_batch_members m WHERE m.execution_id = we.id),
       (SELECT v.batch_id FROM pr_review_verdicts v WHERE v.execution_id=we.id AND v.batch_id IS NOT NULL
        ORDER BY CAST(v.created_at AS INTEGER), v.id LIMIT 1),
       CASE WHEN we.kind IN ('revision_implementation','task_implementation','chore_implementation','investigation_implementation')
       THEN (SELECT v.batch_id FROM pr_review_verdicts v
             JOIN pr_review_batches producer ON producer.id=v.batch_id
             WHERE v.revision_task_id = we.work_item_id
             ORDER BY CAST(producer.created_at AS INTEGER), producer.id, v.id LIMIT 1) END,
       CASE WHEN we.kind IN ('revision_implementation','task_implementation','chore_implementation','investigation_implementation')
       THEN (SELECT v.batch_id FROM tasks minted
             JOIN pr_review_verdicts v ON v.proposal_id IN (
                 replace(minted.created_via, 'pr_review:scope-accepted:', ''),
                 replace(minted.created_via, 'pr_review:scope-followup:', ''))
             WHERE minted.id = we.work_item_id AND minted.created_via LIKE 'pr_review:scope-%'
               AND v.batch_id IS NOT NULL) END)"
}

pub(crate) fn fill_usage(conn: &Connection, runs: &mut [UsageRunRecord]) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    let ids: Vec<_> = runs.iter().map(|r| r.execution_id.as_str()).collect();
    let attribution = execution_attribution(conn, &ids)?;
    for run in runs {
        run.cost_attribution = attribution
            .get(&run.execution_id)
            .cloned()
            .unwrap_or_else(|| CostAttribution {
                pr_outcome: Some("none".to_owned()),
                ..Default::default()
            });
    }
    Ok(())
}

pub(crate) fn fill_cost(conn: &Connection, runs: &mut [CostRunRecord]) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    let ids: Vec<_> = runs.iter().map(|r| r.execution_id.as_str()).collect();
    let attribution = execution_attribution(conn, &ids)?;
    for run in runs {
        run.pr_outcome = Some(
            attribution
                .get(&run.execution_id)
                .and_then(|a| a.pr_outcome.clone())
                .unwrap_or_else(|| "none".to_owned()),
        );
    }
    Ok(())
}

/// Every execution [`batch_for_execution_sql`] can attribute to one of the
/// batches in `?1`, found from the batches rather than by probing each
/// execution.
fn batch_executions_cte() -> &'static str {
    "WITH selected_executions AS (
        SELECT m.execution_id AS id FROM pr_review_batch_members m
        WHERE m.batch_id IN (SELECT value FROM json_each(?1))
        UNION
        SELECT v.execution_id FROM pr_review_verdicts v WHERE v.batch_id IN (SELECT value FROM json_each(?1))
        UNION
        SELECT we.id FROM pr_review_verdicts v JOIN work_executions we ON we.work_item_id=v.revision_task_id
        WHERE v.batch_id IN (SELECT value FROM json_each(?1))
          AND we.kind IN ('revision_implementation','task_implementation','chore_implementation','investigation_implementation')
        UNION
        SELECT we.id FROM tasks minted
        CROSS JOIN pr_review_verdicts v ON v.proposal_id IN (
            replace(minted.created_via, 'pr_review:scope-accepted:', ''),
            replace(minted.created_via, 'pr_review:scope-followup:', ''))
        JOIN work_executions we ON we.work_item_id=minted.id
        WHERE minted.created_via LIKE 'pr_review:scope-%'
          AND v.batch_id IN (SELECT value FROM json_each(?1))
          AND we.kind IN ('revision_implementation','task_implementation','chore_implementation','investigation_implementation')
    )"
}

/// The one definition of a batch's round, from its phase and the decided
/// pre-merge verdicts before it.
fn round_of(phase: &str, prior: u32) -> Result<ReviewYieldPhase> {
    let phase = phase.parse::<ReviewBatchPhase>().map_err(anyhow::Error::msg)?;
    Ok(ReviewYieldPhase::for_batch(phase, prior.saturating_add(1)))
}

/// Fills only each run's review round, without resolving full provenance.
///
/// Starts from the review batches, not the families: a batch can claim runs in
/// another family (a follow-up it minted), and the cost follows review activity
/// instead of adding a lookup for every family and run read.
pub(crate) fn fill_family_review_rounds(conn: &Connection, records: &mut [FamilyOutcomeRecord]) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    let batches: Vec<String> = conn
        .prepare("SELECT id FROM pr_review_batches")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if batches.is_empty() {
        return Ok(());
    }
    let batches: Vec<_> = batches.iter().map(String::as_str).collect();
    let claimed: HashSet<String> = conn
        .prepare(&format!(
            "{} SELECT id FROM selected_executions",
            batch_executions_cte()
        ))?
        .query_map([query_ensure::id_array(&batches)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let ids: Vec<_> = records
        .iter()
        .flat_map(|family| &family.runs)
        .filter(|run| claimed.contains(&run.execution_id))
        .map(|run| run.execution_id.as_str())
        .collect();
    let owner = batch_for_execution_sql();
    let prior = prior_verdicts_sql();
    let sql = format!(
        "SELECT we.id, b.phase, {prior}
         FROM work_executions we JOIN pr_review_batches b ON b.id = {owner}
         WHERE we.id IN (SELECT value FROM json_each(?1))"
    );
    let mut rounds = HashMap::new();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([query_ensure::id_array(&ids)])?;
    while let Some(row) = rows.next()? {
        rounds.insert(
            row.get::<_, String>(0)?,
            round_of(&row.get::<_, String>(1)?, row.get(2)?)?,
        );
    }
    for run in records.iter_mut().flat_map(|family| family.runs.iter_mut()) {
        run.review_round = rounds.get(&run.execution_id).copied();
    }
    Ok(())
}

fn execution_attribution(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, CostAttribution>> {
    let owner_tasks: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT COALESCE(owner_task_id, work_item_id) FROM work_executions
         WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([query_ensure::id_array(ids)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let roots = chain_helpers::chain_roots(conn, &owner_tasks)?;
    let root_ids: Vec<_> = roots.values().map(String::as_str).collect();
    let urls: Vec<(String, Option<String>, bool)> = conn
        .prepare(
            "SELECT id, pr_url, deleted_at IS NULL AND status NOT IN ('done','archived')
             FROM tasks WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([query_ensure::id_array(&root_ids)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(id, url, live)| {
            let url = url
                .filter(|u| !u.is_empty())
                .map(|u| boss_github::pr_url::canonical_pr_url(&u).unwrap_or(u));
            (id, url, live)
        })
        .collect();
    // A terminal observation alone does not say how the PR ended: only its
    // recorded disposition does. Without one (or any observation on a finished
    // task) the outcome is not known.
    let outcomes: HashMap<String, String> = conn.prepare(
        "SELECT root_id, CASE WHEN url IS NULL THEN 'none'
            WHEN EXISTS(SELECT 1 FROM pr_merge_evidence WHERE root_task_id=root_id AND canonical_pr_url=url) THEN 'merged'
            WHEN o.root_task_id IS NOT NULL THEN COALESCE(o.disposition, 'unknown')
            WHEN live THEN 'open'
            ELSE 'unknown' END
         FROM (SELECT json_extract(value,'$[0]') AS root_id, json_extract(value,'$[1]') AS url,
                      json_extract(value,'$[2]') AS live FROM json_each(?1))
         LEFT JOIN pr_review_guide_terminal_observations o
                ON o.root_task_id=root_id AND o.canonical_pr_url=url")?
        .query_map([serde_json::to_string(&urls)?], |r| Ok((r.get(0)?,r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let batch = batch_for_execution_sql();
    let prior = prior_verdicts_sql();
    let sql = format!(
        "SELECT we.id, COALESCE(we.owner_task_id,we.work_item_id), b.phase,
        {prior}, v.revision_warranted, v.findings_count, v.gate_outcome
        FROM work_executions we
        LEFT JOIN pr_review_batches b ON b.id = {batch}
        LEFT JOIN pr_review_verdicts v ON v.batch_id = b.id
        WHERE we.id IN (SELECT value FROM json_each(?1))"
    );
    let mut result = HashMap::new();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([query_ensure::id_array(ids)])?;
    while let Some(row) = rows.next()? {
        let task: String = row.get(1)?;
        let phase: Option<String> = row.get(2)?;
        let prior: u32 = row.get(3)?;
        let warranted: Option<bool> = row.get(4)?;
        let findings: Option<u32> = row.get(5)?;
        let review_round = phase.map(|p| round_of(&p, prior)).transpose()?;
        let gate: Option<String> = row.get(6)?;
        let review_batch_outcome = findings.filter(|_| gate.as_deref() != Some("gave_up")).map(|count| {
            if warranted == Some(true) {
                "passed_gate"
            } else if count == 0 {
                "clean"
            } else {
                "findings"
            }
            .to_owned()
        });
        result.insert(
            row.get(0)?,
            CostAttribution {
                pr_outcome: Some(
                    roots
                        .get(&task)
                        .and_then(|root| outcomes.get(root))
                        .cloned()
                        .unwrap_or_else(|| "none".to_owned()),
                ),
                review_round,
                review_batch_outcome,
            },
        );
    }
    Ok(result)
}

/// Batch selection is by batch creation, while cost includes every run of
/// the selected reviews and their minted implementations as of the read.
/// The scalar owner expression ensures a run can appear in only one round.
pub(crate) fn review_runs(
    conn: &Connection,
    batches: &[boss_pr_review::YieldBatch],
) -> Result<HashMap<String, Vec<UsageRunRecord>>> {
    let ids: Vec<_> = batches.iter().map(|b| b.id.as_str()).collect();
    let owner = batch_for_execution_sql();
    let columns = &*USAGE_RUN_COLUMNS;
    let selected = batch_executions_cte();
    let sql = format!(
        "{selected} SELECT {columns}, {owner} AS cost_batch_id
      FROM selected_executions s JOIN work_executions we ON we.id=s.id
      JOIN work_runs wr ON wr.execution_id=we.id"
    );
    let mut by_batch: HashMap<String, Vec<UsageRunRecord>> = HashMap::new();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([query_ensure::id_array(&ids)])?;
    while let Some(row) = rows.next()? {
        let batch: Option<String> = row.get("cost_batch_id")?;
        if let Some(batch) = batch.filter(|b| ids.contains(&b.as_str())) {
            by_batch.entry(batch).or_default().push(map_usage_run_record(row)?);
        }
    }
    for runs in by_batch.values_mut() {
        crate::provider_credits::attach_usage_record_credits(conn, runs)?;
    }
    Ok(by_batch)
}

pub(crate) fn add_review_measurements(
    report: &mut boss_protocol::ReviewYieldReport,
    batches: &[boss_pr_review::YieldBatch],
    runs: &HashMap<String, Vec<UsageRunRecord>>,
    pricer: Option<&dyn boss_usage_report::UsdEstimator>,
) {
    for arm in &mut report.arms {
        for phase in &mut arm.phases {
            let selected = batches
                .iter()
                .filter(|batch| {
                    batch.arm(report.experiment.as_deref()) == arm.arm
                        && ReviewYieldPhase::for_batch(batch.phase, batch.round) == phase.phase
                })
                .filter_map(|batch| runs.get(&batch.id))
                .flatten();
            phase.measurement = Some(boss_usage_report::classify::measure_runs(selected, pricer));
        }
    }
}

/// Mirror the runtime flag into the existing metadata store, as other
/// transactional read flags do. No new schema or background work is needed.
impl WorkDb {
    pub fn set_cost_review_attribution_enabled(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key,value) VALUES ('cost_review_attribution',?1)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }
}

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key='cost_review_attribution'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn fill_executions<'a>(
    conn: &Connection,
    executions: impl Iterator<Item = (&'a str, &'a mut CostAttribution)>,
) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    let mut executions: Vec<_> = executions.collect();
    let ids: Vec<_> = executions.iter().map(|(id, _)| *id).collect();
    let attribution = execution_attribution(conn, &ids)?;
    for (id, target) in &mut executions {
        **target = attribution.get(*id).cloned().unwrap_or_default();
    }
    Ok(())
}
