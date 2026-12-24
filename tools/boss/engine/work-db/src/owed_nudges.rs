//! Nudges the engine still owes a live run.
//!
//! Most nudge bookkeeping is in memory: the next Stop rebuilds it. That does
//! not hold for a worker that is idle because it was not told something, since
//! it produces no further Stop. A row here keeps such a nudge until the worker
//! has received it, so the recurring sweep can send it, also after an engine
//! restart. There is at most one row per execution; a newer one replaces it.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261223_2045_owed_nudges";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_owed_nudges (
            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
            probe_text TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            bound_pr_url TEXT,
            proceed_outcome TEXT NOT NULL,
            build_wait_since_epoch INTEGER
        )",
    )?;
    Ok(())
}

pub(crate) const DECLARATION_ID_MIGRATION_ID: &str = "20261224_0050_owed_nudge_declaration_id";

pub(crate) fn migrate_declaration_id(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "execution_owed_nudges", "declaration_id")? {
        conn.execute_batch("ALTER TABLE execution_owed_nudges ADD COLUMN declaration_id TEXT")?;
    }
    Ok(())
}

/// One owed nudge: what to send, and what the handler reports once it has.
#[derive(Clone, Debug, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OwedNudge {
    pub execution_id: String,
    pub probe_text: String,
    pub fingerprint: String,
    pub bound_pr_url: Option<String>,
    /// The completion handler's outcome, in its own encoding.
    pub proceed_outcome: String,
    /// When the build wait holding this nudge was first seen. `None` for a
    /// nudge that must not be held by wording or background processes, such
    /// as a refused done report.
    pub build_wait_since_epoch: Option<i64>,
    /// The done report in force when the nudge was recorded. Only a different,
    /// later one supersedes the nudge.
    pub declaration_id: Option<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn upsert_owed_nudge(&self, nudge: &OwedNudge) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO execution_owed_nudges
                 (execution_id, probe_text, fingerprint, bound_pr_url, proceed_outcome, build_wait_since_epoch,
                  declaration_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(execution_id) DO UPDATE SET
                 probe_text = excluded.probe_text,
                 fingerprint = excluded.fingerprint,
                 bound_pr_url = excluded.bound_pr_url,
                 proceed_outcome = excluded.proceed_outcome,
                 build_wait_since_epoch = excluded.build_wait_since_epoch,
                 declaration_id = excluded.declaration_id",
            params![
                nudge.execution_id,
                nudge.probe_text,
                nudge.fingerprint,
                nudge.bound_pr_url,
                nudge.proceed_outcome,
                nudge.build_wait_since_epoch,
                nudge.declaration_id,
            ],
        )?;
        Ok(())
    }

    pub fn owed_nudge(&self, execution_id: &str) -> Result<Option<OwedNudge>> {
        let nudge = self
            .connect()?
            .query_row(
                "SELECT execution_id, probe_text, fingerprint, bound_pr_url, proceed_outcome, build_wait_since_epoch,
                        declaration_id
                 FROM execution_owed_nudges WHERE execution_id = ?1",
                [execution_id],
                |row| {
                    Ok(OwedNudge {
                        execution_id: row.get(0)?,
                        probe_text: row.get(1)?,
                        fingerprint: row.get(2)?,
                        bound_pr_url: row.get(3)?,
                        proceed_outcome: row.get(4)?,
                        build_wait_since_epoch: row.get(5)?,
                        declaration_id: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(nudge)
    }

    pub fn owed_nudge_execution_ids(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare("SELECT execution_id FROM execution_owed_nudges ORDER BY execution_id")?;
        let ids = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    pub fn delete_owed_nudge(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM execution_owed_nudges WHERE execution_id = ?1",
            [execution_id],
        )?;
        Ok(())
    }
}
