//! Reference call from mono commit 09caf83b, retained only for comparable measurements.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    pub(crate) fn baseline_live_execution_ids_missing_start_samples(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<Vec<String>> {
        let rows = self.query_vec(
            "SELECT we.id FROM work_executions we
             WHERE COALESCE(we.host_id, 'local') = ?1
               AND we.status IN ('running', 'waiting_human')
               AND NOT EXISTS (
                   SELECT 1 FROM host_clock_samples s
                    WHERE s.execution_id = we.id
                      AND s.session_id = ?2
                      AND s.trigger IN ('execution_start', 'execution_recovery', 'execution_uncertain')
               )
             ORDER BY we.started_at ASC, we.id ASC",
            params![host_id, session_id],
            |row| row.get(0),
        )?;
        Ok(rows)
    }
}
