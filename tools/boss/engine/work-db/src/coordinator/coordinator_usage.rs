//! Durable per-session, per-hour-bucket coordinator token usage storage.
//!
//! Unlike worker runs, the Boss coordinator has no `tasks` or `work_executions`
//! row and stays alive for hours or days across compactions and subagent
//! delegations. Storing one row per `(session_id, bucket_start_epoch_s,
//! model_key)` gives:
//!
//! * exact alignment with `GetTokenUsageSeries` (`hour` is the finest bucket
//!   width, so every hour/day/week/month bucket maps cleanly without splitting),
//! * accurate per-model attribution when the coordinator delegates subagents
//!   to another model (e.g. Haiku/Sonnet under an Opus coordinator),
//! * idempotent upserts across repeated transcript reads and engine restarts
//!   (assignments, never increments — no double counting), and
//! * survival across coordinator restarts, handoffs, and transcript deletion.
//!
//! **Window granularity.** A slice is one whole UTC hour, so a reporting window
//! `[since, until)` contains the slices whose hour *starts* inside it
//! (`bucket_start_epoch_s`). That key never changes once written, so later chunks cannot move a
//! message into a different reporting window. Totals can still grow as delayed
//! chunks arrive. An
//! hour-aligned window is exact and a window edge that falls mid-hour is
//! resolved to the hour boundary rather than splitting the hour.
//!
//! Identified message and duration facts are retained and summed, so a missing
//! subagent does not hide newly appended parent usage. Coverage gaps are durable.
//! Legacy aggregate-only slices remain an explicitly incomplete floor because
//! their missing message identities cannot be reconstructed safely.
//!
//! **Never lose known usage.** A snapshot built from an incomplete read
//! carries a `capture_gap`; it is merged into the stored slices (per-column
//! maximum for legacy aggregate-only sources) and marks them with the gap
//! reason instead of replacing them. A full replacement that would lower a
//! session's stored totals is downgraded to that merge.

use anyhow::Result;
use boss_engine_storage_values::CostRunRecord;
use boss_protocol::{
    BG_COORDINATOR_EXECUTION_ID_PREFIX, BG_COORDINATOR_USAGE_KIND, COORDINATOR_USAGE_KIND,
    coordinator_session_label_for,
};
use boss_usage_report::{RecordedDriver, UsageRunRecord};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::WorkDb;
use crate::schema_init::table_has_column;

/// Unique migration id for [`migrate`].
pub(crate) const MIGRATION_ID: &str = "20261127_2035_coordinator_usage_slices";

/// Unique migration id for [`migrate_facts_typed_and_indexes`].
pub(crate) const FACTS_TYPED_AND_INDEXES_MIGRATION_ID: &str = "20261128_0235_coordinator_usage_facts_typed_and_indexes";

/// Unique migration id for [`migrate_context_events`].
pub(crate) const CONTEXT_EVENTS_MIGRATION_ID: &str = "20261130_1500_coordinator_usage_context_events";

/// Unique migration id for [`migrate_kind`].
pub(crate) const KIND_MIGRATION_ID: &str = "20261205_1800_coordinator_usage_kind";

fn default_coordinator_kind() -> String {
    COORDINATOR_USAGE_KIND.to_owned()
}

const MISSING_FACTS_GAP: &str = "Previously captured transcript contributions are missing; retained known usage";
const LEGACY_FLOOR_GAP: &str =
    "Legacy aggregate usage lacks message identities; totals retain a known floor and may omit missing-source usage";

pub use boss_protocol::{COORDINATOR_EXECUTION_ID_PREFIX, COORDINATOR_UNREADABLE_SPAWN_PREFIX};

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_usage_slices (
             id TEXT NOT NULL UNIQUE,
             session_id TEXT NOT NULL,
             spawn_token TEXT,
             source TEXT NOT NULL,
             driver TEXT,
             launched_model TEXT,
             host_id TEXT NOT NULL DEFAULT 'local',
             status TEXT NOT NULL DEFAULT 'active',
             bucket_start_epoch_s INTEGER NOT NULL,
             first_event_at INTEGER NOT NULL,
             last_event_at INTEGER NOT NULL,
             model_key TEXT NOT NULL,
             model TEXT,
             input_tokens INTEGER,
             output_tokens INTEGER,
             cache_creation_tokens INTEGER,
             cache_creation_5m_tokens INTEGER,
             cache_creation_1h_tokens INTEGER,
             cache_read_tokens INTEGER,
             rounds INTEGER,
             agent_active_ms INTEGER,
             usage_unavailable TEXT,
             updated_at INTEGER NOT NULL,
             PRIMARY KEY (session_id, bucket_start_epoch_s, model_key)
         );
         CREATE INDEX IF NOT EXISTS coordinator_usage_slices_bucket_idx
             ON coordinator_usage_slices(bucket_start_epoch_s);
         CREATE INDEX IF NOT EXISTS coordinator_usage_slices_spawn_token_idx
             ON coordinator_usage_slices(spawn_token) WHERE spawn_token IS NOT NULL;",
    )?;
    Ok(())
}

pub(crate) fn migrate_facts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_usage_facts (
        session_id TEXT NOT NULL, fact_id TEXT NOT NULL, payload TEXT NOT NULL,
        PRIMARY KEY(session_id, fact_id));",
    )?;
    Ok(())
}

pub(crate) fn migrate_capture_state(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_usage_capture_state (
        session_id TEXT PRIMARY KEY, gap TEXT, legacy_slices TEXT);",
    )?;
    Ok(())
}

/// Replaces the JSON-blob `coordinator_usage_facts` table with typed columns
/// indexed by `(session_id, bucket_start_epoch_s, model_key)`, adds session
/// metadata columns to `coordinator_usage_capture_state`, and adds a partial
/// index on active `coordinator_usage_slices`.
pub(crate) fn migrate_facts_typed_and_indexes(conn: &Connection) -> Result<()> {
    let mut session_meta: HashMap<String, SessionMeta> = HashMap::new();
    if table_has_column(conn, "coordinator_usage_facts", "payload")? {
        conn.execute_batch(
            "CREATE TABLE coordinator_usage_facts_v2 (
                 session_id TEXT NOT NULL,
                 fact_id TEXT NOT NULL,
                 bucket_start_epoch_s INTEGER NOT NULL,
                 model_key TEXT NOT NULL,
                 model TEXT,
                 assistant_message_id TEXT,
                 first_event_at INTEGER NOT NULL,
                 last_event_at INTEGER NOT NULL,
                 input_tokens INTEGER,
                 output_tokens INTEGER,
                 cache_creation_tokens INTEGER,
                 cache_creation_5m_tokens INTEGER,
                 cache_creation_1h_tokens INTEGER,
                 cache_read_tokens INTEGER,
                 rounds INTEGER,
                 agent_active_ms INTEGER,
                 usage_unavailable TEXT,
                 source_missing INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (session_id, fact_id)
             );",
        )?;
        let mut select_old = conn.prepare("SELECT session_id, fact_id, payload FROM coordinator_usage_facts")?;
        let mut insert_new = conn.prepare(
            "INSERT INTO coordinator_usage_facts_v2 (
                 session_id, fact_id, bucket_start_epoch_s, model_key, model,
                 assistant_message_id, first_event_at, last_event_at,
                 input_tokens, output_tokens, cache_creation_tokens,
                 cache_creation_5m_tokens, cache_creation_1h_tokens,
                 cache_read_tokens, rounds, agent_active_ms, usage_unavailable,
                 source_missing
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5,
                 ?6, ?7, ?8,
                 ?9, ?10, ?11,
                 ?12, ?13,
                 ?14, ?15, ?16, ?17,
                 0
             )",
        )?;
        let rows = select_old.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (session_id, fact_id, payload) = row?;
            let slice: CoordinatorUsageSlice = serde_json::from_str(&payload)?;
            let model_key = slice.model.as_deref().unwrap_or("");
            insert_new.execute(params![
                session_id,
                fact_id,
                slice.bucket_start_epoch_s,
                model_key,
                slice.model,
                slice.assistant_message_id,
                slice.first_event_at,
                slice.last_event_at,
                slice.input_tokens,
                slice.output_tokens,
                slice.cache_creation_tokens,
                slice.cache_creation_5m_tokens,
                slice.cache_creation_1h_tokens,
                slice.cache_read_tokens,
                slice.rounds,
                slice.agent_active_ms,
                slice.usage_unavailable,
            ])?;
            let entry = session_meta.entry(session_id).or_insert_with(|| {
                SessionMeta::builder()
                    .maybe_spawn_token(slice.spawn_token.clone())
                    .maybe_launched_model(slice.launched_model.clone())
                    .source(slice.source.clone())
                    .maybe_driver(slice.driver.clone())
                    .host_id(slice.host_id.clone())
                    .build()
            });
            if entry.spawn_token.is_none() {
                entry.spawn_token = slice.spawn_token;
            }
            if entry.launched_model.is_none() {
                entry.launched_model = slice.launched_model;
            }
        }
        drop(select_old);
        drop(insert_new);
        conn.execute_batch(
            "DROP TABLE coordinator_usage_facts;
             ALTER TABLE coordinator_usage_facts_v2 RENAME TO coordinator_usage_facts;",
        )?;
    }

    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS coordinator_usage_facts_session_bucket_idx
             ON coordinator_usage_facts(session_id, bucket_start_epoch_s, model_key);
         CREATE INDEX IF NOT EXISTS coordinator_usage_slices_active_idx
             ON coordinator_usage_slices(session_id) WHERE status = 'active';",
    )?;

    for column in ["spawn_token", "launched_model", "source", "driver", "host_id"] {
        if !table_has_column(conn, "coordinator_usage_capture_state", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE coordinator_usage_capture_state ADD COLUMN {column} TEXT;"
            ))?;
        }
    }

    if !session_meta.is_empty() {
        let mut update_meta = conn.prepare(
            "INSERT INTO coordinator_usage_capture_state (
                 session_id, spawn_token, launched_model, source, driver, host_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
                 spawn_token = COALESCE(coordinator_usage_capture_state.spawn_token, excluded.spawn_token),
                 launched_model = COALESCE(coordinator_usage_capture_state.launched_model, excluded.launched_model),
                 source = COALESCE(coordinator_usage_capture_state.source, excluded.source),
                 driver = COALESCE(coordinator_usage_capture_state.driver, excluded.driver),
                 host_id = COALESCE(coordinator_usage_capture_state.host_id, excluded.host_id)",
        )?;
        for (session_id, meta) in session_meta {
            update_meta.execute(params![
                session_id,
                meta.spawn_token,
                meta.launched_model,
                meta.source,
                meta.driver,
                meta.host_id
            ])?;
        }
    }
    Ok(())
}

/// Adds the context-shape and experiment columns.
///
/// * Slices and facts gain `peak_context_tokens`, `compactions` and
///   `inbound_turns`; facts also gain `context_unknown`.
/// * Slices and capture state gain `experiment_arms`.
///
/// Facts captured before this migration never recorded a call's prompt size, so
/// every identified message fact is marked `context_unknown`: a bucket that
/// mixes such a fact with newly captured ones must not report a peak that the
/// unseen fact could exceed. Re-reading a surviving transcript replaces the
/// marker with the real figure. A fact whose transcript is gone stays unknown,
/// which the report shows as "not exposed" rather than as zero.
pub(crate) fn migrate_context_events(conn: &Connection) -> Result<()> {
    let additions: [(&str, &str, &str); 9] = [
        ("coordinator_usage_slices", "peak_context_tokens", "INTEGER"),
        ("coordinator_usage_slices", "compactions", "INTEGER"),
        ("coordinator_usage_slices", "inbound_turns", "INTEGER"),
        ("coordinator_usage_slices", "experiment_arms", "TEXT"),
        ("coordinator_usage_facts", "peak_context_tokens", "INTEGER"),
        ("coordinator_usage_facts", "compactions", "INTEGER"),
        ("coordinator_usage_facts", "inbound_turns", "INTEGER"),
        (
            "coordinator_usage_facts",
            "context_unknown",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("coordinator_usage_capture_state", "experiment_arms", "TEXT"),
    ];
    for (table, column, ddl) in additions {
        if !table_has_column(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ddl};"))?;
        }
    }
    conn.execute_batch(
        "UPDATE coordinator_usage_facts SET context_unknown = 1
         WHERE fact_id LIKE 'message:%' AND assistant_message_id IS NULL
           AND peak_context_tokens IS NULL;",
    )?;
    Ok(())
}

