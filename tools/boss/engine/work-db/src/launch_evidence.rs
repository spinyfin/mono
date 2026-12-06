//! Immutable launch inputs, separate from the sticky execution/family assignment.
use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TreatmentApplication {
    Applied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    NotApplied {
        reason: String,
    },
}

impl TreatmentApplication {
    pub fn applied(channel: Option<&str>) -> Self {
        Self::Applied {
            channel: channel.map(str::to_owned),
        }
    }

    pub fn not_applied(reason: impl Into<String>) -> Self {
        Self::NotApplied { reason: reason.into() }
    }

    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn channel(&self) -> Option<&str> {
        match self {
            Self::Applied { channel } => channel.as_deref(),
            Self::NotApplied { .. } => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Applied { .. } => None,
            Self::NotApplied { reason } => Some(reason.as_str()),
        }
    }
}

pub type TreatmentApplications = BTreeMap<String, TreatmentApplication>;

/// A prepared launch is evidence of inputs handed to the launch path, not proof
/// that the driver accepted its prompt. Confirmation is tracked separately.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct LaunchEvidenceInput<'a> {
    pub execution_id: &'a str,
    pub driver: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    pub arms: Option<&'a str>,
    pub applications: &'a TreatmentApplications,
    pub transport: &'a str,
    pub instruction_payload: Option<&'a str>,
    #[builder(default)]
    pub instruction_payloads: &'a [boss_protocol::LaunchInstructionPayload],
    #[builder(default)]
    pub experiment_directives: &'a [boss_protocol::LaunchExperimentDirective],
    pub launch_options: Option<&'a boss_protocol::LaunchOptionsSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct LaunchEvidenceSummary {
    pub launch_id: i64,
    pub run_id: Option<String>,
    pub driver: String,
    pub model: String,
    pub transport: String,
    pub created_at: String,
    pub prompt_bytes: u64,
    pub prompt_pruned_at: Option<String>,
    pub arms: Option<String>,
    pub applications: TreatmentApplications,
    pub instruction_payload: Option<String>,
    #[builder(default)]
    pub instruction_payloads: Vec<boss_protocol::LaunchInstructionPayload>,
    #[builder(default)]
    pub experiment_directives: Vec<boss_protocol::LaunchExperimentDirective>,
    pub launch_options: Option<boss_protocol::LaunchOptionsSummary>,
}

/// Result of reading one launch's prompt body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPrompt {
    /// No such launch for this execution.
    NotFound,
    /// The launch's metadata and outcomes are kept, but its prompt body was
    /// removed by the retention sweep. `prompt_bytes` in the summary still
    /// records its original size.
    Pruned,
    Text(String),
}

/// Prompt bodies (which can be multi-MB) are kept this long after the launch;
/// afterwards only the metadata, byte size and treatment outcomes remain.
pub const LAUNCH_PROMPT_RETENTION_SECS: i64 = 14 * 24 * 60 * 60;

/// No record means evidence is missing, including launches predating storage.
/// Never reconstruct application from a sticky execution arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredLaunchEvidence {
    Missing,
    Recorded(Vec<LaunchEvidenceSummary>),
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS worker_launch_evidence (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            run_id TEXT,
            driver TEXT NOT NULL,
            model TEXT NOT NULL,
            transport TEXT NOT NULL,
            created_at TEXT NOT NULL,
            prompt TEXT,
            prompt_bytes INTEGER NOT NULL,
            arms TEXT,
            applications TEXT NOT NULL,
            prompt_pruned_at TEXT,
            instruction_payload TEXT,
            instruction_payloads TEXT,
            experiment_directives TEXT,
            launch_options TEXT
        );
        CREATE INDEX IF NOT EXISTS worker_launch_evidence_execution ON worker_launch_evidence(execution_id, id);",
    )?;
    Ok(())
}

pub(super) fn migrate_instructions_and_options(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "worker_launch_evidence", "instruction_payload")? {
        conn.execute_batch("ALTER TABLE worker_launch_evidence ADD COLUMN instruction_payload TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "worker_launch_evidence", "launch_options")? {
        conn.execute_batch("ALTER TABLE worker_launch_evidence ADD COLUMN launch_options TEXT")?;
    }
    Ok(())
}

