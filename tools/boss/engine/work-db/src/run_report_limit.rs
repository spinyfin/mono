//! Per-run submission allowance: when it starts again, and the durable record
//! of a run whose completion report was refused because it was used up.
//!
//! The caps (`check_rate_caps`) stop a worker that repeats itself. They must
//! not count work the engine asked for: every time the engine sends a live run
//! back for more, [`restart_allowance_in_tx`] retires the submissions made so
//! far, in the same transaction as the send-back, so a restart of the engine
//! can neither lose nor repeat it.
//!
//! A refused completion report leaves no `worker_proposals` row, so nothing
//! else in the engine can tell that the run tried to finish. The
//! `run_report_limits` row is that fact. It stays pending until the run ends
//! or is sent back for more work, and `boss-engine-completion` resolves it.

use super::schema_init::table_has_column;
use super::*;
use boss_protocol::{ProposalKind, ProposalSubmissionError, RunDoneProposalPayload};

pub(super) const MIGRATION_ID: &str = "20261229_1830_run_report_limit";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "worker_proposals", "allowance_retired")? {
        conn.execute_batch("ALTER TABLE worker_proposals ADD COLUMN allowance_retired INTEGER NOT NULL DEFAULT 0")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_report_limits (
             execution_id TEXT PRIMARY KEY NOT NULL,
             work_item_id TEXT NOT NULL,
             payload_json TEXT NOT NULL,
             refused_at   INTEGER NOT NULL,
             resolution   TEXT,
             resolved_at  INTEGER
         );
         CREATE INDEX IF NOT EXISTS run_report_limits_pending_idx
             ON run_report_limits(refused_at) WHERE resolution IS NULL;",
    )?;
    Ok(())
}

/// Why a pending limit record was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunReportLimitResolution {
    /// The run reached a terminal state.
    RunEnded,
    /// The engine sent the run back for more work, so it may report again.
    AllowanceRestarted,
}

impl RunReportLimitResolution {
    fn as_str(self) -> &'static str {
        match self {
            Self::RunEnded => "run_ended",
            Self::AllowanceRestarted => "allowance_restarted",
        }
    }
}

/// A live run whose completion report was refused at the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReportLimit {
    pub execution_id: String,
    pub work_item_id: String,
    /// The report the worker last tried to make, exactly as submitted.
    pub payload_json: String,
    /// Epoch seconds of the first refusal, or of the end of the last wait
    /// ([`WorkDb::defer_run_report_limit`]). Later refusals do not move it, so
    /// a worker that keeps trying cannot postpone the end of its run.
    pub refused_at: i64,
}

impl RunReportLimit {
    /// The refused report, or `None` if the stored text cannot be read.
    pub fn report(&self) -> Option<RunDoneProposalPayload> {
        serde_json::from_str(&self.payload_json).ok()
    }
}

/// Start `execution_id`'s submission allowance again because the engine sent
/// the run back for more work. The rows stay as history; only the caps stop
/// counting them.
pub(crate) fn restart_allowance_in_tx(conn: &Connection, execution_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE worker_proposals SET allowance_retired = 1 WHERE execution_id = ?1 AND allowance_retired = 0",
        [execution_id],
    )?;
    close_in_tx(conn, execution_id, RunReportLimitResolution::AllowanceRestarted)
}

/// [`restart_allowance_in_tx`] for the live runs that receive a project plan's
/// send-back: the run that submitted the plan, and any live run of the item
/// the feedback is addressed to.
pub(crate) fn restart_allowance_for_plan_feedback_in_tx(
    conn: &Connection,
    submitted_execution_id: &str,
    target_work_item_id: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id FROM work_executions
         WHERE status IN ('running', 'waiting_human') AND (id = ?1 OR work_item_id = ?2)",
    )?;
    let executions = stmt
        .query_map(params![submitted_execution_id, target_work_item_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for execution_id in executions {
        restart_allowance_in_tx(conn, &execution_id)?;
    }
    Ok(())
}

/// Remember that a completion report was refused at the limit.
pub(crate) fn record_in_tx(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    payload_json: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO run_report_limits (execution_id, work_item_id, payload_json, refused_at)
         VALUES (?1, ?2, ?3, CAST(?4 AS INTEGER))
         ON CONFLICT(execution_id) DO UPDATE SET
             payload_json = excluded.payload_json,
             refused_at = CASE WHEN resolution IS NULL THEN refused_at ELSE excluded.refused_at END,
             resolution = NULL,
             resolved_at = NULL",
        params![execution_id, work_item_id, payload_json, now_string()],
    )?;
    Ok(())
}

/// Tell the worker that nothing more is expected of it. Every way of declaring
/// completion shares the limit, so naming one here would send it in a circle.
pub(crate) fn settled_by_engine(mut refusal: ProposalSubmissionError) -> ProposalSubmissionError {
    refusal.message.push_str(
        "\nThe engine is settling this run itself: it checks what the run delivered, then either accepts this \
         report or ends the run as blocked with a question to the repo owner. Do not submit another completion \
         report. Stop here.",
    );
    refusal
}

pub(crate) fn is_pending_in_tx(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_report_limits WHERE execution_id = ?1 AND resolution IS NULL)",
        [execution_id],
        |row| row.get(0),
    )?)
}

