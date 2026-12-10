use std::collections::BTreeMap;

use crate::*;

pub(crate) const RUN_EXPERIMENT_MATCHES_MIGRATION_ID: &str = "20261203_0653_run_experiment_matches";
pub(crate) const EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID: &str = "20261209_2358_execution_and_coordinator_effort";
/// Metadata key recording that the one-time dispatch-event effort backfill
/// completed. Its value is the effort migration id, so a future backfill with
/// different evidence can use a new key rather than rescanning forever.
const EXECUTION_EFFORT_BACKFILL_COMPLETION_KEY: &str = "execution_effort_backfill_completed_20261209_2358";

pub(crate) fn migrate_run_experiment_matches(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_runs", "experiment_matches")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN experiment_matches TEXT")?;
    }
    Ok(())
}

pub(crate) fn migrate_execution_and_coordinator_effort(conn: &Connection) -> Result<()> {
    for (table, column) in [
        ("work_executions", "effort_value"),
        ("work_executions", "effort_source"),
        ("coordinator_usage_slices", "effort_value"),
        ("coordinator_usage_slices", "effort_source"),
        ("coordinator_usage_capture_state", "effort_value"),
        ("coordinator_usage_capture_state", "effort_source"),
    ] {
        if !crate::schema_init::table_has_column(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"))?;
        }
    }
    // Backfill historical pr_review_guide executions from durable
    // pr_review_guide_attempts.effort_value (exact recorded spawn config).
    conn.execute_batch(
        "UPDATE work_executions
         SET effort_value = (
                 SELECT TRIM(a.effort_value)
                 FROM pr_review_guide_attempts a
                 WHERE a.execution_id = work_executions.id
                   AND a.effort_value IS NOT NULL
                   AND TRIM(a.effort_value) != ''
                 ORDER BY a.ordinal DESC, a.id DESC
                 LIMIT 1
             ),
             effort_source = 'review_guide_profile'
         WHERE kind = 'pr_review_guide'
           AND effort_value IS NULL
           AND effort_source IS NULL
           AND EXISTS (
               SELECT 1
               FROM pr_review_guide_attempts a
               WHERE a.execution_id = work_executions.id
                 AND a.effort_value IS NOT NULL
                 AND TRIM(a.effort_value) != ''
           );",
    )?;
    Ok(())
}

/// Read matched keys and `investigation_routing_qualifies` from the
/// qualification envelope or a legacy JSON array in one JSON pass.
/// Unreadable measurements remain unknown.
pub(crate) fn parse_run_experiment_matches(text: &str) -> (Option<Vec<String>>, Option<bool>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return (None, None);
    };
    let matches = serde_json::from_value(value.get("matches").unwrap_or(&value).clone()).ok();
    let qualifies = value
        .get("investigation_routing_qualifies")
        .and_then(serde_json::Value::as_bool);
    (matches, qualifies)
}

/// The arm values an experiment arm set may hold, in the launch record's
/// canonical text (see `boss_feature_flags::ExperimentArm`). Kept here as
/// strings because this crate has no dependency on the flags crate; the
/// runner's tests round-trip every arm through the writer so the two cannot
/// drift apart unnoticed.
const ARM_VALUES: [&str; 6] = [
    "control",
    "treatment",
    "stopped",
    "not_applicable",
    "unsplit",
    "not_eligible",
];
const ARM_STOPPED: &str = "stopped";

/// Everything the launch record stores for one execution, written together in
/// one transaction after the runner has launched the worker.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct ExecutionLaunchRecord<'a> {
    pub execution_id: &'a str,
    pub driver: &'a str,
    pub model: &'a str,
    pub effort_level: Option<EffortLevel>,
    /// Resolved driver-level reasoning effort value persisted for this launch
    /// (e.g. `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`, or `"default"`
    /// when Boss omitted the flag for a driver that supports an effort knob).
    /// `None` when the driver or model has no effort knob
    /// (`effort_source = Some("no_effort_knob")`) or was not recorded.
    pub effort_value: Option<&'a str>,
    /// Which resolution path produced [`Self::effort_value`] (e.g.
    /// `"effort_level"`, `"design_xhigh_override"`, `"review_profile"`,
    /// `"driver_default"`, `"no_effort_knob"`, or `"dispatch_event"` when the
    /// startup backfill recovered an exact value from a historical
    /// `pane_spawned` event that had no source field).
    pub effort_source: Option<&'a str>,
    /// Canonical text of the experiment arm set this launch ran under
    /// (`boss_feature_flags::ExperimentArmSet::encode`): a JSON object from
    /// experiment key to an arm value. `{}` records that nothing was running.
    /// `None` leaves the column NULL, "not recorded".
    ///
    /// Written once, with the rest of the tuple. A later launch of the same
    /// execution changes it in one way only: a key it names as `stopped` is
    /// rewritten to `stopped` in the stored set, whichever arm it held.
    pub experiment_arms: Option<&'a str>,
}