pub(super) fn migrate_instruction_channels(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "worker_launch_evidence", "instruction_payloads")? {
        conn.execute_batch("ALTER TABLE worker_launch_evidence ADD COLUMN instruction_payloads TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "worker_launch_evidence", "experiment_directives")? {
        conn.execute_batch("ALTER TABLE worker_launch_evidence ADD COLUMN experiment_directives TEXT")?;
    }
    Ok(())
}

fn parse_launch_json<T: serde::de::DeserializeOwned>(
    execution_id: &str,
    launch_id: i64,
    kind: &str,
    raw: &str,
) -> Option<T> {
    match serde_json::from_str(raw) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            tracing::warn!(%execution_id, launch_id, kind, %err, "unreadable launch evidence JSON");
            None
        }
    }
}

pub(crate) fn latest_launch_applications_on(
    conn: &Connection,
    ids: &[&str],
) -> Result<BTreeMap<String, (i64, TreatmentApplications)>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT execution_id, id, applications FROM worker_launch_evidence
         WHERE id IN (SELECT MAX(id) FROM worker_launch_evidence
                      WHERE execution_id IN (SELECT value FROM json_each(?1)) GROUP BY execution_id)",
    )?;
    let rows = stmt
        .query_map([query_ensure::id_array(ids)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut latest = BTreeMap::new();
    for (execution_id, launch_id, applications) in rows {
        // Unreadable outcomes read as missing evidence, not as "applied".
        if let Some(applications) = parse_launch_json(&execution_id, launch_id, "applications", &applications) {
            latest.insert(execution_id, (launch_id, applications));
        }
    }
    Ok(latest)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Append before delivery; never overwrite evidence on retry or relaunch.
    pub fn record_launch_evidence(&self, input: &LaunchEvidenceInput<'_>) -> Result<i64> {
        let conn = self.connect()?;
        if let Some(arms) = input.arms {
            let arms = execution_launch_config::parse_arm_set(arms)
                .context("launch evidence requires canonical experiment arms")?;
            anyhow::ensure!(
                arms.keys().eq(input.applications.keys()),
                "launch evidence requires an outcome for every assigned experiment"
            );
        }
        let launch_options_json = input
            .launch_options
            .filter(|options| !options.is_empty())
            .map(serde_json::to_string)
            .transpose()?;
        let instruction_payloads_json = (!input.instruction_payloads.is_empty())
            .then(|| serde_json::to_string(input.instruction_payloads))
            .transpose()?;
        let experiment_directives_json = (!input.experiment_directives.is_empty())
            .then(|| serde_json::to_string(input.experiment_directives))
            .transpose()?;
        conn.execute(
            "INSERT INTO worker_launch_evidence
             (execution_id, run_id, driver, model, transport, created_at, prompt, arms, applications, prompt_bytes, instruction_payload, instruction_payloads, experiment_directives, launch_options)
             VALUES (?1, (SELECT id FROM work_runs WHERE execution_id = ?1 AND status = 'active'
                          ORDER BY rowid DESC LIMIT 1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                input.execution_id,
                input.driver,
                input.model,
                input.transport,
                now_string(),
                input.prompt,
                input.arms,
                serde_json::to_string(input.applications)?,
                input.prompt.len() as i64,
                input.instruction_payload,
                instruction_payloads_json,
                experiment_directives_json,
                launch_options_json,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Drop prompt bodies of launches older than `max_age_secs`, keeping every
    /// other column so history and outcomes stay readable. Idempotent; returns
    /// the number of bodies removed.
    pub fn prune_launch_prompts(&self, now_epoch: i64, max_age_secs: i64) -> Result<usize> {
        let cutoff = now_epoch.saturating_sub(max_age_secs);
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE worker_launch_evidence SET prompt = NULL, prompt_pruned_at = ?2
             WHERE prompt IS NOT NULL AND CAST(created_at AS INTEGER) < ?1",
            params![cutoff, now_epoch.to_string()],
        )?)
    }

    /// Newest-first, at most 100 summaries; prompt bodies never enter this read.
    pub fn launch_evidence(&self, execution_id: &str, before: Option<i64>, limit: u32) -> Result<StoredLaunchEvidence> {
        anyhow::ensure!((1..=100).contains(&limit), "launch evidence limit must be 1..=100");
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, run_id, driver, model, transport, created_at, prompt_bytes, arms, applications, prompt_pruned_at,
                    instruction_payload, instruction_payloads, experiment_directives, launch_options
             FROM worker_launch_evidence WHERE execution_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![execution_id, before.unwrap_or(i64::MAX), limit], |row| {
            Ok((
                LaunchEvidenceSummary {
                    launch_id: row.get(0)?,
                    run_id: row.get(1)?,
                    driver: row.get(2)?,
                    model: row.get(3)?,
                    transport: row.get(4)?,
                    created_at: row.get(5)?,
                    prompt_bytes: row.get(6)?,
                    arms: row.get(7)?,
                    applications: BTreeMap::new(),
                    prompt_pruned_at: row.get(9)?,
                    instruction_payload: row.get(10)?,
                    instruction_payloads: Vec::new(),
                    experiment_directives: Vec::new(),
                    launch_options: None,
                },
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
            ))
        })?;
        let mut summaries = Vec::new();
        for row in rows {
            let (mut summary, applications, instruction_payloads, experiment_directives, launch_options) = row?;
            summary.applications =
                parse_launch_json(execution_id, summary.launch_id, "applications", &applications).unwrap_or_default();
            summary.instruction_payloads = instruction_payloads
                .as_deref()
                .and_then(|raw| parse_launch_json(execution_id, summary.launch_id, "instruction_payloads", raw))
                .unwrap_or_default();
            summary.experiment_directives = experiment_directives
                .as_deref()
                .and_then(|raw| parse_launch_json(execution_id, summary.launch_id, "experiment_directives", raw))
                .unwrap_or_default();
            summary.launch_options = launch_options
                .as_deref()
                .and_then(|raw| parse_launch_json(execution_id, summary.launch_id, "launch_options", raw));
            summaries.push(summary);
        }
        let has_history = !summaries.is_empty()
            || conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_launch_evidence WHERE execution_id = ?1)",
                [execution_id],
                |row| row.get::<_, bool>(0),
            )?;
        Ok(if !has_history {
            StoredLaunchEvidence::Missing
        } else {
            StoredLaunchEvidence::Recorded(summaries)
        })
    }

    /// The newest launch's outcomes for each of `ids`, in one read that never
    /// touches prompt bodies. An execution with no recorded launch is absent.
    pub fn latest_launch_applications(&self, ids: &[&str]) -> Result<BTreeMap<String, (i64, TreatmentApplications)>> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.connect()?;
        latest_launch_applications_on(&conn, ids)
    }

    /// Read exactly one prompt, with an explicit byte bound (maximum 16 MiB).
    /// Oversized prompts are errors, never silently truncated history.
    pub fn launch_prompt(&self, execution_id: &str, launch_id: i64, max_bytes: u32) -> Result<LaunchPrompt> {
        anyhow::ensure!(max_bytes <= 16 * 1024 * 1024, "prompt read bound exceeds 16 MiB");
        let conn = self.connect()?;
        let row: Option<(u64, Option<String>, bool)> = conn
            .query_row(
                "SELECT prompt_bytes,
                    CASE WHEN prompt_bytes <= ?3 THEN prompt END,
                    prompt IS NULL
             FROM worker_launch_evidence WHERE execution_id = ?1 AND id = ?2",
                params![execution_id, launch_id, max_bytes],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        match row {
            None => Ok(LaunchPrompt::NotFound),
            Some((bytes, prompt, pruned)) => {
                anyhow::ensure!(
                    pruned || bytes <= u64::from(max_bytes),
                    "prompt exceeds requested byte bound"
                );
                Ok(prompt.map_or(LaunchPrompt::Pruned, LaunchPrompt::Text))
            }
        }
    }
}

#[cfg(test)]
#[path = "launch_evidence_tests.rs"]
mod tests;