/// Adds `kind` so interactive coordinator slices stay `"coordinator"` and
/// background coordinator slices store `"bg_coordinator"`. Existing rows
/// default to the interactive kind.
pub(crate) fn migrate_kind(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "coordinator_usage_slices", "kind")? {
        conn.execute_batch(&format!(
            "ALTER TABLE coordinator_usage_slices ADD COLUMN kind TEXT NOT NULL DEFAULT '{COORDINATOR_USAGE_KIND}';"
        ))?;
    }
    if !table_has_column(conn, "coordinator_usage_capture_state", "kind")? {
        conn.execute_batch(&format!(
            "ALTER TABLE coordinator_usage_capture_state ADD COLUMN kind TEXT NOT NULL DEFAULT '{COORDINATOR_USAGE_KIND}';"
        ))?;
    }
    Ok(())
}

/// One durable `(session_id, bucket_start_epoch_s, model)` usage slice for the
/// Boss coordinator. Token columns are `None` when unknown/unavailable — never
/// coerced to zero.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorUsageSlice {
    /// Message closed by a duration contribution (not a slice dimension).
    #[serde(default)]
    pub assistant_message_id: Option<String>,
    /// `"coordinator"` or `"bg_coordinator"`. Defaults to the interactive
    /// coordinator so historical rows and construction sites stay valid.
    #[serde(default = "default_coordinator_kind")]
    #[builder(default = default_coordinator_kind())]
    pub kind: String,
    pub session_id: String,
    pub spawn_token: Option<String>,
    pub source: String,
    pub driver: Option<String>,
    pub launched_model: Option<String>,
    #[builder(default = "local".to_owned())]
    pub host_id: String,
    #[builder(default = "active".to_owned())]
    pub status: String,
    pub bucket_start_epoch_s: i64,
    pub first_event_at: i64,
    pub last_event_at: i64,
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub rounds: Option<i64>,
    pub agent_active_ms: Option<i64>,
    pub usage_unavailable: Option<String>,
    /// Largest prompt (input plus cache writes plus cache reads) any call in
    /// this slice sent. `None` when no call exposed its size, or when any call
    /// did not, because the unseen call could be the largest.
    #[serde(default)]
    pub peak_context_tokens: Option<i64>,
    /// Fact-level marker, never stored on a slice: a call whose prompt size is
    /// unknown. Summing a fact that carries it clears the slice's peak.
    #[serde(default)]
    #[builder(default)]
    pub context_unknown: bool,
    /// `compact_boundary` records in this slice's hour; `None` where the
    /// transcript was not read for them (not zero).
    #[serde(default)]
    pub compactions: Option<i64>,
    /// Turns started by an inbound message (a peer session or an engine
    /// delivery) in this slice's hour; `None` where not read.
    #[serde(default)]
    pub inbound_turns: Option<i64>,
    /// The coordinator experiment arms the session ran under, set once when
    /// the session is first captured. `None` for sessions captured before the
    /// arms were recorded.
    #[serde(default)]
    pub experiment_arms: Option<String>,
    /// Resolved driver-level reasoning effort value for this coordinator
    /// session (`"default"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`).
    /// `None` for sessions captured before effort was recorded.
    #[serde(default)]
    pub effort_value: Option<String>,
    /// Where [`Self::effort_value`] came from (`"coordinator_setting"`,
    /// `"coordinator_default"`, or `"driver_default"`). `None` when unrecorded.
    #[serde(default)]
    pub effort_source: Option<String>,
}

/// Complete or incremental usage update for one coordinator session produced by
/// a usage source (e.g. Claude transcripts today, ACP `usage_update` later).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorSessionSnapshot {
    pub session_id: String,
    /// `"coordinator"` or `"bg_coordinator"`. Copied onto every slice this
    /// snapshot writes.
    #[builder(default = default_coordinator_kind())]
    pub kind: String,
    pub spawn_token: Option<String>,
    #[builder(default)]
    pub slices: Vec<CoordinatorUsageSlice>,
    /// When `true`, replaces all stored slices for `session_id` atomically so
    /// transcript truncation or rebuilt buckets never leave stale slices behind.
    /// When `false`, upserts only the supplied slices (suitable for incremental
    /// push sources such as ACP `usage_update`).
    #[builder(default = true)]
    pub full_replacement: bool,
    /// Set when the read that produced this snapshot was incomplete (a
    /// malformed line was skipped, a transcript or subagent file could not be
    /// read). The snapshot is then merged into the stored slices instead of
    /// replacing them, and the reason is recorded on the session's slices as
    /// `usage_unavailable` so the coverage gap is visible while the known
    /// totals are kept.
    pub capture_gap: Option<String>,
    /// Individually identified contributions; absent facts are retained across rereads.
    pub facts: Option<BTreeMap<String, CoordinatorUsageSlice>>,
    /// When `true` (default), `facts` contains every fact observed in the
    /// session's current transcripts (first pass after startup or rebuild), so
    /// any previously stored fact absent from `facts` is marked missing. When
    /// `false`, `facts` contains only newly added or updated facts since the
    /// last acknowledged pass.
    #[builder(default = true)]
    pub facts_complete: bool,
    /// Session-level status (`"active"` or `"completed"`) for incremental fact
    /// snapshots that omit pre-aggregated `slices`.
    pub status: Option<String>,
    /// Session-level launched model alias (preserved across completion).
    pub launched_model: Option<String>,
    /// Encoded coordinator experiment arms in force now. Recorded once, when
    /// the session is first captured, and ignored for a session already known:
    /// a later flag change does not change what a running session was under.
    pub experiment_arms: Option<String>,
    /// Session-level resolved reasoning effort value (preserved across completion).
    pub effort_value: Option<String>,
    /// Session-level reasoning effort provenance (preserved across completion).
    pub effort_source: Option<String>,
}

impl CoordinatorUsageSlice {
    fn has_measured_tokens(&self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_creation_tokens,
            self.cache_read_tokens,
        ]
        .iter()
        .any(Option::is_some)
    }
}

/// Deterministic row id for `(session_id, bucket_start_epoch_s, model_key)`.
/// Uses FNV-1a 64-bit so re-reads and restarts always assign the exact same
/// `run_id` without introducing extra hashing dependencies.
pub fn coordinator_slice_id(session_id: &str, bucket_start_epoch_s: i64, model_key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [
        session_id.as_bytes(),
        &bucket_start_epoch_s.to_le_bytes(),
        model_key.as_bytes(),
    ] {
        for &byte in part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("coord_run_{hash:016x}")
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Persist one coordinator session's usage snapshot idempotently.
    ///
    /// Values are assignments, never SQL increments, so re-reading a transcript
    /// or restarting the engine produces identical totals with zero double
    /// counting. When a real session persists with a `spawn_token`, any prior
    /// unmeasured `spawn:<token>` placeholder for that launch is retired in the
    /// same transaction.
    pub fn upsert_coordinator_session_usage(&self, snapshot: &CoordinatorSessionSnapshot) -> Result<usize> {
        let mut conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = crate::usage_generation::session_usage_fingerprint(&tx, &snapshot.session_id)?;
        let changed = |conn: &Connection| -> Result<bool> {
            Ok(before != crate::usage_generation::session_usage_fingerprint(conn, &snapshot.session_id)?)
        };

        if let Some(facts) = &snapshot.facts {
            let written = upsert_facts_snapshot(&tx, snapshot, facts, now)?;
            let changed = changed(&tx)?;
            tx.commit()?;
            if changed {
                self.note_usage_changed();
            }
            return Ok(written);
        }

        let mut resolved = snapshot.clone();
        if snapshot.full_replacement && snapshot.capture_gap.is_none() {
            let previous = load_slices(&tx, &snapshot.session_id)?;
            if previous.iter().any(|old| {
                snapshot
                    .slices
                    .iter()
                    .find(|new| new.bucket_start_epoch_s == old.bucket_start_epoch_s && new.model == old.model)
                    .is_none_or(|new| decreases(old, new))
            }) {
                resolved.capture_gap =
                    Some("Previously captured usage is missing from this read; retained known usage".into());
            }
        }
        let snapshot = &resolved;
        let gap_reason = snapshot.capture_gap.clone();
        let merge = gap_reason.is_some();
        let has_existing_slices: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_usage_slices WHERE session_id = ?1)",
            params![snapshot.session_id],
            |row| row.get(0),
        )?;

        if snapshot.full_replacement && !merge {
            tx.execute(
                "DELETE FROM coordinator_usage_slices WHERE session_id = ?1",
                params![snapshot.session_id],
            )?;
        }

        if let Some(spawn_token) = snapshot.spawn_token.as_deref().filter(|t| !t.is_empty())
            && !snapshot.session_id.starts_with(COORDINATOR_UNREADABLE_SPAWN_PREFIX)
        {
            let placeholder = format!("{COORDINATOR_UNREADABLE_SPAWN_PREFIX}{spawn_token}");
            tx.execute(
                "DELETE FROM coordinator_usage_slices WHERE session_id = ?1",
                params![placeholder],
            )?;
        }

        let mut stmt = tx.prepare(&upsert_sql(merge))?;

        let mut written = 0usize;
        for slice in &snapshot.slices {
            // An unmeasured slice only describes a read that produced nothing.
            // It must not add a phantom row next to slices that already hold
            // measured usage.
            if merge && has_existing_slices && !slice.has_measured_tokens() {
                continue;
            }
            execute_slice_upsert(&mut stmt, slice, now)?;
            written += 1;
        }
        drop(stmt);
        if let Some(reason) = gap_reason.as_deref() {
            // Record the coverage gap on everything stored for the session
            // while leaving its known counts untouched.
            tx.execute(
                "UPDATE coordinator_usage_slices SET usage_unavailable = ?2 WHERE session_id = ?1",
                params![snapshot.session_id, reason],
            )?;
        }
        let changed = changed(&tx)?;
        tx.commit()?;
        if changed {
            self.note_usage_changed();
        }
        Ok(written)
    }

    /// Mark any previously `active` coordinator slices whose `session_id` is no
    /// longer in `active_session_ids` as `completed`. Preserves all historical
    /// token counts across restarts and handoffs.
    pub fn mark_inactive_coordinator_sessions_completed(
        &self,
        kind: &str,
        active_session_ids: &[&str],
    ) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = if active_session_ids.is_empty() {
            tx.execute(
                "UPDATE coordinator_usage_slices INDEXED BY coordinator_usage_slices_active_idx
                 SET status = 'completed'
                 WHERE status = 'active' AND kind = ?1",
                [kind],
            )?
        } else {
            tx.execute(
                "UPDATE coordinator_usage_slices INDEXED BY coordinator_usage_slices_active_idx
                 SET status = 'completed'
                 WHERE status = 'active'
                   AND kind = ?1
                   AND session_id NOT IN (SELECT value FROM json_each(?2))",
                rusqlite::params![kind, crate::query_ensure::id_array(active_session_ids)],
            )?
        };
        tx.commit()?;
        Ok(updated)
    }

    /// Delete an unmeasured `spawn:<token>` placeholder once a real session is
    /// known to cover that coordinator launch.
    pub fn clear_coordinator_spawn_placeholder(&self, spawn_token: &str) -> Result<usize> {
        let conn = self.connect()?;
        let placeholder = format!("{COORDINATOR_UNREADABLE_SPAWN_PREFIX}{spawn_token}");
        let deleted = conn.execute(
            "DELETE FROM coordinator_usage_slices WHERE session_id = ?1",
            params![placeholder],
        )?;
        if deleted > 0 {
            self.note_usage_changed();
        }
        Ok(deleted)
    }

    /// Prune per-message facts and capture state for completed sessions whose
    /// transcript is no longer listed in the projects directory. Durable
    /// `coordinator_usage_slices` rows are kept.
    pub fn prune_stale_coordinator_usage_facts(&self, kind: &str, listed_session_ids: &[&str]) -> Result<usize> {
        let mut conn = self.connect()?;
        let stale_sessions: Vec<String> = if listed_session_ids.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT s.session_id
                 FROM coordinator_usage_capture_state s
                 WHERE s.kind = ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM coordinator_usage_slices INDEXED BY coordinator_usage_slices_active_idx
                     WHERE status = 'active' AND session_id = s.session_id
                 )",
            )?;
            stmt.query_map([kind], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT s.session_id
                 FROM coordinator_usage_capture_state s
                 WHERE s.kind = ?1
                   AND s.session_id NOT IN (SELECT value FROM json_each(?2))
                   AND NOT EXISTS (
                       SELECT 1 FROM coordinator_usage_slices INDEXED BY coordinator_usage_slices_active_idx
                       WHERE status = 'active' AND session_id = s.session_id
                   )",
            )?;
            stmt.query_map(
                rusqlite::params![kind, crate::query_ensure::id_array(listed_session_ids)],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if stale_sessions.is_empty() {
            return Ok(0);
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale_refs: Vec<&str> = stale_sessions.iter().map(String::as_str).collect();
        let id_json = crate::query_ensure::id_array(&stale_refs);
        let deleted_facts = tx.execute(
            "DELETE FROM coordinator_usage_facts WHERE session_id IN (SELECT value FROM json_each(?1))",
            [&id_json],
        )?;
        tx.execute(
            "DELETE FROM coordinator_usage_capture_state WHERE session_id IN (SELECT value FROM json_each(?1))",
            [&id_json],
        )?;
        tx.commit()?;
        Ok(deleted_facts)
    }
}

