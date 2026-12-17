//! A change counter for stored token usage. Readers that cache or display
//! usage compare it to learn that something was reported since they last
//! looked, without scanning any rows.

use std::sync::atomic::Ordering;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::WorkDb;

impl WorkDb {
    /// Grows each time this handle or a clone of it stores different token
    /// usage. Rewriting the same figures does not move it.
    pub fn usage_generation(&self) -> u64 {
        self.usage_generation.load(Ordering::Relaxed)
    }

    pub(crate) fn note_usage_changed(&self) {
        self.usage_generation.fetch_add(1, Ordering::Relaxed);
    }
}

/// The token figures stored for one run and its review-guide attempt.
pub(crate) fn run_usage_fingerprint(conn: &Connection, execution_id: &str, run_id: Option<&str>) -> Result<String> {
    let run: Option<String> = conn
        .prepare_cached(
            "SELECT json_array(input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                               rounds, model, usage_unavailable)
             FROM work_runs WHERE id = ?1",
        )?
        .query_row(params![run_id], |row| row.get(0))
        .optional()?;
    let attempt: Option<String> = conn
        .prepare_cached("SELECT json_array(provider_usage_json) FROM pr_review_guide_attempts WHERE execution_id = ?1")?
        .query_row(params![execution_id], |row| row.get(0))
        .optional()?;
    Ok(format!("{run:?}{attempt:?}"))
}

/// The token totals stored for one coordinator session.
pub(crate) fn session_usage_fingerprint(conn: &Connection, session_id: &str) -> Result<String> {
    Ok(conn
        .prepare_cached(
            "SELECT json_array(COUNT(*), TOTAL(input_tokens), TOTAL(output_tokens),
                               TOTAL(cache_creation_tokens), TOTAL(cache_read_tokens), TOTAL(rounds))
             FROM coordinator_usage_slices WHERE session_id = ?1",
        )?
        .query_row(params![session_id], |row| row.get(0))?)
}

#[cfg(test)]
mod tests {
    use boss_engine_storage_values::RunCostSnapshot;

    use crate::coordinator_usage::{CoordinatorSessionSnapshot, CoordinatorUsageSlice};
    use crate::utility_call_usage::UtilityCallUsageInput;

    use super::*;

    #[test]
    fn recorded_usage_moves_the_generation_only_when_figures_change() {
        let db = WorkDb::open_in_memory().unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
             VALUES ('exec_1', 'wi_1', 'answer_agent', 'running', 'https://example.invalid/repo.git', '1', 'claude')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
             VALUES ('run_1', 'exec_1', 'agent', 'running', '1')",
            [],
        )
        .unwrap();
        drop(conn);

        let snapshot = |input| RunCostSnapshot {
            input_tokens: Some(input),
            output_tokens: Some(1),
            ..Default::default()
        };
        let reader = db.clone();
        db.set_run_cost_snapshot("exec_1", snapshot(10)).unwrap();
        assert_eq!(reader.usage_generation(), 1);
        db.set_run_cost_snapshot("exec_1", snapshot(10)).unwrap();
        assert_eq!(reader.usage_generation(), 1, "a repeated report changes nothing");
        db.set_run_cost_snapshot("exec_1", snapshot(20)).unwrap();
        assert_eq!(reader.usage_generation(), 2);

        let session = CoordinatorSessionSnapshot::builder()
            .session_id("session_1")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("session_1")
                    .source("claude_transcript")
                    .driver("claude")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_650)
                    .last_event_at(3_650)
                    .model("claude-opus-4-6")
                    .input_tokens(5)
                    .build(),
            ])
            .build();
        db.upsert_coordinator_session_usage(&session).unwrap();
        assert_eq!(reader.usage_generation(), 3);
        db.upsert_coordinator_session_usage(&session).unwrap();
        assert_eq!(reader.usage_generation(), 3);

        let call = UtilityCallUsageInput::builder()
            .call_id("msg_1")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(3_700)
            .input_tokens(7)
            .build();
        db.record_utility_call_usage(&call).unwrap();
        assert_eq!(reader.usage_generation(), 4);
        db.record_utility_call_usage(&call).unwrap();
        assert_eq!(reader.usage_generation(), 4, "a replayed response changes nothing");
    }
}
