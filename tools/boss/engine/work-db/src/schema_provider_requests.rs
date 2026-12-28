//! Storage for what each run sent through a model gateway, one row per run,
//! gateway and serving provider (see
//! `boss_engine_storage_values::provider_requests`).
//!
//! These are the gateway's own figures, kept beside `work_runs`' token columns
//! and never added into them. `reported_cost_nanos` excludes OpenRouter's 5.5%
//! card fee.

use super::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20261228_2318_run_provider_requests";

// `serving_provider = ''` holds the responses that named no provider.
const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS run_provider_requests (
    run_id              TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
    gateway             TEXT NOT NULL DEFAULT 'openrouter',
    serving_provider    TEXT NOT NULL,
    requests            INTEGER NOT NULL CHECK (requests >= 0),
    throttled           INTEGER NOT NULL CHECK (throttled >= 0),
    failed              INTEGER NOT NULL CHECK (failed >= 0),
    uncosted            INTEGER NOT NULL CHECK (uncosted >= 0),
    prompt_tokens       INTEGER NOT NULL CHECK (prompt_tokens >= 0),
    cached_tokens       INTEGER NOT NULL CHECK (cached_tokens >= 0),
    cache_write_tokens  INTEGER NOT NULL CHECK (cache_write_tokens >= 0),
    completion_tokens   INTEGER NOT NULL CHECK (completion_tokens >= 0),
    reported_cost_nanos INTEGER NOT NULL CHECK (reported_cost_nanos >= 0),
    PRIMARY KEY (run_id, gateway, serving_provider)
) WITHOUT ROWID";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(CREATE_TABLE)?;
    Ok(())
}