/// One historical execution row eligible for exact `effort_value` /
/// `effort_source` backfill from durable `pane_spawned` dispatch events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionEffortBackfillCandidate {
    pub execution_id: String,
    pub kind: String,
    pub driver: String,
    pub model: Option<String>,
}

/// What the launch record holds for an execution's experiment arms, for the
/// runner to read before it composes a later run of the same execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredExperimentArms {
    /// No launch has been recorded: the next launch is the execution's first
    /// and draws its arms from the flags as they are.
    NotLaunched,
    /// A launch was recorded without arms (before the column existed, or
    /// without a set). Later runs are not treated, and nothing is added.
    Unrecorded,
    /// The canonical text recorded at the first launch.
    Recorded(String),
}

/// Parse an arm set's canonical text, or `None` when it is not a JSON object
/// of known arms.
pub(crate) fn parse_arm_set(text: &str) -> Option<BTreeMap<String, String>> {
    let map: BTreeMap<String, String> = serde_json::from_str(text).ok()?;
    map.values()
        .all(|arm| ARM_VALUES.contains(&arm.as_str()))
        .then_some(map)
}

/// Validate an arm set's canonical text and extract the arm for `experiment`
/// without allocating a map.
///
/// Returns `None` when `text` is not a valid JSON object of known arms,
/// `Some(None)` when valid without `experiment`, and `Some(Some(arm))` when
/// `experiment` is present.
pub(crate) fn parse_arm_for_experiment(text: &str, experiment: &str) -> Option<Option<&'static str>> {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use std::borrow::Cow;
    use std::fmt;

    struct ArmLookupVisitor<'a> {
        experiment: &'a str,
    }

    impl<'de> Visitor<'de> for ArmLookupVisitor<'_> {
        type Value = Option<Option<&'static str>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object mapping experiment keys to arm names")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut found = None;
            let mut valid = true;
            while let Some((key, value)) = map.next_entry::<Cow<'de, str>, Cow<'de, str>>()? {
                match ARM_VALUES.iter().find(|&&known| known == value.as_ref()) {
                    Some(&known) => {
                        if key.as_ref() == self.experiment {
                            found = Some(known);
                        }
                    }
                    None => {
                        valid = false;
                    }
                }
            }
            Ok(valid.then_some(found))
        }
    }

    let mut de = serde_json::Deserializer::from_str(text);
    let result = de.deserialize_map(ArmLookupVisitor { experiment }).ok()??;
    de.end().ok()?;
    Some(result)
}

