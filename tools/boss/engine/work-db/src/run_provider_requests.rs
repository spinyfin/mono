//! Writes and reads of per-run model-gateway figures (see
//! `schema_provider_requests`).
//!
//! The caller passes the sums of an execution's whole request log, which is only
//! ever appended to, so a sync replaces what is stored instead of adding to it:
//! reading the same log again changes nothing. Nothing here reads or writes a
//! token column on `work_runs`.

use boss_engine_storage_values::provider_requests::ProviderRequestRecord;

use super::*;
use crate::run_rows::resolve_run_id_for_execution_hooks;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Store `records` against the execution's hook-target run row, replacing
    /// every row stored for any of the execution's runs: the log covers the
    /// whole execution, so rows left on an earlier run would be counted twice.
    ///
    /// Returns `true` when the stored rows changed, and `false`, writing
    /// nothing, when they already match, `records` is empty or the execution has
    /// no run row yet.
    pub fn sync_provider_requests(&self, execution_id: &str, records: &[ProviderRequestRecord]) -> Result<bool> {
        if records.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            return Ok(false);
        };
        let mut desired: Vec<(String, ProviderRequestRecord)> =
            records.iter().map(|record| (run_id.clone(), record.clone())).collect();
        desired.sort_by(|(_, a), (_, b)| (&a.gateway, &a.serving_provider).cmp(&(&b.gateway, &b.serving_provider)));
        if select_provider_requests(&tx, execution_id)? == desired {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM run_provider_requests
              WHERE run_id IN (SELECT id FROM work_runs WHERE execution_id = ?1)",
            [execution_id],
        )?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO run_provider_requests
                     (run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                      prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens,
                      reported_cost_nanos)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for (run_id, record) in &desired {
                insert.execute(params![
                    run_id,
                    record.gateway,
                    record.serving_provider,
                    record.requests,
                    record.throttled,
                    record.failed,
                    record.uncosted,
                    record.prompt_tokens,
                    record.cached_tokens,
                    record.cache_write_tokens,
                    record.completion_tokens,
                    record.reported_cost_nanos,
                ])?;
            }
        }
        tx.commit()?;
        self.note_usage_changed();
        Ok(true)
    }

    /// The rows stored for the execution's runs, each with its run id, in
    /// gateway and serving-provider order.
    pub fn provider_requests_for_execution(&self, execution_id: &str) -> Result<Vec<(String, ProviderRequestRecord)>> {
        let conn = self.connect()?;
        select_provider_requests(&conn, execution_id)
    }
}

sql_table_mapper! {
    const PROVIDER_REQUEST_COLUMNS columns "p.";
    fn map_provider_request_record -> ProviderRequestRecord {
        gateway, serving_provider, requests, throttled, failed, uncosted, prompt_tokens, cached_tokens,
        cache_write_tokens, completion_tokens, reported_cost_nanos,
    }
}

fn select_provider_requests(conn: &Connection, execution_id: &str) -> Result<Vec<(String, ProviderRequestRecord)>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {PROVIDER_REQUEST_COLUMNS}, p.run_id
           FROM run_provider_requests p
           JOIN work_runs r ON r.id = p.run_id
          WHERE r.execution_id = ?1
          ORDER BY p.gateway, p.serving_provider, p.run_id"
    ))?;
    let rows = stmt.query_map([execution_id], |row| {
        Ok((row.get(11)?, map_provider_request_record(row)?))
    })?;
    rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}
