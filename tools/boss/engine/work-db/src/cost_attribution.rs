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
             JOIN pr_review_verdicts v ON v.proposal_id = replace(replace(replace(minted.created_via,
                 'pr_review:scope-accepted:', ''), 'pr_review:scope-followup:', ''), 'pr_review:out-of-diff:', '')
             WHERE minted.id = we.work_item_id AND minted.created_via GLOB 'pr_review:[so][cu]*'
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
        let found = attribution.get(&run.execution_id);
        run.pr_outcome = Some(
            found
                .and_then(|a| a.pr_outcome.clone())
                .unwrap_or_else(|| "none".to_owned()),
        );
        // A utility call has no family readout of its own to fill its round
        // in the window, task and top reads.
        if boss_usage_report::is_utility_call_kind(&run.execution_kind) {
            run.review_round = found.and_then(|a| a.review_round);
        }
    }
    Ok(())
}

/// Every execution [`batch_for_execution_sql`] can attribute to one of the
/// batches in `?1`, found from the batches rather than by probing each
/// execution.
///
/// `pr_review_batch_members.execution_id` is `ON DELETE SET NULL` (pruned
/// never-started executions leave the retained member row with `NULL`) and
/// optional at creation; such members have no execution or runs to attribute.
fn batch_executions_cte() -> &'static str {
    "WITH selected_executions AS (
        SELECT m.execution_id AS id FROM pr_review_batch_members m
        WHERE m.batch_id IN (SELECT value FROM json_each(?1))
          AND m.execution_id IS NOT NULL
        UNION
        SELECT v.execution_id FROM pr_review_verdicts v WHERE v.batch_id IN (SELECT value FROM json_each(?1))
        UNION
        SELECT we.id FROM pr_review_verdicts v JOIN work_executions we ON we.work_item_id=v.revision_task_id
        WHERE v.batch_id IN (SELECT value FROM json_each(?1))
          AND we.kind IN ('revision_implementation','task_implementation','chore_implementation','investigation_implementation')
        UNION
        SELECT we.id FROM tasks minted
        CROSS JOIN pr_review_verdicts v ON v.proposal_id = replace(replace(replace(minted.created_via,
                 'pr_review:scope-accepted:', ''), 'pr_review:scope-followup:', ''), 'pr_review:out-of-diff:', '')
        JOIN work_executions we ON we.work_item_id=minted.id
        WHERE minted.created_via GLOB 'pr_review:[so][cu]*'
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
    let utility_ids: Vec<_> = records
        .iter()
        .flat_map(|family| &family.runs)
        .filter(|run| boss_usage_report::is_utility_call_kind(&run.execution_kind))
        .map(|run| run.execution_id.as_str())
        .collect();
    let calls = crate::utility_call_usage::query_utility_call_provenance(conn, &utility_ids)?;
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
        .map(|run| run.execution_id.as_str())
        .chain(calls.iter().filter_map(|call| call.source_execution_id.as_deref()))
        .filter(|id| claimed.contains(*id))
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
    let call_rounds: Vec<_> = calls
        .into_iter()
        .filter_map(|call| {
            let round = *rounds.get(&call.source_execution_id?)?;
            Some((call.execution_id, round))
        })
        .collect();
    rounds.extend(call_rounds);
    for run in records.iter_mut().flat_map(|family| family.runs.iter_mut()) {
        run.review_round = rounds.get(&run.execution_id).copied();
    }
    Ok(())
}