/// Apply the one change a later launch may make to a stored arm set: every key
/// `incoming` names as `stopped` becomes `stopped`. Keys `incoming` lacks, and
/// keys it holds under any other arm, are left as stored; keys only `incoming`
/// has are not added, because an experiment that started after the first launch
/// is not picked up by a later run.
fn apply_stopped_keys(
    stored: &BTreeMap<String, String>,
    incoming: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    stored
        .iter()
        .map(|(key, arm)| {
            let stopped = incoming.get(key).is_some_and(|arm| arm == ARM_STOPPED);
            (key.clone(), if stopped { ARM_STOPPED.to_owned() } else { arm.clone() })
        })
        .collect()
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Persist the resolved worker launch configuration exactly once per
    /// execution. Driver is also written when allocation picks it (see
    /// `record_execution_driver_decision`), so a pre-start failure is still
    /// attributed to that driver. Model, effort, and experiment arms freeze
    /// here after the runner successfully launches the worker, and are not
    /// inferred later from current routing/model policy.
    ///
    /// Records the launch tuple without experiment arms, leaving
    /// `experiment_arms` NULL (not recorded). Convenience wrapper over
    /// [`Self::record_execution_launch`] for callers that do not run
    /// experiments.
    pub fn record_execution_launch_config(
        &self,
        execution_id: &str,
        driver: &str,
        model: &str,
        effort_level: Option<EffortLevel>,
    ) -> Result<WorkExecution> {
        self.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(execution_id)
                .driver(driver)
                .model(model)
                .maybe_effort_level(effort_level)
                .build(),
        )
    }

    /// The single launch-record writer: driver, model, effort level and the
    /// experiment arm set, in one transaction.
    ///
    /// The first launch of an execution writes all of them, and, when it is the
    /// first launch of its PR family, opens the family's row in the outcome
    /// ledger (see `family_outcomes`). A later launch
    /// leaves the tuple as the first one wrote it, and changes the arm set only
    /// by marking keys `stopped` (see [`ExecutionLaunchRecord::experiment_arms`]).
    /// An arm set that is not canonical text is not stored, because a malformed
    /// value would poison every comparison that reads it; the launch tuple is
    /// still recorded and the arms stay "not recorded".
    pub fn record_execution_launch(&self, record: &ExecutionLaunchRecord<'_>) -> Result<WorkExecution> {
        let execution_id = record.execution_id;
        let arms = record.experiment_arms.and_then(|text| {
            let parsed = parse_arm_set(text);
            if parsed.is_none() {
                tracing::error!(
                    execution_id,
                    experiment_arms = text,
                    "experiment arm set is not canonical text; recording the launch without it",
                );
            }
            parsed
        });
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        // Seed the selected launch model even when no usage arrives. Observed
        // transcript models remain authoritative, including mixed-model usage.
        tx.execute(
            "UPDATE work_runs SET model = ?2
             WHERE execution_id = ?1 AND status = 'active' AND model IS NULL
               AND input_tokens IS NULL AND output_tokens IS NULL
               AND cache_creation_tokens IS NULL AND cache_read_tokens IS NULL",
            params![execution_id, record.model],
        )?;
        // `model` is the launch marker: allocation may already have written
        // `driver` so pre-start failures list under that driver. A later
        // launch of an already-launched execution leaves the tuple as the
        // first successful launch wrote it.
        if existing.model.as_deref().is_some_and(|model| !model.is_empty()) {
            if let Some(incoming) = arms.as_ref() {
                stop_recorded_experiment_arms(&tx, execution_id, incoming)?;
            }
            tx.commit()?;
            return Ok(existing);
        }

        tx.execute(
            "UPDATE work_executions
             SET driver = ?2,
                 model = ?3,
                 effort_level = ?4,
                 effort_value = ?5,
                 effort_source = ?6,
                 experiment_arms = ?7
             WHERE id = ?1",
            params![
                execution_id,
                record.driver,
                record.model,
                record.effort_level.map(|level| level.as_str()),
                record.effort_value,
                record.effort_source,
                arms.as_ref().map(canonical_arm_text),
            ],
        )?;
        tx.execute(
            "UPDATE execution_driver_decisions SET model = ?2 WHERE execution_id = ?1",
            params![execution_id, record.model],
        )?;
        let updated = query_execution(&tx, execution_id)?
            .with_context(|| format!("missing execution after launch-config update: {execution_id}"))?;
        // The family's first launch opens its row in the outcome ledger, in the
        // transaction that records the launch.
        family_outcomes::open_at_first_launch(&tx, &updated, record.driver, &now_string())?;
        tx.commit()?;
        Ok(updated)
    }

    /// What the launch record holds for `execution_id`'s experiment arms.
    pub fn stored_experiment_arms(&self, execution_id: &str) -> Result<StoredExperimentArms> {
        let conn = self.connect()?;
        let (model, arms): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT model, experiment_arms FROM work_executions WHERE id = ?1",
                [execution_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .with_context(|| format!("execution {execution_id} not found reading its experiment arms"))?;
        // The same test the writer uses to tell a first launch from a later
        // one. An allocated driver with no model is not a launch.
        let launched = model.as_deref().is_some_and(|model| !model.is_empty());
        Ok(match (launched, arms) {
            (false, _) => StoredExperimentArms::NotLaunched,
            (true, None) => StoredExperimentArms::Unrecorded,
            (true, Some(text)) => StoredExperimentArms::Recorded(text),
        })
    }

    /// The PR family `execution` draws its experiment arms in: the chain root
    /// of its work item (see [`experiment_family_root`]).
    pub fn experiment_family_root(&self, execution: &WorkExecution) -> Result<String> {
        let conn = self.connect()?;
        experiment_family_root(&conn, &execution.kind, &execution.work_item_id)
    }

    /// The arm `family_root_id` already holds in each experiment: for every
    /// key the family's launched executions recorded, the value of the
    /// earliest launch that recorded one other than `stopped`.
    ///
    /// A launch reads this before it draws, so a family keeps the arm it was
    /// first assigned for as long as the experiment runs, whatever the flags
    /// say by the time a later execution launches. `stopped` is skipped
    /// because it records that the experiment was withdrawn from one
    /// execution, not an assignment. An unreadable stored set is skipped too:
    /// it cannot say what the family holds.
    pub fn experiment_family_recorded_arms(&self, family_root_id: &str) -> Result<BTreeMap<String, String>> {
        let conn = self.connect()?;
        let sql = format!(
            "{} SELECT e.experiment_arms
             FROM work_executions e
             WHERE e.experiment_arms IS NOT NULL
               AND e.model IS NOT NULL AND e.model != ''
               AND (
                   e.work_item_id IN (SELECT task_id FROM roots)
                   OR (e.kind = 'pr_review_guide' AND e.owner_task_id IN (SELECT task_id FROM roots))
               )
             ORDER BY CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), e.id",
            family_outcomes::family_cte("?1")
        );
        let mut statement = conn.prepare(&sql)?;
        let stored = statement.query_map([family_root_id], |row| row.get::<_, String>(0))?;
        let mut held = BTreeMap::new();
        for text in stored {
            let Some(arms) = parse_arm_set(&text?) else {
                continue;
            };
            for (key, arm) in arms {
                if arm != ARM_STOPPED {
                    held.entry(key).or_insert(arm);
                }
            }
        }
        Ok(held)
    }

    /// The driver of `family_root_id`'s first launched execution, or `None`
    /// when no execution in the family has launched yet.
    ///
    /// Reads `pr_family_outcomes.first_driver` first, falling back to the
    /// earliest launched execution in the family for families that predate the
    /// outcome ledger.
    pub fn experiment_family_first_driver(&self, family_root_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let ledger_driver: Option<String> = conn
            .query_row(
                "SELECT first_driver FROM pr_family_outcomes WHERE work_item_id = ?1",
                [family_root_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten()
            .filter(|driver: &String| !driver.is_empty());
        if ledger_driver.is_some() {
            return Ok(ledger_driver);
        }
        let sql = format!(
            "{} SELECT e.driver
             FROM work_executions e
             WHERE e.driver IS NOT NULL AND e.driver != ''
               AND e.model IS NOT NULL AND e.model != ''
               AND (
                   e.work_item_id IN (SELECT task_id FROM roots)
                   OR (e.kind = 'pr_review_guide' AND e.owner_task_id IN (SELECT task_id FROM roots))
               )
             ORDER BY CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), e.id
             LIMIT 1",
            family_outcomes::family_cte("?1")
        );
        let fallback: Option<String> = conn.query_row(&sql, [family_root_id], |row| row.get(0)).optional()?;
        Ok(fallback)
    }

    /// The [`ReasoningMode`] of `family_root_id` when it names a task/chore
    /// row with a valid reasoning mode, or `None` when the root is unclassified
    /// or is not a `tasks` row (for example a product, project, automation, or
    /// comment).
    pub fn experiment_family_root_reasoning(&self, family_root_id: &str) -> Result<Option<ReasoningMode>> {
        let conn = self.connect()?;
        let raw: Option<String> = conn
            .query_row("SELECT reasoning FROM tasks WHERE id = ?1", [family_root_id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        Ok(raw.as_deref().and_then(|s| s.parse::<ReasoningMode>().ok()))
    }

    /// Persist the sorted keys of registered experiments whose run-level
    /// predicate this run matched at launch (an empty list when none matched),
    /// plus the arm-independent routing qualification. Recorded per run so treatment and control runs that
    /// matched a narrow predicate can be identified symmetrically at readout
    /// time.
    pub fn record_run_experiment_matches(
        &self,
        run_id: &str,
        matched_experiments: &[String],
        investigation_routing_qualifies: Option<bool>,
    ) -> Result<()> {
        let mut sorted: Vec<&str> = matched_experiments.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        sorted.dedup();
        // Keep legacy arrays readable; the envelope adds an explicit boolean
        // so old missing measurements cannot be mistaken for non-matches.
        let encoded =
            serde_json::json!({"matches": sorted, "investigation_routing_qualifies": investigation_routing_qualifies})
                .to_string();
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_runs SET experiment_matches = ?2 WHERE id = ?1",
            params![run_id, encoded],
        )?;
        Ok(())
    }

    /// True once the startup dispatch-event effort backfill has completed its
    /// first full pass for this database. Rows without exact evidence
    /// intentionally remain NULL; the marker stops every restart from opening
    /// every per-execution mirror and reloading all rotated dispatch segments.
    pub fn execution_effort_backfill_completed(&self) -> Result<bool> {
        let conn = self.connect()?;
        let value = conn
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [EXECUTION_EFFORT_BACKFILL_COMPLETION_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value.as_deref() == Some(EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID))
    }

    /// Record that the dispatch-event effort backfill completed. The
    /// idempotent upsert also covers a crash after rows were written but
    /// before the marker was durable.
    pub fn mark_execution_effort_backfill_completed(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                EXECUTION_EFFORT_BACKFILL_COMPLETION_KEY,
                EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID
            ],
        )?;
        Ok(())
    }

    /// List executions with a recorded `driver` that still have both
    /// `effort_value` and `effort_source` NULL, for exact historical backfill
    /// from durable `pane_spawned` dispatch events.
    pub fn list_executions_for_effort_backfill(&self) -> Result<Vec<ExecutionEffortBackfillCandidate>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, kind, driver, model
             FROM work_executions
             WHERE driver IS NOT NULL
               AND TRIM(driver) != ''
               AND effort_value IS NULL
               AND effort_source IS NULL
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ExecutionEffortBackfillCandidate {
                execution_id: row.get(0)?,
                kind: row.get(1)?,
                driver: row.get(2)?,
                model: row.get(3)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Apply an exact historical backfill update to `work_executions` only when
    /// both `effort_value` and `effort_source` are still NULL (idempotent).
    /// Returns `true` when the row was updated.
    pub fn backfill_execution_effort(
        &self,
        execution_id: &str,
        effort_value: Option<&str>,
        effort_source: &str,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_executions
             SET effort_value = ?2,
                 effort_source = ?3
             WHERE id = ?1
               AND driver IS NOT NULL
               AND effort_value IS NULL
               AND effort_source IS NULL",
            params![execution_id, effort_value, effort_source],
        )?;
        Ok(updated == 1)
    }
}

fn canonical_arm_text(arms: &BTreeMap<String, String>) -> String {
    serde_json::to_string(arms).expect("a map of strings always serialises")
}

/// Mark keys of the stored arm set `stopped` where `incoming` says so. A stored
/// value that is NULL or unreadable is left alone: a later launch never fills in
/// arms the first one did not record.
fn stop_recorded_experiment_arms(
    tx: &rusqlite::Transaction<'_>,
    execution_id: &str,
    incoming: &BTreeMap<String, String>,
) -> Result<()> {
    let stored_text: Option<String> = tx.query_row(
        "SELECT experiment_arms FROM work_executions WHERE id = ?1",
        [execution_id],
        |row| row.get(0),
    )?;
    let Some(stored) = stored_text.as_deref().and_then(parse_arm_set) else {
        return Ok(());
    };
    let stopped = apply_stopped_keys(&stored, incoming);
    if stopped != stored {
        tx.execute(
            "UPDATE work_executions SET experiment_arms = ?2 WHERE id = ?1",
            params![execution_id, canonical_arm_text(&stopped)],
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "execution_launch_config_tests.rs"]
mod tests;
