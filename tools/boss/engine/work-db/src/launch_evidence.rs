//! Immutable launch inputs, separate from the sticky execution/family assignment.
use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "snake_case")]
pub enum TreatmentApplication {
    Applied,
    NotApplied(String),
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
    pub arms: Option<String>,
    pub applications: TreatmentApplications,
}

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
            prompt TEXT NOT NULL,
            prompt_bytes INTEGER NOT NULL,
            arms TEXT,
            applications TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS worker_launch_evidence_execution ON worker_launch_evidence(execution_id, id);",
    )?;
    Ok(())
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
        conn.execute(
            "INSERT INTO worker_launch_evidence
             (execution_id, run_id, driver, model, transport, created_at, prompt, arms, applications, prompt_bytes)
             VALUES (?1, (SELECT id FROM work_runs WHERE execution_id = ?1 AND status = 'active'
                          ORDER BY rowid DESC LIMIT 1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                input.execution_id,
                input.driver,
                input.model,
                input.transport,
                now_string(),
                input.prompt,
                input.arms,
                serde_json::to_string(input.applications)?,
                input.prompt.len() as i64
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Newest-first, at most 100 summaries; prompt bodies never enter this read.
    pub fn launch_evidence(&self, execution_id: &str, before: Option<i64>, limit: u32) -> Result<StoredLaunchEvidence> {
        anyhow::ensure!((1..=100).contains(&limit), "launch evidence limit must be 1..=100");
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, run_id, driver, model, transport, created_at, prompt_bytes, arms, applications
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
                },
                row.get::<_, String>(8)?,
            ))
        })?;
        let mut summaries = Vec::new();
        for row in rows {
            let (mut summary, applications) = row?;
            summary.applications = serde_json::from_str(&applications)?;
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

    /// Read exactly one prompt, with an explicit byte bound (maximum 16 MiB).
    /// Oversized prompts are errors, never silently truncated history.
    pub fn launch_prompt(&self, execution_id: &str, launch_id: i64, max_bytes: u32) -> Result<Option<String>> {
        anyhow::ensure!(max_bytes <= 16 * 1024 * 1024, "prompt read bound exceeds 16 MiB");
        let conn = self.connect()?;
        let row: Option<(u64, Option<String>)> = conn
            .query_row(
                "SELECT prompt_bytes,
                    CASE WHEN prompt_bytes <= ?3 THEN prompt END
             FROM worker_launch_evidence WHERE execution_id = ?1 AND id = ?2",
                params![execution_id, launch_id, max_bytes],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((bytes, prompt)) => {
                anyhow::ensure!(bytes <= u64::from(max_bytes), "prompt exceeds requested byte bound");
                Ok(prompt)
            }
        }
    }
}

#[cfg(test)]
#[path = "launch_evidence_tests.rs"]
mod tests;