fn close_in_tx(conn: &Connection, execution_id: &str, resolution: RunReportLimitResolution) -> Result<()> {
    conn.execute(
        "UPDATE run_report_limits SET resolution = ?2, resolved_at = CAST(?3 AS INTEGER)
         WHERE execution_id = ?1 AND resolution IS NULL",
        params![execution_id, resolution.as_str(), now_string()],
    )?;
    Ok(())
}

/// Open `question` on the item of a run that is being ended at its report
/// limit. A question normally arrives on an accepted completion report; a run
/// at the limit may have none, and without a question row the item would not
/// wait on the owner. Does nothing for any other run, or when the run already
/// asked something.
pub(crate) fn open_question_at_limit_in_tx(
    conn: &Connection,
    execution_id: &str,
    question: &boss_protocol::OperatorQuestion,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<()> {
    let at_limit_without_question: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_report_limits WHERE execution_id = ?1 AND resolution IS NULL)
            AND NOT EXISTS(SELECT 1 FROM operator_questions
                           WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper'))
            AND NOT EXISTS(SELECT 1 FROM operator_question_links WHERE execution_id = ?1 AND status = 'open')",
        [execution_id],
        |row| row.get(0),
    )?;
    if !at_limit_without_question {
        return Ok(());
    }
    let last_report: Option<String> = conn
        .query_row(
            "SELECT id FROM worker_proposals WHERE execution_id = ?1 AND kind = 'run_done'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let source = last_report.unwrap_or_else(|| format!("report-limit:{execution_id}"));
    crate::pr_flow::insert_question_with_liveness(
        conn,
        execution_id,
        &source,
        question,
        None,
        None,
        preserved_attentions,
    )?;
    Ok(())
}

impl WorkDb {
    /// See [`restart_allowance_in_tx`]. For send-backs that have no database
    /// transaction of their own, such as a message queued to a live worker.
    pub fn restart_run_report_allowance(&self, execution_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        restart_allowance_in_tx(&tx, execution_id)?;
        tx.commit()?;
        Ok(())
    }

    /// The pending limit record for `execution_id`, if its last completion
    /// report was refused at the limit and nothing has settled that since.
    pub fn pending_run_report_limit(&self, execution_id: &str) -> Result<Option<RunReportLimit>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT work_item_id, payload_json, refused_at FROM run_report_limits
                 WHERE execution_id = ?1 AND resolution IS NULL",
                [execution_id],
                |row| {
                    Ok(RunReportLimit {
                        execution_id: execution_id.to_owned(),
                        work_item_id: row.get(0)?,
                        payload_json: row.get(1)?,
                        refused_at: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Executions with a limit record pending since `refused_at_or_before`
    /// (epoch seconds), oldest refusal first.
    pub fn executions_with_pending_run_report_limit(&self, refused_at_or_before: i64) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT execution_id FROM run_report_limits
             WHERE resolution IS NULL AND refused_at <= ?1 ORDER BY refused_at",
        )?;
        Ok(stmt
            .query_map([refused_at_or_before], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Settle a limit record whose run has ended.
    pub fn close_run_report_limit(&self, execution_id: &str, resolution: RunReportLimitResolution) -> Result<()> {
        let conn = self.connect()?;
        close_in_tx(&conn, execution_id, resolution)
    }

    /// Start the clock of a pending limit record again, for a run that is
    /// legitimately waiting on a decision and must not be ended meanwhile.
    pub fn defer_run_report_limit(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE run_report_limits SET refused_at = CAST(?2 AS INTEGER)
             WHERE execution_id = ?1 AND resolution IS NULL",
            params![execution_id, now_string()],
        )?;
        Ok(())
    }

    /// Whether the caps would refuse this run's next `kind` submission.
    pub fn proposal_limit_reached(&self, execution_id: &str, kind: ProposalKind) -> Result<bool> {
        let conn = self.connect()?;
        let counts = crate::proposals::count_proposals_in_tx(&conn, execution_id, kind)?;
        Ok(boss_engine_proposal_validation::check_rate_caps(kind, counts).is_err())
    }

    /// Fill the run's completion-report allowance with rejected reports, as a
    /// worker that keeps repeating itself does.
    #[doc(hidden)]
    pub fn use_up_run_reports_for_test(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        for n in 0..boss_protocol::PROPOSAL_CAP_PER_KIND_PER_EXECUTION {
            conn.execute(
                "INSERT INTO worker_proposals
                     (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, decision_reason, created_at)
                 SELECT ?2, id, work_item_id, 'run_done', '{\"outcome\":\"delivered\",\"summary\":\"earlier\"}', ?2,
                        'rejected', 'not ready', ?3
                 FROM work_executions WHERE id = ?1",
                params![execution_id, format!("used-{n}-{execution_id}"), now_string()],
            )?;
        }
        Ok(())
    }

    /// Make a refused run look as if it was refused `secs` earlier.
    #[doc(hidden)]
    pub fn backdate_run_report_limit_for_test(&self, execution_id: &str, secs: i64) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE run_report_limits SET refused_at = refused_at - ?2 WHERE execution_id = ?1",
            params![execution_id, secs],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
