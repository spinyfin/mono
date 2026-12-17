//! A change counter for stored token usage. Readers that cache or display
//! usage compare it to learn that something was reported since they last
//! looked, without scanning any rows.

use std::fmt::Write as _;
use std::sync::atomic::Ordering;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::WorkDb;

#[cfg(all(test, boss_scale_tests))]
mod overview_scale_tests;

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

/// Columns that only say when a row was written. Everything else counts, so a
/// column added to these tables is covered without being listed here.
const WRITE_STAMPS: [&str; 2] = ["updated_at", "usage_updated_at"];

/// The values of every row `sql` selects, write stamps aside.
fn rows_fingerprint(conn: &Connection, sql: &str, key: Option<&str>) -> Result<String> {
    let mut stmt = conn.prepare_cached(sql)?;
    let columns: Vec<usize> = stmt
        .column_names()
        .iter()
        .enumerate()
        .filter(|(_, name)| !WRITE_STAMPS.contains(name))
        .map(|(index, _)| index)
        .collect();
    let mut rows = stmt.query(params![key])?;
    let mut fingerprint = String::new();
    while let Some(row) = rows.next()? {
        for &index in &columns {
            write!(fingerprint, "{:?};", row.get_ref(index)?)?;
        }
        fingerprint.push('\n');
    }
    Ok(fingerprint)
}

/// The usage stored for one run and its review-guide attempt.
pub(crate) fn run_usage_fingerprint(conn: &Connection, execution_id: &str, run_id: Option<&str>) -> Result<String> {
    let run = rows_fingerprint(conn, "SELECT * FROM work_runs WHERE id = ?1", run_id)?;
    let attempt = rows_fingerprint(
        conn,
        "SELECT provider_usage_json FROM pr_review_guide_attempts WHERE execution_id = ?1",
        Some(execution_id),
    )?;
    Ok(format!("{run}|{attempt}"))
}

/// The usage stored for one coordinator session.
pub(crate) fn session_usage_fingerprint(conn: &Connection, session_id: &str) -> Result<String> {
    rows_fingerprint(
        conn,
        "SELECT * FROM coordinator_usage_slices WHERE session_id = ?1
         ORDER BY bucket_start_epoch_s, model_key",
        Some(session_id),
    )
}

#[cfg(test)]
mod tests {
    use boss_engine_storage_values::RunCostSnapshot;
    use boss_engine_storage_values::provider_credits::{
        ProviderCreditAmount, ProviderCreditPortion, ProviderCreditRecord, ProviderCreditSource, ProviderCreditUnit,
    };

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

        // Figures the window shows besides the token totals.
        let with_context = || RunCostSnapshot {
            peak_context_tokens: Some(900),
            tool_calls_json: Some("{}".to_owned()),
            ..snapshot(20)
        };
        db.set_run_cost_snapshot("exec_1", with_context()).unwrap();
        assert_eq!(reader.usage_generation(), 4);
        db.set_run_cost_snapshot("exec_1", with_context()).unwrap();
        assert_eq!(reader.usage_generation(), 4);

        let credits = |amount| ProviderCreditRecord {
            unit: ProviderCreditUnit::KiroCredit,
            session_id: "session_1".to_owned(),
            turn_id: None,
            cli_version: None,
            amounts: vec![ProviderCreditAmount {
                portion: ProviderCreditPortion::Main,
                amount,
                source: ProviderCreditSource::SessionUsage,
            }],
        };
        db.record_provider_credits("exec_1", &credits(1.0)).unwrap();
        assert_eq!(reader.usage_generation(), 5);
        db.record_provider_credits("exec_1", &credits(1.0)).unwrap();
        assert_eq!(reader.usage_generation(), 5);
        db.record_provider_credits("exec_1", &credits(2.0)).unwrap();
        assert_eq!(reader.usage_generation(), 6);

        let call = UtilityCallUsageInput::builder()
            .call_id("msg_1")
            .utility_task("review_guide")
            .provider("anthropic")
            .model("claude-haiku-5-5")
            .created_at_epoch_s(3_700)
            .input_tokens(7)
            .build();
        db.record_utility_call_usage(&call).unwrap();
        assert_eq!(reader.usage_generation(), 7);
        db.record_utility_call_usage(&call).unwrap();
        assert_eq!(reader.usage_generation(), 7, "a replayed response changes nothing");
    }
}