/// Token-bearing columns of a slice. A merge keeps the larger of the stored
/// and incoming value (a session's usage only grows) and treats NULL as
/// "unknown", so an unknown incoming value never erases a known stored one.
const MERGED_COLUMNS: [&str; 11] = [
    "input_tokens",
    "output_tokens",
    "cache_creation_tokens",
    "cache_creation_5m_tokens",
    "cache_creation_1h_tokens",
    "cache_read_tokens",
    "rounds",
    "agent_active_ms",
    "peak_context_tokens",
    "compactions",
    "inbound_turns",
];

fn upsert_sql(merge: bool) -> String {
    let column_updates: String = MERGED_COLUMNS
        .iter()
        .map(|column| {
            if merge {
                format!(
                    "{column} = CASE WHEN excluded.{column} IS NULL THEN coordinator_usage_slices.{column} \
                     WHEN coordinator_usage_slices.{column} IS NULL THEN excluded.{column} \
                     ELSE MAX(excluded.{column}, coordinator_usage_slices.{column}) END"
                )
            } else {
                format!("{column} = excluded.{column}")
            }
        })
        .collect::<Vec<_>>()
        .join(",\n                 ");
    let event_updates = if merge {
        "first_event_at = MIN(excluded.first_event_at, coordinator_usage_slices.first_event_at),
                 last_event_at = MAX(excluded.last_event_at, coordinator_usage_slices.last_event_at)"
    } else {
        "first_event_at = excluded.first_event_at,
                 last_event_at = excluded.last_event_at"
    };
    format!(
        "INSERT INTO coordinator_usage_slices (
             id, session_id, spawn_token, source, driver, launched_model,
             host_id, status, bucket_start_epoch_s, first_event_at, last_event_at,
             model_key, model, input_tokens, output_tokens,
             cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
             cache_read_tokens, rounds, agent_active_ms, usage_unavailable, updated_at,
             peak_context_tokens, compactions, inbound_turns, experiment_arms, kind,
             effort_value, effort_source
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6,
             ?7, ?8, ?9, ?10, ?11,
             ?12, ?13, ?14, ?15,
             ?16, ?17, ?18,
             ?19, ?20, ?21, ?22, ?23,
             ?24, ?25, ?26, ?27, ?28,
             ?29, ?30
         )
         ON CONFLICT(session_id, bucket_start_epoch_s, model_key) DO UPDATE SET
             id = excluded.id,
             spawn_token = COALESCE(excluded.spawn_token, coordinator_usage_slices.spawn_token),
             source = excluded.source,
             driver = excluded.driver,
             launched_model = COALESCE(excluded.launched_model, coordinator_usage_slices.launched_model),
             host_id = excluded.host_id,
             status = excluded.status,
             kind = excluded.kind,
             {event_updates},
             model = excluded.model,
             {column_updates},
             usage_unavailable = excluded.usage_unavailable,
             experiment_arms = COALESCE(coordinator_usage_slices.experiment_arms, excluded.experiment_arms),
             effort_value = COALESCE(coordinator_usage_slices.effort_value, excluded.effort_value),
             effort_source = COALESCE(coordinator_usage_slices.effort_source, excluded.effort_source),
             updated_at = excluded.updated_at"
    )
}

