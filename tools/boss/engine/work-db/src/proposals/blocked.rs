//! Read the blocker evidence and summary retained by terminal declarations.

use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Exact failed command retained with the accepted terminal declaration.
    pub fn execution_blocked_command_evidence(
        &self,
        execution_id: &str,
    ) -> Result<Option<boss_protocol::BlockedCommandEvidence>> {
        let conn = self.connect()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT json_extract(payload_json, '$.blocked_command_evidence')
             FROM worker_proposals WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
             ORDER BY rowid DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        value
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    /// One-line summary from this execution's latest applied `run_done` proposal.
    pub fn execution_run_done_summary(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let payload_json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals
                 WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
                 ORDER BY rowid DESC LIMIT 1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload_json) = payload_json else {
            return Ok(None);
        };
        let payload: boss_protocol::RunDoneProposalPayload = match serde_json::from_str(&payload_json) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(execution_id, %err, "run_done: applied payload_json did not parse for summary");
                return Ok(None);
            }
        };
        Ok(Some(payload.summary).filter(|s| !s.trim().is_empty()))
    }
}