/// Provenance by execution id. A utility call's projected id takes its PR
/// outcome from the owning task, as that task's own runs do, and its review
/// round from the source execution.
fn execution_attribution(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, CostAttribution>> {
    let calls = crate::utility_call_usage::query_utility_call_provenance(conn, ids)?;
    let ids: Vec<&str> = ids
        .iter()
        .copied()
        .chain(calls.iter().filter_map(|call| call.source_execution_id.as_deref()))
        .collect();
    let ids = ids.as_slice();
    let mut owner_tasks: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT COALESCE(owner_task_id, work_item_id) FROM work_executions
         WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([query_ensure::id_array(ids)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    owner_tasks.extend(calls.iter().filter_map(|call| call.owner_task_id.clone()));
    owner_tasks.sort_unstable();
    owner_tasks.dedup();
    let roots = chain_helpers::chain_roots(conn, &owner_tasks)?;
    let root_ids: Vec<_> = roots.values().map(String::as_str).collect();
    let outcomes = root_pr_outcomes(conn, &root_ids)?;
    let task_outcome = |task: &str| {
        roots
            .get(task)
            .and_then(|root| outcomes.get(root))
            .cloned()
            .unwrap_or_else(|| "none".to_owned())
    };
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
                pr_outcome: Some(task_outcome(&task)),
                review_round,
                review_batch_outcome,
            },
        );
    }
    for call in &calls {
        let attribution = CostAttribution {
            pr_outcome: Some(
                call.owner_task_id
                    .as_deref()
                    .map_or_else(|| "none".to_owned(), task_outcome),
            ),
            review_round: call
                .source_execution_id
                .as_ref()
                .and_then(|id| result.get(id))
                .and_then(|source| source.review_round),
            review_batch_outcome: None,
        };
        result.insert(call.execution_id.clone(), attribution);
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

/// Recorded PR disposition shared by run and whole-family reports.
pub(crate) fn root_pr_outcomes(conn: &Connection, root_ids: &[&str]) -> Result<HashMap<String, String>> {
    let urls: Vec<(String, Option<String>, bool)> = conn
        .prepare(
            "SELECT id, pr_url, deleted_at IS NULL AND status NOT IN ('done','archived')
             FROM tasks WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([query_ensure::id_array(root_ids)], |r| {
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
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::{DEFAULT_RETENTION_MAX_AGE_SECS, ExecutionLaunchRecord, ExecutionRetentionPolicy};
    use boss_protocol::{CreateRunInput, ReviewYieldPhase::PreMergeRound1, ReviewYieldRequest};

    fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
        db.connect().unwrap().execute(statement, params).unwrap();
    }

    #[test]
    fn experiment_readout_succeeds_when_review_batch_member_has_null_execution_id() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let now = 1_800_000_000i64;
        let stale_created = now - DEFAULT_RETENTION_MAX_AGE_SECS - 86_400;

        let add_measured_run = |execution_id: &str, at: i64, input_tokens: i64| {
            let run = db
                .create_run(
                    CreateRunInput::builder()
                        .execution_id(execution_id)
                        .agent_id("worker")
                        .status("completed")
                        .build(),
                )
                .unwrap();
            sql(
                &db,
                "UPDATE work_runs SET model = 'claude-sonnet-4-5', input_tokens = ?2, output_tokens = 0,
                                      cache_creation_tokens = 0, cache_read_tokens = 0, created_at = ?3
                 WHERE id = ?1",
                params![run.id, input_tokens, at.to_string()],
            );
        };

        let treated_arms = r#"{"claude_lean_environment_v2":"treatment","ranged_reads":"treatment"}"#;
        let control_arms = r#"{"claude_lean_environment_v2":"control","ranged_reads":"control"}"#;

        // Treatment family with a pre-merge review batch whose initial leaf
        // execution never started and was pruned by execution retention, leaving
        // `pr_review_batch_members.execution_id IS NULL` via `ON DELETE SET NULL`.
        let treated_root = create_test_chore(&db, &product, "treated family");
        sql(
            &db,
            "UPDATE tasks SET pr_url = 'https://github.com/org/repo/pull/101', status = 'done' WHERE id = ?1",
            params![treated_root.id],
        );
        let treated_impl = create_ready_chore_execution(&db, &treated_root.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&treated_impl.id)
                .driver("claude")
                .model("claude-sonnet-4-5")
                .experiment_arms(treated_arms)
                .build(),
        )
        .unwrap();
        sql(
            &db,
            "UPDATE work_executions SET status = 'completed', created_at = ?2, started_at = ?2 WHERE id = ?1",
            params![treated_impl.id, (now - 600).to_string()],
        );
        add_measured_run(&treated_impl.id, now - 590, 1_000);

        let never_started_leaf = create_ready_chore_execution(&db, &treated_root.id);
        sql(
            &db,
            "UPDATE work_executions SET kind = 'pr_review', status = 'abandoned', started_at = NULL, created_at = ?2
             WHERE id = ?1",
            params![never_started_leaf.id, stale_created.to_string()],
        );

        let retried_leaf = create_ready_chore_execution(&db, &treated_root.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&retried_leaf.id)
                .driver("claude")
                .model("claude-sonnet-4-5")
                .experiment_arms(treated_arms)
                .build(),
        )
        .unwrap();
        sql(
            &db,
            "UPDATE work_executions SET kind = 'pr_review', status = 'completed', created_at = ?2, started_at = ?2
             WHERE id = ?1",
            params![retried_leaf.id, (now - 500).to_string()],
        );
        add_measured_run(&retried_leaf.id, now - 490, 200);

        let supervisor = create_ready_chore_execution(&db, &treated_root.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&supervisor.id)
                .driver("claude")
                .model("claude-sonnet-4-5")
                .experiment_arms(treated_arms)
                .build(),
        )
        .unwrap();
        sql(
            &db,
            "UPDATE work_executions SET kind = 'pr_review', status = 'completed', created_at = ?2, started_at = ?2
             WHERE id = ?1",
            params![supervisor.id, (now - 450).to_string()],
        );
        add_measured_run(&supervisor.id, now - 440, 50);

        let review_fix_task = create_test_chore(&db, &product, "review fix");
        sql(
            &db,
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'pr_review:verdict_1'
             WHERE id = ?1",
            params![review_fix_task.id, treated_root.id],
        );
        let review_fix_exec = create_ready_chore_execution(&db, &review_fix_task.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&review_fix_exec.id)
                .driver("claude")
                .model("claude-sonnet-4-5")
                .experiment_arms(treated_arms)
                .build(),
        )
        .unwrap();
        sql(
            &db,
            "UPDATE work_executions SET kind = 'revision_implementation', status = 'completed',
                                        created_at = ?2, started_at = ?2
             WHERE id = ?1",
            params![review_fix_exec.id, (now - 400).to_string()],
        );
        add_measured_run(&review_fix_exec.id, now - 390, 300);

        sql(
            &db,
            "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                            pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch_treated', ?1, 'base1', '{}', ?2, 'pre_merge', 101,
                     'https://github.com/org/repo/pull/101', 'completed', 'head1', ?2)",
            params![treated_root.id, (now - 510).to_string()],
        );
        sql(
            &db,
            "INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort,
                     requested_driver, resolved_model, role, status, updated_at, execution_id, report_proposal_id)
             VALUES ('rvm_abandoned', 'batch_treated', 1, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'claude_reviewer', 'failed', ?1, ?2, NULL),
                    ('rvm_retried', 'batch_treated', 2, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'claude_reviewer', 'reported', ?1, ?3, NULL),
                    ('rvm_supervisor', 'batch_treated', 1, ?1, 'medium', 'claude', 'claude-sonnet-4-5',
                     'supervisor', 'reported', ?1, ?4, NULL)",
            params![
                (now - 510).to_string(),
                never_started_leaf.id,
                retried_leaf.id,
                supervisor.id
            ],
        );
        sql(
            &db,
            "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, revision_warranted,
                                             gate_outcome, revision_task_id, created_at, batch_id)
             VALUES ('verdict_1', ?1, ?2, 1, 1, 'completed_with_findings', ?3, ?4, 'batch_treated')",
            params![
                supervisor.id,
                treated_root.id,
                review_fix_task.id,
                (now - 440).to_string()
            ],
        );
        sql(
            &db,
            "UPDATE pr_family_outcomes SET opened_at = ?2, merged_at = ?3 WHERE work_item_id = ?1",
            params![treated_root.id, (now - 600).to_string(), (now - 300).to_string()],
        );

        // Prune the aged-out never-started execution via the production retention
        // sweep helper, leaving `rvm_abandoned.execution_id = NULL`.
        let pruned = db
            .prune_terminal_executions(
                ExecutionRetentionPolicy {
                    max_age_secs: DEFAULT_RETENTION_MAX_AGE_SECS,
                    keep_per_work_item: 0,
                },
                now,
                false,
            )
            .unwrap();
        assert_eq!(pruned.deleted, 1);
        let pruned_member_exec: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT execution_id FROM pr_review_batch_members WHERE id = 'rvm_abandoned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            pruned_member_exec, None,
            "FK ON DELETE SET NULL leaves the retained review batch member with execution_id = NULL"
        );

        // Control family with a batch member created directly without an execution.
        let control_root = create_test_chore(&db, &product, "control family");
        sql(
            &db,
            "UPDATE tasks SET pr_url = 'https://github.com/org/repo/pull/102', status = 'done' WHERE id = ?1",
            params![control_root.id],
        );
        let control_impl = create_ready_chore_execution(&db, &control_root.id);
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&control_impl.id)
                .driver("claude")
                .model("claude-sonnet-4-5")
                .experiment_arms(control_arms)
                .build(),
        )
        .unwrap();
        sql(
            &db,
            "UPDATE work_executions SET status = 'completed', created_at = ?2, started_at = ?2 WHERE id = ?1",
            params![control_impl.id, (now - 580).to_string()],
        );
        add_measured_run(&control_impl.id, now - 570, 1_200);
        sql(
            &db,
            "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                            pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch_control', ?1, 'base2', '{}', ?2, 'pre_merge', 102,
                     'https://github.com/org/repo/pull/102', 'failed', 'head2', ?2)",
            params![control_root.id, (now - 500).to_string()],
        );
        sql(
            &db,
            "INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort,
                     requested_driver, resolved_model, role, status, updated_at, execution_id, report_proposal_id)
             VALUES ('rvm_unassigned', 'batch_control', 1, ?1, 'medium', 'codex', 'gpt-5',
                     'codex_reviewer', 'failed', ?1, NULL, NULL)",
            params![(now - 500).to_string()],
        );
        sql(
            &db,
            "UPDATE pr_family_outcomes SET opened_at = ?2, merged_at = ?3 WHERE work_item_id = ?1",
            params![control_root.id, (now - 580).to_string(), (now - 250).to_string()],
        );

        for experiment in ["claude_lean_environment_v2", "ranged_reads", "unrecorded_experiment"] {
            let (records, events) = db.experiment_comparison_records(experiment, None, None).unwrap();
            let windowed = db
                .family_outcome_records(Some(experiment), Some(now - 1_000), Some(now))
                .unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(windowed.len(), 2);

            if experiment != "unrecorded_experiment" {
                assert_eq!(events.len(), 5);
                let treated = records
                    .iter()
                    .find(|family| family.family_root == treated_root.id)
                    .expect("treated family present");
                assert!(treated.merged);
                assert_eq!(treated.review_batches, 1);
                assert_eq!(treated.findings, 1);
                assert_eq!(treated.accepted_reviews, 1);
                assert_eq!(treated.revisions, 1);
                assert_eq!(treated.runs.len(), 4);

                let round_for = |exec_id: &str| {
                    treated
                        .runs
                        .iter()
                        .find(|run| run.execution_id == exec_id)
                        .expect("run present")
                        .review_round
                };
                assert_eq!(round_for(&treated_impl.id), None);
                assert_eq!(round_for(&retried_leaf.id), Some(PreMergeRound1));
                assert_eq!(round_for(&supervisor.id), Some(PreMergeRound1));
                assert_eq!(round_for(&review_fix_exec.id), Some(PreMergeRound1));

                let control = records
                    .iter()
                    .find(|family| family.family_root == control_root.id)
                    .expect("control family present");
                assert!(control.merged);
                assert_eq!(control.review_batches, 1);
                assert_eq!(control.runs.len(), 1);
                assert_eq!(control.runs[0].review_round, None);
            }
        }

        let yield_report = db
            .review_yield_report(
                &ReviewYieldRequest {
                    since_epoch_s: now - 1_000,
                    until_epoch_s: now,
                    experiment: Some("claude_lean_environment_v2".to_owned()),
                },
                now,
            )
            .unwrap();
        let treated_round1 = yield_report
            .arms
            .iter()
            .find(|arm| arm.arm == Some(boss_protocol::ReviewYieldArm::Treatment))
            .expect("treatment yield arm")
            .phases
            .iter()
            .find(|phase| phase.phase == PreMergeRound1)
            .expect("pre_merge_round_1 phase");
        assert_eq!(treated_round1.batches, 1);
        assert_eq!(
            treated_round1
                .measurement
                .as_ref()
                .expect("round measurement")
                .total_tokens,
            550
        );
    }
}