// Legacy slices lack message identities. Keep them as an explicit coverage floor,
// never add them to identified facts (which would count the same usage twice).
fn load_slices(conn: &Connection, session: &str) -> Result<Vec<CoordinatorUsageSlice>> {
    let columns = [
        "session_id",
        "kind",
        "spawn_token",
        "source",
        "driver",
        "launched_model",
        "host_id",
        "status",
        "bucket_start_epoch_s",
        "first_event_at",
        "last_event_at",
        "model",
        "input_tokens",
        "output_tokens",
        "cache_creation_tokens",
        "cache_creation_5m_tokens",
        "cache_creation_1h_tokens",
        "cache_read_tokens",
        "rounds",
        "agent_active_ms",
        "usage_unavailable",
        "peak_context_tokens",
        "compactions",
        "inbound_turns",
        "experiment_arms",
        "effort_value",
        "effort_source",
    ];
    let pairs = columns
        .iter()
        .map(|c| format!("'{c}', {c}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut stmt = conn.prepare(&format!(
        "SELECT json_object({pairs}) FROM coordinator_usage_slices WHERE session_id = ?1"
    ))?;
    let rows = stmt.query_map([session], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

fn counts(slice: &CoordinatorUsageSlice) -> [Option<i64>; 8] {
    [
        slice.input_tokens,
        slice.output_tokens,
        slice.cache_creation_tokens,
        slice.cache_creation_5m_tokens,
        slice.cache_creation_1h_tokens,
        slice.cache_read_tokens,
        slice.rounds,
        slice.agent_active_ms,
    ]
}

fn decreases(old: &CoordinatorUsageSlice, new: &CoordinatorUsageSlice) -> bool {
    counts(old)
        .into_iter()
        .zip(counts(new))
        .any(|(a, b)| a.is_some_and(|a| b.is_none_or(|b| b < a)))
}

fn retain_counts(new: &mut CoordinatorUsageSlice, old: &CoordinatorUsageSlice) {
    let kept = counts(new)
        .into_iter()
        .zip(counts(old))
        .map(|(a, b)| a.max(b))
        .collect::<Vec<_>>();
    new.input_tokens = kept[0];
    new.output_tokens = kept[1];
    new.cache_creation_tokens = kept[2];
    new.cache_creation_5m_tokens = kept[3];
    new.cache_creation_1h_tokens = kept[4];
    new.cache_read_tokens = kept[5];
    new.rounds = kept[6];
    new.agent_active_ms = kept[7];
}

fn execute_slice_upsert(stmt: &mut rusqlite::Statement<'_>, slice: &CoordinatorUsageSlice, now: i64) -> Result<()> {
    let model_key = slice.model.as_deref().unwrap_or("");
    let id = coordinator_slice_id(&slice.session_id, slice.bucket_start_epoch_s, model_key);
    stmt.execute(params![
        id,
        slice.session_id,
        slice.spawn_token,
        slice.source,
        slice.driver,
        slice.launched_model,
        slice.host_id,
        slice.status,
        slice.bucket_start_epoch_s,
        slice.first_event_at,
        slice.last_event_at,
        model_key,
        slice.model,
        slice.input_tokens,
        slice.output_tokens,
        slice.cache_creation_tokens,
        slice.cache_creation_5m_tokens,
        slice.cache_creation_1h_tokens,
        slice.cache_read_tokens,
        slice.rounds,
        slice.agent_active_ms,
        slice.usage_unavailable,
        now,
        slice.peak_context_tokens,
        slice.compactions,
        slice.inbound_turns,
        slice.experiment_arms,
        slice.kind,
        slice.effort_value,
        slice.effort_source,
    ])?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct StoredFact {
    bucket_start_epoch_s: i64,
    model_key: String,
    model: Option<String>,
    assistant_message_id: Option<String>,
    first_event_at: i64,
    last_event_at: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    cache_creation_5m_tokens: Option<i64>,
    cache_creation_1h_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    rounds: Option<i64>,
    agent_active_ms: Option<i64>,
    usage_unavailable: Option<String>,
    source_missing: bool,
    peak_context_tokens: Option<i64>,
    context_unknown: bool,
    compactions: Option<i64>,
    inbound_turns: Option<i64>,
}

impl StoredFact {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            bucket_start_epoch_s: row.get(0)?,
            model_key: row.get(1)?,
            model: row.get(2)?,
            assistant_message_id: row.get(3)?,
            first_event_at: row.get(4)?,
            last_event_at: row.get(5)?,
            input_tokens: row.get(6)?,
            output_tokens: row.get(7)?,
            cache_creation_tokens: row.get(8)?,
            cache_creation_5m_tokens: row.get(9)?,
            cache_creation_1h_tokens: row.get(10)?,
            cache_read_tokens: row.get(11)?,
            rounds: row.get(12)?,
            agent_active_ms: row.get(13)?,
            usage_unavailable: row.get(14)?,
            source_missing: row.get::<_, i64>(15)? != 0,
            peak_context_tokens: row.get(16)?,
            context_unknown: row.get::<_, i64>(17)? != 0,
            compactions: row.get(18)?,
            inbound_turns: row.get(19)?,
        })
    }

    fn from_incoming(incoming: &CoordinatorUsageSlice) -> Self {
        let model_key = incoming.model.as_deref().unwrap_or("").to_owned();
        Self {
            bucket_start_epoch_s: incoming.bucket_start_epoch_s,
            model_key,
            model: incoming.model.clone(),
            assistant_message_id: incoming.assistant_message_id.clone(),
            first_event_at: incoming.first_event_at,
            last_event_at: incoming.last_event_at,
            input_tokens: incoming.input_tokens,
            output_tokens: incoming.output_tokens,
            cache_creation_tokens: incoming.cache_creation_tokens,
            cache_creation_5m_tokens: incoming.cache_creation_5m_tokens,
            cache_creation_1h_tokens: incoming.cache_creation_1h_tokens,
            cache_read_tokens: incoming.cache_read_tokens,
            rounds: incoming.rounds,
            agent_active_ms: incoming.agent_active_ms,
            usage_unavailable: incoming.usage_unavailable.clone(),
            source_missing: false,
            peak_context_tokens: incoming.peak_context_tokens,
            context_unknown: incoming.context_unknown,
            compactions: incoming.compactions,
            inbound_turns: incoming.inbound_turns,
        }
    }

    fn merge_with_previous(&mut self, previous: &Self) {
        self.bucket_start_epoch_s = previous.bucket_start_epoch_s;
        self.first_event_at = previous.first_event_at;
        self.last_event_at = self.last_event_at.max(previous.last_event_at);
        if self.model.is_none() {
            self.model = previous.model.clone();
            self.model_key = previous.model_key.clone();
        }
        self.input_tokens = self.input_tokens.max(previous.input_tokens);
        self.output_tokens = self.output_tokens.max(previous.output_tokens);
        self.cache_creation_tokens = self.cache_creation_tokens.max(previous.cache_creation_tokens);
        self.cache_creation_5m_tokens = self.cache_creation_5m_tokens.max(previous.cache_creation_5m_tokens);
        self.cache_creation_1h_tokens = self.cache_creation_1h_tokens.max(previous.cache_creation_1h_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(previous.cache_read_tokens);
        self.rounds = self.rounds.max(previous.rounds);
        self.agent_active_ms = self.agent_active_ms.max(previous.agent_active_ms);
        // Context figures follow the same "never lose a known value" rule. A
        // call stays unknown only while neither read has seen its prompt size.
        self.peak_context_tokens = self.peak_context_tokens.max(previous.peak_context_tokens);
        self.compactions = self.compactions.max(previous.compactions);
        self.inbound_turns = self.inbound_turns.max(previous.inbound_turns);
        self.context_unknown = self.peak_context_tokens.is_none() && (self.context_unknown || previous.context_unknown);
    }

    fn into_slice(self, session_id: &str, meta: &SessionMeta, status: &str) -> CoordinatorUsageSlice {
        CoordinatorUsageSlice {
            assistant_message_id: self.assistant_message_id,
            kind: meta.kind.clone(),
            session_id: session_id.to_owned(),
            spawn_token: meta.spawn_token.clone(),
            source: meta.source.clone(),
            driver: meta.driver.clone(),
            launched_model: meta.launched_model.clone(),
            host_id: meta.host_id.clone(),
            status: status.to_owned(),
            bucket_start_epoch_s: self.bucket_start_epoch_s,
            first_event_at: self.first_event_at,
            last_event_at: self.last_event_at,
            model: self.model,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_creation_5m_tokens: self.cache_creation_5m_tokens,
            cache_creation_1h_tokens: self.cache_creation_1h_tokens,
            cache_read_tokens: self.cache_read_tokens,
            rounds: self.rounds,
            agent_active_ms: self.agent_active_ms,
            usage_unavailable: self.usage_unavailable,
            peak_context_tokens: self.peak_context_tokens,
            context_unknown: self.context_unknown,
            compactions: self.compactions,
            inbound_turns: self.inbound_turns,
            experiment_arms: meta.experiment_arms.clone(),
            effort_value: meta.effort_value.clone(),
            effort_source: meta.effort_source.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct SessionMeta {
    #[builder(default = default_coordinator_kind())]
    kind: String,
    experiment_arms: Option<String>,
    spawn_token: Option<String>,
    launched_model: Option<String>,
    source: String,
    driver: Option<String>,
    host_id: String,
    effort_value: Option<String>,
    effort_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct CaptureStateRow {
    read_gap: Option<String>,
    legacy_json: Option<String>,
    spawn_token: Option<String>,
    launched_model: Option<String>,
    source: Option<String>,
    driver: Option<String>,
    host_id: Option<String>,
    experiment_arms: Option<String>,
    #[builder(default = default_coordinator_kind())]
    kind: String,
    effort_value: Option<String>,
    effort_source: Option<String>,
}

const SELECT_FACT_SQL: &str = "
    SELECT bucket_start_epoch_s, model_key, model, assistant_message_id,
           first_event_at, last_event_at, input_tokens, output_tokens,
           cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
           cache_read_tokens, rounds, agent_active_ms, usage_unavailable, source_missing,
           peak_context_tokens, context_unknown, compactions, inbound_turns
    FROM coordinator_usage_facts
    WHERE session_id = ?1 AND fact_id = ?2";

const UPSERT_FACT_SQL: &str = "
    INSERT INTO coordinator_usage_facts (
        session_id, fact_id, bucket_start_epoch_s, model_key, model,
        assistant_message_id, first_event_at, last_event_at,
        input_tokens, output_tokens, cache_creation_tokens,
        cache_creation_5m_tokens, cache_creation_1h_tokens,
        cache_read_tokens, rounds, agent_active_ms, usage_unavailable,
        source_missing, peak_context_tokens, context_unknown, compactions,
        inbound_turns
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5,
        ?6, ?7, ?8,
        ?9, ?10, ?11,
        ?12, ?13,
        ?14, ?15, ?16, ?17,
        0, ?18, ?19, ?20, ?21
    )
    ON CONFLICT(session_id, fact_id) DO UPDATE SET
        bucket_start_epoch_s = excluded.bucket_start_epoch_s,
        model_key = excluded.model_key,
        model = excluded.model,
        assistant_message_id = excluded.assistant_message_id,
        first_event_at = excluded.first_event_at,
        last_event_at = excluded.last_event_at,
        input_tokens = excluded.input_tokens,
        output_tokens = excluded.output_tokens,
        cache_creation_tokens = excluded.cache_creation_tokens,
        cache_creation_5m_tokens = excluded.cache_creation_5m_tokens,
        cache_creation_1h_tokens = excluded.cache_creation_1h_tokens,
        cache_read_tokens = excluded.cache_read_tokens,
        rounds = excluded.rounds,
        agent_active_ms = excluded.agent_active_ms,
        usage_unavailable = excluded.usage_unavailable,
        source_missing = 0,
        peak_context_tokens = excluded.peak_context_tokens,
        context_unknown = excluded.context_unknown,
        compactions = excluded.compactions,
        inbound_turns = excluded.inbound_turns";

fn execute_fact_upsert(
    stmt: &mut rusqlite::Statement<'_>,
    session_id: &str,
    fact_id: &str,
    fact: &StoredFact,
) -> Result<()> {
    stmt.execute(params![
        session_id,
        fact_id,
        fact.bucket_start_epoch_s,
        fact.model_key,
        fact.model,
        fact.assistant_message_id,
        fact.first_event_at,
        fact.last_event_at,
        fact.input_tokens,
        fact.output_tokens,
        fact.cache_creation_tokens,
        fact.cache_creation_5m_tokens,
        fact.cache_creation_1h_tokens,
        fact.cache_read_tokens,
        fact.rounds,
        fact.agent_active_ms,
        fact.usage_unavailable,
        fact.peak_context_tokens,
        i64::from(fact.context_unknown),
        fact.compactions,
        fact.inbound_turns,
    ])?;
    Ok(())
}

const SELECT_BUCKET_FACTS_SQL: &str = "
    SELECT bucket_start_epoch_s, model_key, model, assistant_message_id,
           first_event_at, last_event_at, input_tokens, output_tokens,
           cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
           cache_read_tokens, rounds, agent_active_ms, usage_unavailable, source_missing,
           peak_context_tokens, context_unknown, compactions, inbound_turns
    FROM coordinator_usage_facts
    WHERE session_id = ?1 AND bucket_start_epoch_s = ?2 AND model_key = ?3";

fn upsert_facts_snapshot(
    conn: &Connection,
    snapshot: &CoordinatorSessionSnapshot,
    incoming_facts: &BTreeMap<String, CoordinatorUsageSlice>,
    now: i64,
) -> Result<usize> {
    let state_row: Option<CaptureStateRow> = conn
        .query_row(
            "SELECT gap, legacy_slices, spawn_token, launched_model, source, driver, host_id,
                    experiment_arms, kind, effort_value, effort_source
             FROM coordinator_usage_capture_state
             WHERE session_id = ?1",
            [&snapshot.session_id],
            |row| {
                Ok(CaptureStateRow {
                    read_gap: row.get(0)?,
                    legacy_json: row.get(1)?,
                    spawn_token: row.get(2)?,
                    launched_model: row.get(3)?,
                    source: row.get(4)?,
                    driver: row.get(5)?,
                    host_id: row.get(6)?,
                    experiment_arms: row.get(7)?,
                    kind: row
                        .get::<_, Option<String>>(8)?
                        .filter(|kind| !kind.is_empty())
                        .unwrap_or_else(default_coordinator_kind),
                    effort_value: row.get(9)?,
                    effort_source: row.get(10)?,
                })
            },
        )
        .optional()?;
    let state_existed = state_row.is_some();
    let stored_read_gap = state_row.as_ref().and_then(|s| s.read_gap.clone());
    let legacy: Vec<CoordinatorUsageSlice> = match &state_row {
        Some(row) => match row.legacy_json.as_deref() {
            None | Some("") | Some("[]") => Vec::new(),
            Some(json) => serde_json::from_str(json)?,
        },
        None => load_slices(conn, &snapshot.session_id)?,
    };

    // Arms are fixed when the session is first captured, from launch-time
    // evidence on the snapshot. A session with stored state or slices from
    // before arms were recorded, or a historical transcript with no launch
    // record, stays unrecorded: live flags are never sampled onto it later.
    let first_capture = !state_existed && legacy.is_empty();
    let experiment_arms = state_row
        .as_ref()
        .and_then(|s| s.experiment_arms.clone())
        .or_else(|| first_capture.then(|| snapshot.experiment_arms.clone()).flatten());

    let sample = incoming_facts.values().next().or_else(|| snapshot.slices.first());
    let legacy_sample = legacy.first();
    let meta = SessionMeta::builder()
        .kind(if snapshot.kind.is_empty() {
            sample
                .map(|s| s.kind.clone())
                .filter(|kind| !kind.is_empty())
                .or_else(|| {
                    state_row
                        .as_ref()
                        .map(|s| s.kind.clone())
                        .filter(|kind| !kind.is_empty())
                })
                .or_else(|| legacy_sample.map(|s| s.kind.clone()).filter(|kind| !kind.is_empty()))
                .unwrap_or_else(default_coordinator_kind)
        } else {
            snapshot.kind.clone()
        })
        .maybe_experiment_arms(experiment_arms)
        .maybe_spawn_token(
            snapshot
                .spawn_token
                .clone()
                .or_else(|| sample.and_then(|s| s.spawn_token.clone()))
                .or_else(|| state_row.as_ref().and_then(|s| s.spawn_token.clone()))
                .or_else(|| legacy_sample.and_then(|s| s.spawn_token.clone())),
        )
        .maybe_launched_model(
            snapshot
                .launched_model
                .clone()
                .or_else(|| sample.and_then(|s| s.launched_model.clone()))
                .or_else(|| state_row.as_ref().and_then(|s| s.launched_model.clone()))
                .or_else(|| legacy_sample.and_then(|s| s.launched_model.clone())),
        )
        .source(
            sample
                .map(|s| s.source.clone())
                .or_else(|| state_row.as_ref().and_then(|s| s.source.clone()))
                .or_else(|| legacy_sample.map(|s| s.source.clone()))
                .unwrap_or_else(|| "claude_transcript".to_owned()),
        )
        .maybe_driver(
            sample
                .and_then(|s| s.driver.clone())
                .or_else(|| state_row.as_ref().and_then(|s| s.driver.clone()))
                .or_else(|| legacy_sample.and_then(|s| s.driver.clone())),
        )
        .host_id(
            sample
                .map(|s| s.host_id.clone())
                .or_else(|| state_row.as_ref().and_then(|s| s.host_id.clone()))
                .or_else(|| legacy_sample.map(|s| s.host_id.clone()))
                .unwrap_or_else(|| "local".to_owned()),
        )
        .maybe_effort_value(
            state_row
                .as_ref()
                .and_then(|s| s.effort_value.clone())
                .or_else(|| snapshot.effort_value.clone())
                .or_else(|| sample.and_then(|s| s.effort_value.clone()))
                .or_else(|| legacy_sample.and_then(|s| s.effort_value.clone())),
        )
        .maybe_effort_source(
            state_row
                .as_ref()
                .and_then(|s| s.effort_source.clone())
                .or_else(|| snapshot.effort_source.clone())
                .or_else(|| sample.and_then(|s| s.effort_source.clone()))
                .or_else(|| legacy_sample.and_then(|s| s.effort_source.clone())),
        )
        .build();
    let effective_status = snapshot
        .status
        .clone()
        .or_else(|| snapshot.slices.first().map(|s| s.status.clone()))
        .or_else(|| incoming_facts.values().next().map(|s| s.status.clone()))
        .unwrap_or_else(|| "active".to_owned());

    let mut select_fact_stmt = conn.prepare(SELECT_FACT_SQL)?;
    let mut upsert_fact_stmt = conn.prepare(UPSERT_FACT_SQL)?;
    let mut touched_buckets: BTreeSet<(i64, String)> = BTreeSet::new();

    // Process message facts before duration facts so duration re-bucketing
    // sees any newly inserted or updated parent message fact in the same pass.
    let mut message_facts = Vec::new();
    let mut duration_facts = Vec::new();
    for (key, incoming) in incoming_facts {
        if incoming.assistant_message_id.is_some() || key.starts_with("duration:") {
            duration_facts.push((key, incoming));
        } else {
            message_facts.push((key, incoming));
        }
    }

    for (key, incoming) in message_facts {
        let previous = select_fact_stmt
            .query_row(params![snapshot.session_id, key], StoredFact::from_row)
            .optional()?;
        let mut fact = StoredFact::from_incoming(incoming);
        if let Some(prev) = &previous {
            fact.merge_with_previous(prev);
        }
        if previous.as_ref() != Some(&fact) {
            execute_fact_upsert(&mut upsert_fact_stmt, &snapshot.session_id, key, &fact)?;
            touched_buckets.insert((fact.bucket_start_epoch_s, fact.model_key.clone()));
            if let Some(prev) = &previous
                && (prev.bucket_start_epoch_s, &prev.model_key) != (fact.bucket_start_epoch_s, &fact.model_key)
            {
                touched_buckets.insert((prev.bucket_start_epoch_s, prev.model_key.clone()));
                if let Some(msg_id) = key.strip_prefix("message:") {
                    conn.execute(
                        "UPDATE coordinator_usage_facts
                         SET bucket_start_epoch_s = ?4, model_key = ?5, model = ?6
                         WHERE session_id = ?1 AND bucket_start_epoch_s = ?2 AND model_key = ?3
                           AND assistant_message_id = ?7",
                        params![
                            snapshot.session_id,
                            prev.bucket_start_epoch_s,
                            prev.model_key,
                            fact.bucket_start_epoch_s,
                            fact.model_key,
                            fact.model,
                            msg_id,
                        ],
                    )?;
                }
            }
        }
    }

    for (key, incoming) in duration_facts {
        let previous = select_fact_stmt
            .query_row(params![snapshot.session_id, key], StoredFact::from_row)
            .optional()?;
        let mut fact = StoredFact::from_incoming(incoming);
        if let Some(prev) = &previous {
            fact.merge_with_previous(prev);
        }
        if let Some(msg_id) = fact.assistant_message_id.as_deref()
            && let Some(msg) = select_fact_stmt
                .query_row(
                    params![snapshot.session_id, format!("message:{msg_id}")],
                    StoredFact::from_row,
                )
                .optional()?
        {
            fact.bucket_start_epoch_s = msg.bucket_start_epoch_s;
            fact.first_event_at = msg.first_event_at;
            fact.last_event_at = msg.first_event_at;
            fact.model = msg.model;
            fact.model_key = msg.model_key;
        }
        if previous.as_ref() != Some(&fact) {
            execute_fact_upsert(&mut upsert_fact_stmt, &snapshot.session_id, key, &fact)?;
            touched_buckets.insert((fact.bucket_start_epoch_s, fact.model_key.clone()));
            if let Some(prev) = &previous
                && (prev.bucket_start_epoch_s, &prev.model_key) != (fact.bucket_start_epoch_s, &fact.model_key)
            {
                touched_buckets.insert((prev.bucket_start_epoch_s, prev.model_key.clone()));
            }
        }
    }
    drop(select_fact_stmt);
    drop(upsert_fact_stmt);

    // On a complete read (startup/restart or transcript rebuild), detect any
    // stored fact missing from the current transcripts and mark only its
    // (bucket, model) slice as having missing source contributions.
    if snapshot.facts_complete {
        let mut existing_ids_stmt = conn.prepare(
            "SELECT fact_id, bucket_start_epoch_s, model_key, source_missing
             FROM coordinator_usage_facts
             WHERE session_id = ?1",
        )?;
        let missing: Vec<(String, i64, String, bool)> = existing_ids_stmt
            .query_map([&snapshot.session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)? != 0,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(fact_id, _, _, _)| !incoming_facts.contains_key(fact_id))
            .collect();
        drop(existing_ids_stmt);

        if !missing.is_empty() {
            let mut mark_missing_stmt = conn.prepare(
                "UPDATE coordinator_usage_facts SET source_missing = 1
                 WHERE session_id = ?1 AND fact_id = ?2",
            )?;
            for (fact_id, bucket, model_key, already_missing) in missing {
                if !already_missing {
                    mark_missing_stmt.execute(params![snapshot.session_id, fact_id])?;
                    touched_buckets.insert((bucket, model_key));
                } else if !state_existed {
                    touched_buckets.insert((bucket, model_key));
                }
            }
        }
        if !state_existed {
            for old in &legacy {
                if old.has_measured_tokens() {
                    touched_buckets.insert((old.bucket_start_epoch_s, old.model.as_deref().unwrap_or("").to_owned()));
                }
            }
        }
    }

    if let Some(spawn_token) = meta.spawn_token.as_deref().filter(|t| !t.is_empty())
        && !snapshot.session_id.starts_with(COORDINATOR_UNREADABLE_SPAWN_PREFIX)
        && (!state_existed || state_row.as_ref().and_then(|s| s.spawn_token.as_deref()) != Some(spawn_token))
    {
        let placeholder = format!("{COORDINATOR_UNREADABLE_SPAWN_PREFIX}{spawn_token}");
        conn.execute(
            "DELETE FROM coordinator_usage_slices WHERE session_id = ?1",
            params![placeholder],
        )?;
    }

    let legacy_by_bucket: BTreeMap<(i64, String), &CoordinatorUsageSlice> = legacy
        .iter()
        .filter(|old| old.has_measured_tokens())
        .map(|old| {
            (
                (old.bucket_start_epoch_s, old.model.as_deref().unwrap_or("").to_owned()),
                old,
            )
        })
        .collect();

    let mut written = 0usize;
    if !touched_buckets.is_empty() {
        let mut bucket_facts_stmt = conn.prepare(SELECT_BUCKET_FACTS_SQL)?;
        let mut upsert_slice_stmt = conn.prepare(&upsert_sql(false))?;
        let mut delete_slice_stmt = conn.prepare(
            "DELETE FROM coordinator_usage_slices
             WHERE session_id = ?1 AND bucket_start_epoch_s = ?2 AND model_key = ?3",
        )?;

        for (bucket_start_epoch_s, model_key) in &touched_buckets {
            let bucket_facts: Vec<StoredFact> = bucket_facts_stmt
                .query_map(
                    params![snapshot.session_id, bucket_start_epoch_s, model_key],
                    StoredFact::from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let has_missing_fact = bucket_facts.iter().any(|f| f.source_missing);
            let mut compactions_unknown = bucket_facts
                .iter()
                .any(|f| f.rounds.unwrap_or(0) > 0 && f.compactions.is_none());
            let mut inbound_turns_unknown = bucket_facts
                .iter()
                .any(|f| f.rounds.unwrap_or(0) > 0 && f.inbound_turns.is_none());
            let mut summed: Option<CoordinatorUsageSlice> = None;
            for fact in bucket_facts {
                let slice = fact.into_slice(&snapshot.session_id, &meta, &effective_status);
                if let Some(total) = summed.as_mut() {
                    sum_fact(total, &slice);
                } else {
                    summed = Some(slice);
                }
            }
            let legacy_floor = legacy_by_bucket
                .get(&(*bucket_start_epoch_s, model_key.clone()))
                .copied();
            let has_legacy_floor = legacy_floor.is_some();
            if let Some(old) = legacy_floor {
                if old.rounds.unwrap_or(0) > 0 {
                    if old.compactions.is_none() {
                        compactions_unknown = true;
                    }
                    if old.inbound_turns.is_none() {
                        inbound_turns_unknown = true;
                    }
                }
                if let Some(total) = summed.as_mut() {
                    if old.rounds.unwrap_or(0) > 0 && old.peak_context_tokens.is_none() {
                        total.context_unknown = true;
                    }
                    retain_counts(total, old);
                } else {
                    let mut slice = old.clone();
                    slice.status = effective_status.clone();
                    slice.spawn_token = meta.spawn_token.clone().or(slice.spawn_token);
                    slice.launched_model = meta.launched_model.clone().or(slice.launched_model);
                    summed = Some(slice);
                }
            }
            if let Some(mut slice) = summed {
                finish_context(&mut slice, compactions_unknown, inbound_turns_unknown);
                slice.usage_unavailable = if has_legacy_floor {
                    Some(LEGACY_FLOOR_GAP.to_owned())
                } else if let Some(gap) = &snapshot.capture_gap {
                    Some(gap.clone())
                } else if has_missing_fact {
                    Some(MISSING_FACTS_GAP.to_owned())
                } else if slice.has_measured_tokens() {
                    None
                } else {
                    slice.usage_unavailable
                };
                execute_slice_upsert(&mut upsert_slice_stmt, &slice, now)?;
                written += 1;
            } else {
                delete_slice_stmt.execute(params![snapshot.session_id, bucket_start_epoch_s, model_key])?;
            }
        }
    }

    // Retire the initial unknown stand-in once facts exist. Fact-backed
    // unmeasured slices (including duration-only buckets) remain meaningful.
    if !incoming_facts.is_empty() {
        conn.execute(
            "DELETE FROM coordinator_usage_slices AS s
             WHERE s.session_id = ?1
               AND s.input_tokens IS NULL AND s.output_tokens IS NULL
               AND s.cache_creation_tokens IS NULL AND s.cache_read_tokens IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM coordinator_usage_facts AS f
                   WHERE f.session_id = s.session_id
                     AND f.bucket_start_epoch_s = s.bucket_start_epoch_s
                     AND f.model_key = s.model_key
               )",
            params![snapshot.session_id],
        )?;
    }

    let has_existing_slices: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_usage_slices WHERE session_id = ?1)",
        params![snapshot.session_id],
        |row| row.get(0),
    )?;
    if !has_existing_slices && !snapshot.slices.is_empty() {
        let mut upsert_slice_stmt = conn.prepare(&upsert_sql(false))?;
        for slice in &snapshot.slices {
            execute_slice_upsert(&mut upsert_slice_stmt, slice, now)?;
            written += 1;
        }
    } else if has_existing_slices {
        if snapshot.capture_gap != stored_read_gap {
            if let Some(reason) = snapshot.capture_gap.as_deref() {
                conn.execute(
                    "UPDATE coordinator_usage_slices
                     SET usage_unavailable = ?2, updated_at = ?3
                     WHERE session_id = ?1 AND COALESCE(usage_unavailable, '') != ?4",
                    params![snapshot.session_id, reason, now, LEGACY_FLOOR_GAP],
                )?;
            } else {
                // Transient read error cleared: restore each slice's gap purely
                // from its own legacy floor or missing stored facts.
                let mut existing_stmt = conn.prepare(
                    "SELECT bucket_start_epoch_s, model_key,
                            (input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                             OR cache_creation_tokens IS NOT NULL OR cache_read_tokens IS NOT NULL)
                     FROM coordinator_usage_slices
                     WHERE session_id = ?1",
                )?;
                let slices: Vec<(i64, String, bool)> = existing_stmt
                    .query_map([&snapshot.session_id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(existing_stmt);

                let mut has_missing_stmt = conn.prepare(
                    "SELECT EXISTS(
                         SELECT 1 FROM coordinator_usage_facts
                         WHERE session_id = ?1 AND bucket_start_epoch_s = ?2 AND model_key = ?3
                           AND source_missing = 1
                     )",
                )?;
                let mut update_gap_stmt = conn.prepare(
                    "UPDATE coordinator_usage_slices
                     SET usage_unavailable = ?4, updated_at = ?5
                     WHERE session_id = ?1 AND bucket_start_epoch_s = ?2 AND model_key = ?3",
                )?;
                for (bucket, model_key, has_measured) in slices {
                    if touched_buckets.contains(&(bucket, model_key.clone())) {
                        continue;
                    }
                    let has_legacy = legacy_by_bucket.contains_key(&(bucket, model_key.clone()));
                    let has_missing: bool = has_missing_stmt
                        .query_row(params![snapshot.session_id, bucket, model_key], |row| row.get(0))?;
                    let new_gap: Option<&str> = if has_legacy {
                        Some(LEGACY_FLOOR_GAP)
                    } else if has_missing {
                        Some(MISSING_FACTS_GAP)
                    } else if has_measured {
                        None
                    } else {
                        continue;
                    };
                    update_gap_stmt.execute(params![snapshot.session_id, bucket, model_key, new_gap, now])?;
                }
            }
        }
        // Propagate status changes (e.g. active -> completed) and newly
        // discovered launch metadata without erasing stored launch metadata.
        conn.execute(
            "UPDATE coordinator_usage_slices
             SET status = ?2,
                 spawn_token = COALESCE(?3, spawn_token),
                 launched_model = COALESCE(?4, launched_model),
                 effort_value = COALESCE(?5, effort_value),
                 effort_source = COALESCE(?6, effort_source),
                 updated_at = ?7
             WHERE session_id = ?1
               AND (status != ?2
                    OR (?3 IS NOT NULL AND spawn_token IS NULL)
                    OR (?4 IS NOT NULL AND launched_model IS NULL)
                    OR (?5 IS NOT NULL AND effort_value IS NULL)
                    OR (?6 IS NOT NULL AND effort_source IS NULL))",
            params![
                snapshot.session_id,
                effective_status,
                meta.spawn_token,
                meta.launched_model,
                meta.effort_value,
                meta.effort_source,
                now,
            ],
        )?;
    }

    let legacy_json = if legacy.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&legacy)?)
    };
    let next_state = CaptureStateRow {
        read_gap: snapshot.capture_gap.clone(),
        legacy_json,
        spawn_token: meta.spawn_token,
        launched_model: meta.launched_model,
        source: Some(meta.source),
        driver: meta.driver,
        host_id: Some(meta.host_id),
        experiment_arms: meta.experiment_arms,
        kind: meta.kind,
        effort_value: meta.effort_value,
        effort_source: meta.effort_source,
    };
    if state_row.as_ref() != Some(&next_state) {
        conn.execute(
            "INSERT INTO coordinator_usage_capture_state (
                 session_id, gap, legacy_slices, spawn_token, launched_model, source, driver, host_id,
                 experiment_arms, kind, effort_value, effort_source
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_id) DO UPDATE SET
                 gap = excluded.gap,
                 legacy_slices = excluded.legacy_slices,
                 spawn_token = excluded.spawn_token,
                 launched_model = excluded.launched_model,
                 source = excluded.source,
                 driver = excluded.driver,
                 host_id = excluded.host_id,
                 experiment_arms = excluded.experiment_arms,
                 kind = excluded.kind,
                 effort_value = excluded.effort_value,
                 effort_source = excluded.effort_source",
            params![
                snapshot.session_id,
                next_state.read_gap,
                next_state.legacy_json,
                next_state.spawn_token,
                next_state.launched_model,
                next_state.source,
                next_state.driver,
                next_state.host_id,
                next_state.experiment_arms,
                next_state.kind,
                next_state.effort_value,
                next_state.effort_source,
            ],
        )?;
    }

    Ok(written)
}

fn sum_fact(total: &mut CoordinatorUsageSlice, fact: &CoordinatorUsageSlice) {
    let ttl_unknown = (total.has_measured_tokens() && total.cache_creation_5m_tokens.is_none())
        || (fact.has_measured_tokens() && fact.cache_creation_5m_tokens.is_none());
    total.usage_unavailable = total
        .usage_unavailable
        .clone()
        .or_else(|| fact.usage_unavailable.clone());
    total.first_event_at = total.first_event_at.min(fact.first_event_at);
    total.last_event_at = total.last_event_at.max(fact.last_event_at);
    total.input_tokens = match (total.input_tokens, fact.input_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.output_tokens = match (total.output_tokens, fact.output_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.cache_creation_tokens = match (total.cache_creation_tokens, fact.cache_creation_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.cache_creation_5m_tokens = match (total.cache_creation_5m_tokens, fact.cache_creation_5m_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.cache_creation_1h_tokens = match (total.cache_creation_1h_tokens, fact.cache_creation_1h_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.cache_read_tokens = match (total.cache_read_tokens, fact.cache_read_tokens) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.rounds = match (total.rounds, fact.rounds) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.agent_active_ms = match (total.agent_active_ms, fact.agent_active_ms) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    if ttl_unknown {
        total.cache_creation_5m_tokens = None;
        total.cache_creation_1h_tokens = None;
    }
    total.peak_context_tokens = total.peak_context_tokens.max(fact.peak_context_tokens);
    total.context_unknown |= fact.context_unknown;
    total.compactions = match (total.compactions, fact.compactions) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
    total.inbound_turns = match (total.inbound_turns, fact.inbound_turns) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    };
}

/// Settles a summed slice's context figures once every fact is in: a single
/// call whose prompt size is unknown leaves the peak unknown, because the
/// unseen call could be the largest; a single call fact that predates event
/// counting (NULL compactions or inbound turns) leaves the corresponding
/// bucket count unknown rather than reporting a partial sum. The marker is
/// fact-level and is not stored.
fn finish_context(slice: &mut CoordinatorUsageSlice, compactions_unknown: bool, inbound_turns_unknown: bool) {
    if slice.context_unknown {
        slice.peak_context_tokens = None;
    }
    if compactions_unknown {
        slice.compactions = None;
    }
    if inbound_turns_unknown {
        slice.inbound_turns = None;
    }
    slice.context_unknown = false;
}

/// Token cost records for `boss cost window` / `top`. Event-only slices
/// (a compaction or inbound turn in an hour with no model call) have every
/// token class NULL and no `usage_unavailable` reason; they belong to usage
/// rows for context figures, not to token measurement.
pub(crate) fn query_coordinator_cost_records(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<CostRunRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, status, bucket_start_epoch_s, first_event_at,
                model, driver, input_tokens, output_tokens,
                cache_creation_tokens, cache_read_tokens,
                agent_active_ms, usage_unavailable,
                cache_creation_5m_tokens, cache_creation_1h_tokens,
                launched_model, rounds, compactions, inbound_turns, kind,
                effort_value, effort_source
         FROM coordinator_usage_slices
         WHERE bucket_start_epoch_s >= ?1 AND bucket_start_epoch_s < ?2
           AND (
             input_tokens IS NOT NULL
             OR output_tokens IS NOT NULL
             OR cache_creation_tokens IS NOT NULL
             OR cache_read_tokens IS NOT NULL
             OR usage_unavailable IS NOT NULL
             OR rounds IS NOT NULL
             OR (compactions IS NULL AND inbound_turns IS NULL)
           )
         ORDER BY bucket_start_epoch_s ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], map_cost_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

fn coordinator_kind_from_row(kind: Option<String>) -> String {
    kind.filter(|kind| !kind.is_empty())
        .unwrap_or_else(default_coordinator_kind)
}

fn coordinator_execution_prefix(kind: &str) -> &'static str {
    if kind == BG_COORDINATOR_USAGE_KIND {
        BG_COORDINATOR_EXECUTION_ID_PREFIX
    } else {
        COORDINATOR_EXECUTION_ID_PREFIX
    }
}

fn map_cost_record(row: &Row) -> rusqlite::Result<CostRunRecord> {
    let session_id: String = row.get(1)?;
    let status: String = row.get(2)?;
    let kind = coordinator_kind_from_row(row.get(19)?);
    let effort_source: Option<String> = row.get(21)?;
    let effort_value =
        boss_protocol::reported_effort_value(row.get::<_, Option<String>>(20)?.as_deref(), effort_source.as_deref());
    Ok(CostRunRecord {
        review_round: None,
        pr_outcome: None,
        rounds: row.get(16)?,
        peak_context_tokens: None,
        first_call_context_tokens: None,
        compactions: row.get(17)?,
        inbound_turns: row.get(18)?,
        run_id: row.get(0)?,
        execution_id: format!("{}{session_id}", coordinator_execution_prefix(&kind)),
        work_item_id: kind.clone(),
        work_item_name: Some(coordinator_session_label_for(&kind, &session_id)),
        execution_kind: kind,
        execution_status: status.clone(),
        run_status: status,
        created_at_epoch_s: row.get(3)?,
        work_item_short_id: None,
        model: row.get(5)?,
        execution_model: row.get(15)?,
        reasoning: None,
        effort_level: None,
        effort_value,
        effort_source,
        input_tokens: row.get(7)?,
        output_tokens: row.get(8)?,
        cache_creation_tokens: row.get(9)?,
        cache_creation_5m_tokens: row.get(13)?,
        cache_creation_1h_tokens: row.get(14)?,
        cache_read_tokens: row.get(10)?,
        agent_active_ms: row.get(11)?,
        started_at_epoch_s: row.get(4)?,
        finished_at_epoch_s: None,
        driver: row.get(6)?,
        usage_unavailable: row.get(12)?,
        pipeline_stage: None,
        provider_credits: None,
        tool_calls_json: None,
    })
}

pub(crate) fn query_coordinator_usage_records(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<UsageRunRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, status, host_id, driver, launched_model,
                first_event_at, last_event_at,
                MIN(first_event_at) OVER (PARTITION BY session_id),
                MAX(last_event_at) OVER (PARTITION BY session_id),
                model, input_tokens, output_tokens,
                cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
                cache_read_tokens, rounds, agent_active_ms, usage_unavailable,
                bucket_start_epoch_s, peak_context_tokens, compactions, inbound_turns,
                experiment_arms, kind, effort_value, effort_source
         FROM coordinator_usage_slices
         WHERE bucket_start_epoch_s >= ?1 AND bucket_start_epoch_s < ?2
         ORDER BY bucket_start_epoch_s ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![since_epoch_s, until_epoch_s], map_usage_record)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

fn map_usage_record(row: &Row) -> rusqlite::Result<UsageRunRecord> {
    let session_id: String = row.get(1)?;
    let status: String = row.get(2)?;
    let host_id: String = row.get(3)?;
    let driver = row
        .get::<_, Option<String>>(4)?
        .filter(|slug| !slug.is_empty())
        .map_or(RecordedDriver::Unknown, RecordedDriver::LaunchTuple);
    let launched_model: Option<String> = row.get(5)?;
    let first_event_at: i64 = row.get(6)?;
    let last_event_at: i64 = row.get(7)?;
    let session_started_at: i64 = row.get(8)?;
    let session_last_event_at: i64 = row.get(9)?;
    let is_completed = status == "completed";
    let kind = coordinator_kind_from_row(row.get(25)?);
    let execution_effort_source: Option<String> = row.get(27)?;
    let execution_effort_value = boss_protocol::reported_effort_value(
        row.get::<_, Option<String>>(26)?.as_deref(),
        execution_effort_source.as_deref(),
    );

    Ok(UsageRunRecord {
        cost_attribution: Default::default(),
        execution_peers: Vec::new(),
        run_id: row.get(0)?,
        run_status: status.clone(),
        run_created_at_epoch_s: row.get(20)?,
        run_host_id: host_id.clone(),
        execution_id: format!("{}{session_id}", coordinator_execution_prefix(&kind)),
        work_item_id: format!("{kind}:{session_id}"),
        execution_kind: kind,
        execution_status: status,
        execution_created_at_epoch_s: session_started_at,
        run_started_at_epoch_s: Some(first_event_at),
        run_finished_at_epoch_s: is_completed.then_some(last_event_at),
        rounds: row.get(17)?,
        agent_active_ms: row.get(18)?,
        run_model: row.get(10)?,
        input_tokens: row.get(11)?,
        output_tokens: row.get(12)?,
        cache_creation_tokens: row.get(13)?,
        cache_creation_5m_tokens: row.get(14)?,
        cache_creation_1h_tokens: row.get(15)?,
        cache_read_tokens: row.get(16)?,
        usage_unavailable: row.get(19)?,
        // Hourly coordinator slices are not worker runs with a first-call context.
        first_call_context_tokens: None,
        first_call_cache_write_tokens: None,
        peak_context_tokens: row.get(21)?,
        compactions: row.get(22)?,
        inbound_turns: row.get(23)?,
        tool_calls_json: None,
        provider_credits: None,
        active_timing: None,
        execution_started_at_epoch_s: Some(session_started_at),
        execution_finished_at_epoch_s: is_completed.then_some(session_last_event_at),
        execution_pr_url: None,
        execution_host_id: Some(host_id),
        driver,
        execution_model: launched_model,
        execution_effort: None,
        execution_effort_value,
        execution_effort_source,
        execution_run_done_outcome: None,
        execution_error_text: None,
        execution_abandon_reason: None,
        execution_launch_failed: false,
        owning_task_id: None,
        experiment_family_id: None,
        experiment_arms: row.get(24)?,
        review_member_role: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::open_db;

    #[test]
    fn migration_adds_coordinator_usage_slices_on_upgrade() {
        let (dir, db) = open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE coordinator_usage_slices;
                 DELETE FROM schema_migrations WHERE id = '{MIGRATION_ID}';"
            ))
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'coordinator_usage_slices')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            present,
            "opening an older database must create coordinator_usage_slices"
        );
        drop(dir);
    }

    #[test]
    fn upsert_is_idempotent_and_retires_spawn_placeholder() {
        let (_dir, db) = open_db();
        let placeholder = CoordinatorSessionSnapshot::builder()
            .session_id("spawn:tok-1")
            .spawn_token("tok-1")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("spawn:tok-1")
                    .spawn_token("tok-1")
                    .source("claude_transcript")
                    .driver("claude")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_650)
                    .last_event_at(3_650)
                    .usage_unavailable("Coordinator transcript not found")
                    .build(),
            ])
            .build();
        db.upsert_coordinator_session_usage(&placeholder).unwrap();
        assert_eq!(db.cost_records_for_window(0, 10_000).unwrap().len(), 1);
        assert_eq!(db.cost_records_for_window(0, 10_000).unwrap()[0].input_tokens, None);

        let real = CoordinatorSessionSnapshot::builder()
            .session_id("sess-uuid-1")
            .spawn_token("tok-1")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("sess-uuid-1")
                    .spawn_token("tok-1")
                    .source("claude_transcript")
                    .driver("claude")
                    .launched_model("opus")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_650)
                    .last_event_at(3_900)
                    .model("claude-opus-4-6")
                    .input_tokens(1_000)
                    .output_tokens(200)
                    .cache_creation_tokens(500)
                    .cache_read_tokens(9_000)
                    .rounds(3)
                    .agent_active_ms(12_000)
                    .build(),
            ])
            .build();
        // Upserting twice must produce the exact same row and retire the placeholder.
        db.upsert_coordinator_session_usage(&real).unwrap();
        db.upsert_coordinator_session_usage(&real).unwrap();

        let records = db.cost_records_for_window(0, 10_000).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].execution_kind, COORDINATOR_USAGE_KIND);
        assert_eq!(records[0].execution_model.as_deref(), Some("opus"));
        assert_eq!(records[0].input_tokens, Some(1_000));
        assert_eq!(records[0].output_tokens, Some(200));
        assert_eq!(records[0].cache_creation_tokens, Some(500));
        assert_eq!(records[0].cache_read_tokens, Some(9_000));
        assert_eq!(records[0].usage_unavailable, None);
    }

    #[test]
    fn background_coordinator_slices_project_a_distinct_kind() {
        let (_dir, db) = open_db();
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("bg-sess-1")
                .kind(BG_COORDINATOR_USAGE_KIND)
                .slices(vec![
                    CoordinatorUsageSlice::builder()
                        .kind(BG_COORDINATOR_USAGE_KIND)
                        .session_id("bg-sess-1")
                        .source("claude_transcript")
                        .driver("claude")
                        .bucket_start_epoch_s(3_600)
                        .first_event_at(3_650)
                        .last_event_at(3_900)
                        .model("claude-opus-4-6")
                        .input_tokens(40)
                        .output_tokens(8)
                        .cache_creation_tokens(0)
                        .cache_read_tokens(0)
                        .rounds(1)
                        .inbound_turns(2)
                        .build(),
                ])
                .build(),
        )
        .unwrap();

        let cost = db.cost_records_for_window(0, 10_000).unwrap();
        assert_eq!(cost.len(), 1);
        assert_eq!(cost[0].execution_kind, BG_COORDINATOR_USAGE_KIND);
        assert_eq!(cost[0].work_item_id, BG_COORDINATOR_USAGE_KIND);
        assert_eq!(
            cost[0].execution_id,
            format!("{BG_COORDINATOR_EXECUTION_ID_PREFIX}bg-sess-1")
        );
        assert_eq!(
            cost[0].work_item_name.as_deref(),
            Some("Background coordinator session bg-sess-1")
        );

        let usage = db.usage_records_for_window(0, 10_000).unwrap();
        assert_eq!(usage.runs.len(), 1);
        assert_eq!(usage.runs[0].execution_kind, BG_COORDINATOR_USAGE_KIND);
        assert_eq!(usage.runs[0].work_item_id, "bg_coordinator:bg-sess-1");
        assert_eq!(usage.runs[0].inbound_turns, Some(2));
    }

    #[test]
    fn legacy_aggregate_upgrade_preserves_known_floor_with_explicit_gap() {
        let (_dir, db) = open_db();
        let path = db.path().to_owned();
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("legacy")
                .slices(vec![measured_slice("legacy", 3600, 700, 3900)])
                .build(),
        )
        .unwrap();
        {
            let effort_migration_id = crate::execution_launch_config::EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID;
            let conn = db.connect().unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE coordinator_usage_facts;
                DROP TABLE coordinator_usage_capture_state;
                DELETE FROM schema_migrations WHERE id IN (
                    '20261127_2215_coordinator_usage_facts',
                    '20261127_2305_coordinator_usage_capture_state',
                    '{FACTS_TYPED_AND_INDEXES_MIGRATION_ID}',
                    '{CONTEXT_EVENTS_MIGRATION_ID}',
                    '{KIND_MIGRATION_ID}',
                    '{effort_migration_id}'
                );"
            ))
            .unwrap();
        }
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        let facts = BTreeMap::from([("message:parent".into(), measured_slice("legacy", 3600, 100, 3800))]);
        let update = CoordinatorSessionSnapshot::builder()
            .session_id("legacy")
            .facts(facts)
            .slices(vec![measured_slice("legacy", 3600, 100, 3800)])
            .build();
        db.upsert_coordinator_session_usage(&update).unwrap();
        db.upsert_coordinator_session_usage(&update).unwrap();
        let rows = db.cost_records_for_window(0, 10000).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, Some(700));
        assert!(rows[0].usage_unavailable.as_ref().unwrap().contains("Legacy aggregate"));
    }

    #[test]
    fn capture_state_upgrade_keeps_existing_identified_contributions() {
        let (_dir, db) = open_db();
        let path = db.path().to_owned();
        let slice = measured_slice("session", 3600, 700, 3900);
        let snapshot = CoordinatorSessionSnapshot::builder()
            .session_id("session")
            .facts(BTreeMap::from([("message:old".into(), slice.clone())]))
            .slices(vec![slice])
            .build();
        db.upsert_coordinator_session_usage(&snapshot).unwrap();
        let effort_migration_id = crate::execution_launch_config::EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID;
        db.connect()
            .unwrap()
            .execute_batch(&format!(
                "DROP TABLE coordinator_usage_capture_state;
                DELETE FROM schema_migrations WHERE id IN (
                    '20261127_2305_coordinator_usage_capture_state',
                    '{FACTS_TYPED_AND_INDEXES_MIGRATION_ID}',
                    '{CONTEXT_EVENTS_MIGRATION_ID}',
                    '{KIND_MIGRATION_ID}',
                    '{effort_migration_id}'
                );"
            ))
            .unwrap();
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        db.upsert_coordinator_session_usage(&snapshot).unwrap();
        let rows = db.cost_records_for_window(0, 10000).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, Some(700));
        let count: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM coordinator_usage_facts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn coordinator_window_query_uses_bucket_index() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        let plan: String = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM coordinator_usage_slices
                 WHERE bucket_start_epoch_s >= 1000 AND bucket_start_epoch_s < 2000",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(
            plan.contains("coordinator_usage_slices_bucket_idx"),
            "coordinator window read must use its index, got:\n{plan}"
        );
    }

    fn measured_slice(session: &str, bucket: i64, input: i64, last_event_at: i64) -> CoordinatorUsageSlice {
        CoordinatorUsageSlice::builder()
            .session_id(session)
            .source("claude_transcript")
            .driver("claude")
            .bucket_start_epoch_s(bucket)
            .first_event_at(bucket + 10)
            .last_event_at(last_event_at)
            .model("claude-opus-4-6")
            .input_tokens(input)
            .output_tokens(1)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .build()
    }

    #[test]
    fn incomplete_read_keeps_known_usage_and_records_the_gap() {
        let (_dir, db) = open_db();
        let good = CoordinatorSessionSnapshot::builder()
            .session_id("sess-1")
            .slices(vec![measured_slice("sess-1", 3_600, 700, 3_900)])
            .build();
        db.upsert_coordinator_session_usage(&good).unwrap();

        // The parent transcript could not be read: only an unmeasured placeholder.
        let unreadable = CoordinatorSessionSnapshot::builder()
            .session_id("sess-1")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("sess-1")
                    .source("claude_transcript")
                    .bucket_start_epoch_s(7_200)
                    .first_event_at(7_200)
                    .last_event_at(7_200)
                    .usage_unavailable("unreadable")
                    .build(),
            ])
            .capture_gap("unreadable")
            .build();
        db.upsert_coordinator_session_usage(&unreadable).unwrap();

        let records = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(records.len(), 1, "no phantom placeholder next to measured usage");
        assert_eq!(records[0].input_tokens, Some(700), "known usage survives");
        assert_eq!(records[0].usage_unavailable.as_deref(), Some("unreadable"));

        // A partial re-read with fewer tokens never lowers the stored value,
        // while a later complete read clears the gap.
        let partial = CoordinatorSessionSnapshot::builder()
            .session_id("sess-1")
            .slices(vec![measured_slice("sess-1", 3_600, 500, 3_900)])
            .capture_gap("subagent unreadable")
            .build();
        db.upsert_coordinator_session_usage(&partial).unwrap();
        let records = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(records[0].input_tokens, Some(700));
        assert_eq!(records[0].usage_unavailable.as_deref(), Some("subagent unreadable"));

        let complete = CoordinatorSessionSnapshot::builder()
            .session_id("sess-1")
            .slices(vec![measured_slice("sess-1", 3_600, 800, 3_950)])
            .build();
        db.upsert_coordinator_session_usage(&complete).unwrap();
        let records = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(records[0].input_tokens, Some(800));
        assert_eq!(records[0].usage_unavailable, None);
    }

    #[test]
    fn full_replacement_that_would_lower_totals_is_downgraded_to_a_merge() {
        let (_dir, db) = open_db();
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("sess-1")
                .slices(vec![measured_slice("sess-1", 3_600, 700, 3_900)])
                .build(),
        )
        .unwrap();
        // The re-read no longer sees part of the session (for example a
        // removed subagent transcript) yet claims to be complete.
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("sess-1")
                .slices(vec![measured_slice("sess-1", 3_600, 300, 3_900)])
                .build(),
        )
        .unwrap();
        let records = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(records[0].input_tokens, Some(700));
        assert!(records[0].usage_unavailable.is_some());
    }

    #[test]
    fn window_membership_uses_the_hour_start_so_closed_windows_stay_stable() {
        let (_dir, db) = open_db();
        // Two messages in the hour starting at 3_600, on either side of 5_000.
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("sess-1")
                .slices(vec![measured_slice("sess-1", 3_600, 100, 4_000)])
                .build(),
        )
        .unwrap();
        let closed_before = db.cost_records_for_window(3_600, 7_200).unwrap();
        assert_eq!(closed_before.len(), 1);
        assert_eq!(closed_before[0].created_at_epoch_s, 3_600);

        // A later message in the same hour (after the window's `until` of 5_000
        // for a sub-hour window) must not move the slice across the boundary.
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("sess-1")
                .slices(vec![measured_slice("sess-1", 3_600, 250, 6_900)])
                .build(),
        )
        .unwrap();
        let sub_hour = db.cost_records_for_window(3_600, 5_000).unwrap();
        assert_eq!(sub_hour.len(), 1, "slice stays in the window containing its hour start");
        assert_eq!(db.cost_records_for_window(3_600, 7_200).unwrap().len(), 1);
        assert!(db.cost_records_for_window(0, 3_600).unwrap().is_empty());
        assert!(db.cost_records_for_window(7_200, 10_800).unwrap().is_empty());
    }

    /// A fact the way the transcript tail emits it: `message:` carries a call's
    /// tokens and prompt size; `event:` carries a compaction or inbound turn.
    fn call_fact(bucket: i64, peak: Option<i64>, input: i64) -> CoordinatorUsageSlice {
        CoordinatorUsageSlice::builder()
            .session_id("sess-1")
            .source("claude_transcript")
            .driver("claude")
            .bucket_start_epoch_s(bucket)
            .first_event_at(bucket + 5)
            .last_event_at(bucket + 5)
            .model("claude-opus-4-6")
            .input_tokens(input)
            .output_tokens(1)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .rounds(1)
            .maybe_peak_context_tokens(peak)
            .context_unknown(peak.is_none())
            .compactions(0)
            .inbound_turns(0)
            .build()
    }

    fn event_fact(bucket: i64, compactions: i64, inbound: i64, model: Option<&str>) -> CoordinatorUsageSlice {
        CoordinatorUsageSlice::builder()
            .maybe_model(model)
            .session_id("sess-1")
            .source("claude_transcript")
            .driver("claude")
            .bucket_start_epoch_s(bucket)
            .first_event_at(bucket + 20)
            .last_event_at(bucket + 20)
            .compactions(compactions)
            .inbound_turns(inbound)
            .build()
    }

    fn facts_snapshot(facts: Vec<(&str, CoordinatorUsageSlice)>, arms: Option<&str>) -> CoordinatorSessionSnapshot {
        CoordinatorSessionSnapshot::builder()
            .session_id("sess-1")
            .facts(facts.into_iter().map(|(key, fact)| (key.to_owned(), fact)).collect())
            .maybe_experiment_arms(arms)
            .build()
    }

    const OPUS: Option<&str> = Some("claude-opus-4-6");

    fn coordinator_runs(db: &WorkDb) -> Vec<UsageRunRecord> {
        db.usage_records_for_window(0, 100_000).unwrap().runs
    }

    #[test]
    fn cost_records_keep_duration_only_and_round_only_slices() {
        let (_dir, db) = open_db();
        let duration = CoordinatorUsageSlice::builder()
            .session_id("sess-1")
            .source("claude_transcript")
            .driver("claude")
            .bucket_start_epoch_s(3_600)
            .first_event_at(3_605)
            .last_event_at(3_606)
            .agent_active_ms(1_000)
            .build();
        let mut round = duration.clone();
        round.bucket_start_epoch_s = 10_800;
        round.rounds = Some(1);
        round.compactions = Some(0);
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![
                ("duration", duration),
                ("event:inbound", event_fact(7_200, 0, 1, None)),
                ("round", round),
            ],
            None,
        ))
        .unwrap();
        let records = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(
            records.len(),
            2,
            "only the positively identified event slice is excluded"
        );
        assert_eq!(records[0].agent_active_ms, Some(1_000));
        assert_eq!(records[0].input_tokens, None);
        assert_eq!(records[0].usage_unavailable, None);
        assert_eq!(records[0].rounds, None);
        assert_eq!(records[0].compactions, None);
        assert_eq!(records[0].inbound_turns, None);
        assert_eq!(records[1].rounds, Some(1));
        assert_eq!(records[1].compactions, Some(0));
    }

    #[test]
    fn context_figures_are_summed_per_slice_and_event_slices_stay_tokenless() {
        let (_dir, db) = open_db();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![
                ("message:m1", call_fact(3_600, Some(100), 10)),
                ("message:m2", call_fact(3_600, Some(180), 20)),
                ("event:c1", event_fact(3_600, 1, 0, OPUS)),
                ("event:i1", event_fact(3_600, 0, 1, OPUS)),
                ("event:i2", event_fact(3_600, 0, 1, OPUS)),
                // An event in an hour with no calls makes its own tokenless slice.
                ("event:i3", event_fact(7_200, 0, 1, None)),
            ],
            None,
        ))
        .unwrap();
        let runs = coordinator_runs(&db);
        assert_eq!(runs.len(), 2);
        let busy = runs.iter().find(|r| r.run_created_at_epoch_s == 3_600).unwrap();
        assert_eq!(busy.peak_context_tokens, Some(180));
        assert_eq!(busy.compactions, Some(1));
        assert_eq!(busy.inbound_turns, Some(2));
        assert_eq!(busy.input_tokens, Some(30));
        let quiet = runs.iter().find(|r| r.run_created_at_epoch_s == 7_200).unwrap();
        assert_eq!(quiet.rounds, None);
        assert_eq!(quiet.peak_context_tokens, None);
        assert_eq!(quiet.input_tokens, None, "an event adds no tokens");
        assert_eq!(quiet.inbound_turns, Some(1));
        let cost = db.cost_records_for_window(0, 100_000).unwrap();
        assert_eq!(cost.len(), 1, "the tokenless event slice is not a cost record");
        assert_eq!(cost[0].input_tokens, Some(30));

        // Re-reading is idempotent: the same facts never double count.
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![
                ("event:i1", event_fact(3_600, 0, 1, OPUS)),
                ("message:m1", call_fact(3_600, Some(100), 10)),
            ],
            None,
        ))
        .unwrap();
        let busy = coordinator_runs(&db)
            .into_iter()
            .find(|r| r.run_created_at_epoch_s == 3_600)
            .unwrap();
        assert_eq!(busy.inbound_turns, Some(2));
        assert_eq!(busy.compactions, Some(1));
        assert_eq!(busy.peak_context_tokens, Some(180));
    }

    #[test]
    fn one_call_with_an_unknown_prompt_size_leaves_the_slice_peak_unknown() {
        let (_dir, db) = open_db();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![
                ("message:m1", call_fact(3_600, Some(500), 10)),
                ("message:m2", call_fact(3_600, None, 20)),
            ],
            None,
        ))
        .unwrap();
        let runs = coordinator_runs(&db);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].peak_context_tokens, None,
            "the unseen call could be larger than 500, so no peak is claimed"
        );
        assert_eq!(runs[0].input_tokens, Some(30), "tokens are unaffected");

        // A later read that exposes the size settles the figure; it never
        // regresses to unknown once known.
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m2", call_fact(3_600, Some(900), 20))],
            None,
        ))
        .unwrap();
        assert_eq!(coordinator_runs(&db)[0].peak_context_tokens, Some(900));
        db.upsert_coordinator_session_usage(&facts_snapshot(vec![("message:m2", call_fact(3_600, None, 20))], None))
            .unwrap();
        assert_eq!(coordinator_runs(&db)[0].peak_context_tokens, Some(900));
    }

    #[test]
    fn experiment_arms_are_set_once_when_the_session_is_first_captured() {
        let (_dir, db) = open_db();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m1", call_fact(3_600, Some(100), 10))],
            Some(r#"{"coordinator_size_rotation":"treatment"}"#),
        ))
        .unwrap();
        // The flag changes while the session keeps running.
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m2", call_fact(7_200, Some(100), 10))],
            Some("{}"),
        ))
        .unwrap();
        let runs = coordinator_runs(&db);
        assert_eq!(runs.len(), 2);
        for run in &runs {
            assert_eq!(
                run.experiment_arms.as_deref(),
                Some(r#"{"coordinator_size_rotation":"treatment"}"#),
                "every slice of a session reports the arms it started under"
            );
        }
    }

    #[test]
    fn a_session_captured_before_arms_were_recorded_stays_not_recorded() {
        let (_dir, db) = open_db();
        // Captured without a resolver, as every session was before arms existed.
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m1", call_fact(3_600, Some(100), 10))],
            None,
        ))
        .unwrap();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m2", call_fact(3_600, Some(100), 10))],
            Some(r#"{"coordinator_size_rotation":"treatment"}"#),
        ))
        .unwrap();
        assert!(
            coordinator_runs(&db).iter().all(|r| r.experiment_arms.is_none()),
            "a flag turned on later is never read back onto earlier usage"
        );
    }

    #[test]
    fn migration_is_idempotent_and_marks_legacy_facts_context_unknown() {
        let (dir, db) = open_db();
        let path = db.path().to_path_buf();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:m1", call_fact(3_600, Some(100), 10))],
            None,
        ))
        .unwrap();
        {
            // Shape the stored fact as a pre-migration row: no recorded size.
            let conn = db.connect().unwrap();
            conn.execute_batch(&format!(
                "UPDATE coordinator_usage_facts
                    SET peak_context_tokens = NULL, context_unknown = 0, compactions = NULL, inbound_turns = NULL;
                 UPDATE coordinator_usage_slices
                    SET peak_context_tokens = NULL, compactions = NULL, inbound_turns = NULL;
                 DELETE FROM schema_migrations WHERE id = '{CONTEXT_EVENTS_MIGRATION_ID}';"
            ))
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let unknown: i64 = conn
            .query_row(
                "SELECT context_unknown FROM coordinator_usage_facts WHERE fact_id = 'message:m1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unknown, 1, "a legacy fact has no recorded prompt size until re-read");
        drop(conn);
        let runs = coordinator_runs(&upgraded);
        assert_eq!(
            runs[0].peak_context_tokens, None,
            "legacy slices report no figure, never zero"
        );
        assert_eq!(runs[0].compactions, None);
        assert_eq!(runs[0].inbound_turns, None);
        drop(dir);
    }

    #[test]
    fn kept_legacy_fact_in_same_bucket_keeps_peak_compactions_and_inbound_unknown() {
        let (dir, db) = open_db();
        let path = db.path().to_path_buf();
        db.upsert_coordinator_session_usage(&facts_snapshot(
            vec![("message:legacy", call_fact(3_600, Some(100), 10))],
            None,
        ))
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(&format!(
                "UPDATE coordinator_usage_facts
                    SET peak_context_tokens = NULL, context_unknown = 0, compactions = NULL, inbound_turns = NULL;
                 UPDATE coordinator_usage_slices
                    SET peak_context_tokens = NULL, compactions = NULL, inbound_turns = NULL;
                 DELETE FROM schema_migrations WHERE id = '{CONTEXT_EVENTS_MIGRATION_ID}';"
            ))
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        // A later incremental snapshot adds a newly scanned call and event fact
        // in the same hour bucket while the legacy fact is missing from the
        // reread and kept. Its unknown state must not be overwritten by the new
        // facts' known values.
        let mut event = call_fact(3_600, None, 20);
        event.rounds = None;
        event.peak_context_tokens = None;
        event.context_unknown = false;
        event.compactions = Some(1);
        event.inbound_turns = Some(2);
        upgraded
            .upsert_coordinator_session_usage(&facts_snapshot(
                vec![("message:new", call_fact(3_600, Some(50_000), 15)), ("event:c1", event)],
                None,
            ))
            .unwrap();
        let runs = coordinator_runs(&upgraded);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].peak_context_tokens, None,
            "a kept legacy fact with unknown prompt size keeps the bucket peak unknown"
        );
        assert_eq!(
            runs[0].compactions, None,
            "a kept legacy fact predating event counts keeps bucket compactions unknown"
        );
        assert_eq!(
            runs[0].inbound_turns, None,
            "a kept legacy fact predating event counts keeps bucket inbound turns unknown"
        );
        drop(dir);
    }
}
