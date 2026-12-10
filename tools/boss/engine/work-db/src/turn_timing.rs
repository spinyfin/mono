//! Per-run turn-boundary timing evidence and host-sleep overlap projection.
//!
//! Stores genuine provider-emitted turn start/end timestamps, nested/subagent
//! provenance, duration source, and open/untimed turn status beside `work_runs`
//! without altering provider-reported `agent_active_ms` totals or fabricating
//! missing boundaries from duration arithmetic.
//!
//! At report time, projects stored turns against the durable
//! `host_suspension_brackets` ledger in the report's database snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_host_suspension::{OverlapCoverage, SleepOverlapTruth, bounded_suspension_overlap};
use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason, RunActiveTiming};

use super::*;
use crate::host_timing::{
    HOST_TIMING_WINDOW_QUERY_MAX, IndexedWindows, StoredHostTimingBracket, query_host_suspension_brackets, touches,
};
use crate::run_rows::resolve_run_id_for_execution_hooks;

pub(crate) const MIGRATION_ID: &str = "20261210_0025_run_turn_timing";

/// `metadata.key` stamped once when the turn-timing tables are created.
pub const TURN_TIMING_SINCE_METADATA_KEY: &str = "turn_timing_since";

/// Resolution passed to `bounded_suspension_overlap` (matches millisecond turn timestamps).
const TURN_OVERLAP_RESOLUTION_MS: u64 = 1_000;

/// Strict 1 ms nanosecond ceiling for proving a turn sleep-clean across real
/// OS clock-read brackets whose microsecond `read_uncertainty_ns` rounds up to
/// 1 ms per bracket under ceiling division. Any real suspension >= 1 ms stays
/// outside this bound and remains `Unknown` (partial-bracket ambiguity) or
/// `Confirmed`.
const CLEAN_READ_JITTER_CEILING_NS: u128 = 1_000_000;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_turn_timing_captures (
            run_id               TEXT PRIMARY KEY NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
            subagents_incomplete INTEGER NOT NULL DEFAULT 0 CHECK (subagents_incomplete IN (0, 1)),
            recorded_at          TEXT NOT NULL
        ) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS run_turn_timings (
            run_id              TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
            transcript_scope    TEXT NOT NULL DEFAULT '',
            turn_id             TEXT NOT NULL CHECK (turn_id <> ''),
            provider            TEXT NOT NULL CHECK (provider IN ('claude', 'codex')),
            parent_turn_id      TEXT,
            is_nested           INTEGER NOT NULL DEFAULT 0 CHECK (is_nested IN (0, 1)),
            status              TEXT NOT NULL CHECK (status IN ('open', 'closed_measured', 'closed_untimed')),
            duration_ms         INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
            duration_source     TEXT NOT NULL CHECK (duration_source IN ('native', 'boundary_fallback', 'none')),
            start_wall_unix_ms  INTEGER,
            end_wall_unix_ms    INTEGER,
            recorded_at         TEXT NOT NULL,
            PRIMARY KEY (run_id, transcript_scope, turn_id)
        ) WITHOUT ROWID;",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)",
        params![TURN_TIMING_SINCE_METADATA_KEY, now_string()],
    )?;
    Ok(())
}

/// Provider whose transcript produced a turn-timing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnTimingProvider {
    Claude,
    Codex,
}

impl TurnTimingProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            other => bail!("unknown turn timing provider {other:?}"),
        }
    }
}

/// How a turn's `duration_ms` was obtained from the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnDurationSource {
    /// Provider-emitted native duration (`system/turn_duration.durationMs` or
    /// Codex `task_complete`/`turn_aborted` `duration_ms`).
    Native,
    /// Derived from genuine provider-emitted start and end timestamps when no
    /// native duration record was emitted (e.g. Claude print mode or interrupt).
    BoundaryFallback,
    /// No valid duration observed (open or untimed turn).
    None,
}

impl TurnDurationSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::BoundaryFallback => "boundary_fallback",
            Self::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "native" => Ok(Self::Native),
            "boundary_fallback" => Ok(Self::BoundaryFallback),
            "none" => Ok(Self::None),
            other => bail!("unknown turn duration source {other:?}"),
        }
    }
}

/// Completeness state of one captured turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnTimingStatus {
    /// Turn started without a closing boundary (truncated / crashed / in flight).
    Open,
    /// Turn closed with a valid non-negative duration.
    ClosedMeasured,
    /// Turn closed without a native duration and without valid start/end timestamps.
    ClosedUntimed,
}

impl TurnTimingStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::ClosedMeasured => "closed_measured",
            Self::ClosedUntimed => "closed_untimed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "open" => Ok(Self::Open),
            "closed_measured" => Ok(Self::ClosedMeasured),
            "closed_untimed" => Ok(Self::ClosedUntimed),
            other => bail!("unknown turn timing status {other:?}"),
        }
    }
}

/// One turn captured from a driver transcript for persistence in `run_turn_timings`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunTurnTimingRecord {
    /// Empty string for the parent transcript; stable relative scope for a
    /// subagent transcript so distinct transcripts never collide on turn id.
    #[builder(default)]
    pub transcript_scope: String,
    pub turn_id: String,
    pub provider: TurnTimingProvider,
    pub parent_turn_id: Option<String>,
    #[builder(default)]
    pub is_nested: bool,
    pub status: TurnTimingStatus,
    pub duration_ms: Option<i64>,
    pub duration_source: TurnDurationSource,
    /// Genuine provider-emitted start timestamp (Unix epoch ms); never invented.
    pub start_wall_unix_ms: Option<i64>,
    /// Genuine provider-emitted end timestamp (Unix epoch ms); never invented.
    pub end_wall_unix_ms: Option<i64>,
}

impl RunTurnTimingRecord {
    pub fn validate(&self) -> Result<()> {
        if self.turn_id.trim().is_empty() {
            bail!("turn timing record requires a non-empty turn_id");
        }
        if let Some(duration) = self.duration_ms
            && duration < 0
        {
            bail!("turn timing duration_ms must be non-negative, got {duration}");
        }
        match self.status {
            TurnTimingStatus::ClosedMeasured => {
                if self.duration_ms.is_none() {
                    bail!("closed_measured turn {} must carry duration_ms", self.turn_id);
                }
                if self.duration_source == TurnDurationSource::None {
                    bail!(
                        "closed_measured turn {} must name native or boundary_fallback duration_source",
                        self.turn_id
                    );
                }
            }
            TurnTimingStatus::Open | TurnTimingStatus::ClosedUntimed => {
                if self.duration_ms.is_some() {
                    bail!(
                        "{} turn {} must not carry duration_ms",
                        self.status.as_str(),
                        self.turn_id
                    );
                }
            }
        }
        Ok(())
    }
}

/// One persisted row from `run_turn_timings`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StoredRunTurnTiming {
    pub run_id: String,
    pub transcript_scope: String,
    pub turn_id: String,
    pub provider: TurnTimingProvider,
    pub parent_turn_id: Option<String>,
    pub is_nested: bool,
    pub status: TurnTimingStatus,
    pub duration_ms: Option<i64>,
    pub duration_source: TurnDurationSource,
    pub start_wall_unix_ms: Option<i64>,
    pub end_wall_unix_ms: Option<i64>,
    pub recorded_at: String,
}

/// Run-level capture metadata from `run_turn_timing_captures`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTurnTimingCapture {
    pub run_id: String,
    pub subagents_incomplete: bool,
    pub recorded_at: String,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Unix epoch seconds when turn-timing storage was installed, or `None` if absent.
    pub fn turn_timing_since(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        read_metadata_epoch(&conn, TURN_TIMING_SINCE_METADATA_KEY)
    }

    /// Persist a batch of captured turn-timing records for `execution_id`'s
    /// hook-target run row in one immediate write transaction.
    ///
    /// Identity is `(run_id, transcript_scope, turn_id)`: replays overwrite in
    /// place without duplicating turn identities. When `full_replacement` is
    /// `true` (initial capture after restart/forget or transcript truncation),
    /// prior rows for that run are cleared first so stale turns cannot survive.
    pub fn sync_run_turn_timings(
        &self,
        execution_id: &str,
        records: &[RunTurnTimingRecord],
        subagents_incomplete: bool,
        full_replacement: bool,
    ) -> Result<bool> {
        for record in records {
            record.validate()?;
        }
        if records.is_empty() && !subagents_incomplete && !full_replacement {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            return Ok(false);
        };
        let deleted_turns = if full_replacement {
            tx.execute("DELETE FROM run_turn_timings WHERE run_id = ?1", [&run_id])?
        } else {
            0
        };
        if records.is_empty() && !subagents_incomplete {
            let deleted_capture = if full_replacement {
                tx.execute("DELETE FROM run_turn_timing_captures WHERE run_id = ?1", [&run_id])?
            } else {
                0
            };
            tx.commit()?;
            return Ok(deleted_turns > 0 || deleted_capture > 0);
        }
        let now = now_string();
        tx.execute(
            "INSERT INTO run_turn_timing_captures (run_id, subagents_incomplete, recorded_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (run_id) DO UPDATE SET
                 subagents_incomplete = excluded.subagents_incomplete,
                 recorded_at = excluded.recorded_at",
            params![run_id, i64::from(subagents_incomplete), now],
        )?;
        if !records.is_empty() {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO run_turn_timings (
                     run_id, transcript_scope, turn_id, provider, parent_turn_id, is_nested,
                     status, duration_ms, duration_source, start_wall_unix_ms, end_wall_unix_ms,
                     recorded_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT (run_id, transcript_scope, turn_id) DO UPDATE SET
                     provider = excluded.provider,
                     parent_turn_id = excluded.parent_turn_id,
                     is_nested = excluded.is_nested,
                     status = excluded.status,
                     duration_ms = excluded.duration_ms,
                     duration_source = excluded.duration_source,
                     start_wall_unix_ms = excluded.start_wall_unix_ms,
                     end_wall_unix_ms = excluded.end_wall_unix_ms,
                     recorded_at = excluded.recorded_at",
            )?;
            for record in records {
                upsert.execute(params![
                    run_id,
                    record.transcript_scope,
                    record.turn_id,
                    record.provider.as_str(),
                    record.parent_turn_id,
                    i64::from(record.is_nested),
                    record.status.as_str(),
                    record.duration_ms,
                    record.duration_source.as_str(),
                    record.start_wall_unix_ms,
                    record.end_wall_unix_ms,
                    now,
                ])?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Every stored turn-timing row for `run_id`, ordered by scope and turn id.
    pub fn run_turn_timings(&self, run_id: &str) -> Result<Vec<StoredRunTurnTiming>> {
        let conn = self.connect()?;
        stored_turns_for_run(&conn, run_id)
    }

    /// Capture metadata row for `run_id`, or `None` if turn-timing capture never ran.
    pub fn run_turn_timing_capture(&self, run_id: &str) -> Result<Option<RunTurnTimingCapture>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT run_id, subagents_incomplete, recorded_at
             FROM run_turn_timing_captures
             WHERE run_id = ?1",
            [run_id],
            |row| {
                Ok(RunTurnTimingCapture {
                    run_id: row.get(0)?,
                    subagents_incomplete: row.get::<_, i64>(1)? != 0,
                    recorded_at: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }
}

fn stored_turns_for_run(conn: &Connection, run_id: &str) -> Result<Vec<StoredRunTurnTiming>> {
    let mut stmt = conn.prepare_cached(
        "SELECT run_id, transcript_scope, turn_id, provider, parent_turn_id, is_nested,
                status, duration_ms, duration_source, start_wall_unix_ms, end_wall_unix_ms,
                recorded_at
         FROM run_turn_timings
         WHERE run_id = ?1
         ORDER BY transcript_scope, turn_id",
    )?;
    let rows = stmt.query_map([run_id], map_stored_turn_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn map_stored_turn_row(row: &Row<'_>) -> rusqlite::Result<StoredRunTurnTiming> {
    let provider_raw: String = row.get(3)?;
    let status_raw: String = row.get(6)?;
    let source_raw: String = row.get(8)?;
    let provider = TurnTimingProvider::parse(&provider_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, err.into_boxed_dyn_error())
    })?;
    let status = TurnTimingStatus::parse(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, err.into_boxed_dyn_error())
    })?;
    let duration_source = TurnDurationSource::parse(&source_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, err.into_boxed_dyn_error())
    })?;
    Ok(StoredRunTurnTiming {
        run_id: row.get(0)?,
        transcript_scope: row.get(1)?,
        turn_id: row.get(2)?,
        provider,
        parent_turn_id: row.get(4)?,
        is_nested: row.get::<_, i64>(5)? != 0,
        status,
        duration_ms: row.get(7)?,
        duration_source,
        start_wall_unix_ms: row.get(9)?,
        end_wall_unix_ms: row.get(10)?,
        recorded_at: row.get(11)?,
    })
}

pub(crate) struct RunActiveTimingTarget<'a> {
    pub run_id: &'a str,
    pub host_id: &'a str,
    pub recorded_agent_active_ms: Option<i64>,
}

/// Batch-project stored turn boundaries against `host_suspension_brackets` in
/// the caller's database snapshot.
///
/// Only runs that have a `run_turn_timing_captures` row appear in the returned
/// map; legacy runs predating turn-boundary capture stay absent so callers keep
/// their completeness unproven (`None`) rather than inventing coverage.
pub(crate) fn project_run_active_timings(
    conn: &Connection,
    targets: &[RunActiveTimingTarget<'_>],
    host_timing_since: Option<i64>,
) -> Result<HashMap<String, RunActiveTiming>> {
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let mut run_ids: Vec<&str> = targets.iter().map(|t| t.run_id).collect();
    run_ids.sort_unstable();
    run_ids.dedup();

    let mut captures: HashMap<String, bool> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT run_id, subagents_incomplete
             FROM run_turn_timing_captures
             WHERE run_id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map([query_ensure::id_array(&run_ids)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })?;
        for row in rows {
            let (run_id, subagents_incomplete) = row?;
            captures.insert(run_id, subagents_incomplete);
        }
    }
    if captures.is_empty() {
        return Ok(HashMap::new());
    }

    let captured_ids: Vec<&str> = captures.keys().map(String::as_str).collect();
    let mut turns_by_run: HashMap<String, Vec<StoredRunTurnTiming>> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT run_id, transcript_scope, turn_id, provider, parent_turn_id, is_nested,
                    status, duration_ms, duration_source, start_wall_unix_ms, end_wall_unix_ms,
                    recorded_at
             FROM run_turn_timings
             WHERE run_id IN (SELECT value FROM json_each(?1))
             ORDER BY run_id, transcript_scope, turn_id",
        )?;
        let rows = stmt.query_map([query_ensure::id_array(&captured_ids)], map_stored_turn_row)?;
        for row in rows {
            let turn = row?;
            turns_by_run.entry(turn.run_id.clone()).or_default().push(turn);
        }
    }

    let target_by_run: HashMap<&str, &RunActiveTimingTarget<'_>> = targets.iter().map(|t| (t.run_id, t)).collect();

    // Collect min/max wall windows per host over all bounded measured turns.
    let mut host_spans: BTreeMap<&str, (i64, i64, usize)> = BTreeMap::new();
    for (run_id, turns) in &turns_by_run {
        let Some(target) = target_by_run.get(run_id.as_str()) else {
            continue;
        };
        for turn in turns {
            if turn.status != TurnTimingStatus::ClosedMeasured {
                continue;
            }
            if let (Some(start), Some(end)) = (turn.start_wall_unix_ms, turn.end_wall_unix_ms)
                && start >= 0
                && end >= start
            {
                host_spans
                    .entry(target.host_id)
                    .and_modify(|(min_start, max_end, count)| {
                        *min_start = (*min_start).min(start);
                        *max_end = (*max_end).max(end);
                        *count += 1;
                    })
                    .or_insert((start, end, 1));
            }
        }
    }

    let mut brackets_by_host: HashMap<&str, IndexedWindows<StoredHostTimingBracket>> = HashMap::new();
    for (host, (min_start, max_end, count)) in host_spans {
        let limit = (count == 1).then_some(HOST_TIMING_WINDOW_QUERY_MAX);
        let brackets = query_host_suspension_brackets(conn, host, min_start, max_end, limit)?;
        brackets_by_host.insert(
            host,
            IndexedWindows::new(brackets, |b| (b.start_wall_unix_ms, b.end_wall_unix_ms)),
        );
    }

    let cap = HOST_TIMING_WINDOW_QUERY_MAX as usize;
    let mut out = HashMap::with_capacity(captures.len());
    for (run_id, subagents_incomplete) in captures {
        let Some(target) = target_by_run.get(run_id.as_str()) else {
            continue;
        };
        let turns = turns_by_run.get(&run_id).map(Vec::as_slice).unwrap_or(&[]);
        let host_brackets = brackets_by_host.get(target.host_id);
        out.insert(
            run_id,
            project_one_run(
                target.host_id,
                target.recorded_agent_active_ms,
                subagents_incomplete,
                turns,
                host_brackets,
                host_timing_since,
                cap,
            ),
        );
    }
    Ok(out)
}

enum TurnOverlapOutcome {
    Clean,
    Confirmed {
        min_ms: u64,
        max_ms: u64,
    },
    Unknown {
        reason: ActiveTimingUnknownReason,
        max_ms: Option<u64>,
    },
}

fn project_one_run(
    host_id: &str,
    recorded_agent_active_ms: Option<i64>,
    subagents_incomplete: bool,
    turns: &[StoredRunTurnTiming],
    host_brackets: Option<&IndexedWindows<StoredHostTimingBracket>>,
    host_timing_since: Option<i64>,
    cap: usize,
) -> RunActiveTiming {
    let mut turns_measured = 0_u32;
    let mut turns_sleep_clean = 0_u32;
    let mut turns_sleep_overlap_confirmed = 0_u32;
    let mut turns_sleep_overlap_unknown = 0_u32;
    let mut turns_absent_bounds = 0_u32;
    let mut turns_partial_sleep_bracket = 0_u32;
    let mut turns_incomplete = 0_u32;
    let mut turns_nested = 0_u32;
    let mut measured_sum = 0_i64;
    let mut unknown_reasons: BTreeSet<ActiveTimingUnknownReason> = BTreeSet::new();
    let mut bounded_valid_bounds = false;
    let mut suspended_min_total = 0_u64;
    let mut suspended_max_total = 0_u64;
    let mut bounds_invalidated = false;

    for turn in turns {
        if turn.is_nested {
            turns_nested = turns_nested.saturating_add(1);
        }
        if turn.status != TurnTimingStatus::ClosedMeasured {
            turns_incomplete = turns_incomplete.saturating_add(1);
            continue;
        }
        let Some(dur) = turn.duration_ms else {
            turns_incomplete = turns_incomplete.saturating_add(1);
            continue;
        };
        turns_measured = turns_measured.saturating_add(1);
        measured_sum = measured_sum.saturating_add(dur);

        let (Some(start), Some(end)) = (turn.start_wall_unix_ms, turn.end_wall_unix_ms) else {
            turns_sleep_overlap_unknown = turns_sleep_overlap_unknown.saturating_add(1);
            turns_absent_bounds = turns_absent_bounds.saturating_add(1);
            unknown_reasons.insert(ActiveTimingUnknownReason::AbsentBounds);
            bounds_invalidated = true;
            continue;
        };
        if start < 0 || end < 0 || end < start {
            turns_sleep_overlap_unknown = turns_sleep_overlap_unknown.saturating_add(1);
            unknown_reasons.insert(ActiveTimingUnknownReason::InvalidBounds);
            bounds_invalidated = true;
            continue;
        }
        let overlapping = host_brackets
            .map(|indexed| indexed.overlapping(start, end, cap))
            .unwrap_or_default();
        match evaluate_turn_sleep_overlap(host_id, start, end, dur, host_timing_since, &overlapping) {
            TurnOverlapOutcome::Clean => {
                turns_sleep_clean = turns_sleep_clean.saturating_add(1);
                bounded_valid_bounds = true;
            }
            TurnOverlapOutcome::Confirmed { min_ms, max_ms } => {
                turns_sleep_overlap_confirmed = turns_sleep_overlap_confirmed.saturating_add(1);
                bounded_valid_bounds = true;
                suspended_min_total = suspended_min_total.saturating_add(min_ms);
                suspended_max_total = suspended_max_total.saturating_add(max_ms);
            }
            TurnOverlapOutcome::Unknown { reason, max_ms } => {
                turns_sleep_overlap_unknown = turns_sleep_overlap_unknown.saturating_add(1);
                if reason == ActiveTimingUnknownReason::PartialSleepBracket {
                    turns_partial_sleep_bracket = turns_partial_sleep_bracket.saturating_add(1);
                }
                unknown_reasons.insert(reason);
                match max_ms {
                    Some(max_ms) => {
                        bounded_valid_bounds = true;
                        suspended_max_total = suspended_max_total.saturating_add(max_ms);
                    }
                    None => bounds_invalidated = true,
                }
            }
        }
    }

    let sum_matches = match recorded_agent_active_ms {
        Some(recorded) => turns_measured > 0 && measured_sum == recorded,
        None => turns_measured == 0,
    };
    if !sum_matches {
        unknown_reasons.insert(ActiveTimingUnknownReason::SumMismatch);
        bounds_invalidated = true;
    }

    let complete = turns_measured > 0 && turns_incomplete == 0 && !subagents_incomplete && sum_matches;
    let sleep_overlap = if turns_sleep_overlap_confirmed > 0 {
        ActiveSleepOverlap::Confirmed
    } else if turns_measured > 0 && turns_sleep_overlap_unknown == 0 && sum_matches && !subagents_incomplete {
        ActiveSleepOverlap::Clean
    } else {
        ActiveSleepOverlap::Unknown
    };

    let (turn_suspended_min_ms, turn_suspended_max_ms) = if bounded_valid_bounds && !bounds_invalidated {
        (Some(suspended_min_total), Some(suspended_max_total))
    } else {
        (None, None)
    };

    RunActiveTiming::builder()
        .complete(complete)
        .sleep_overlap(sleep_overlap)
        .subagents_incomplete(subagents_incomplete)
        .turns_absent_bounds(turns_absent_bounds)
        .turns_incomplete(turns_incomplete)
        .turns_measured(turns_measured)
        .turns_nested(turns_nested)
        .turns_partial_sleep_bracket(turns_partial_sleep_bracket)
        .turns_sleep_clean(turns_sleep_clean)
        .turns_sleep_overlap_confirmed(turns_sleep_overlap_confirmed)
        .turns_sleep_overlap_unknown(turns_sleep_overlap_unknown)
        .unknown_reasons(unknown_reasons.into_iter().collect())
        .maybe_turn_suspended_min_ms(turn_suspended_min_ms)
        .maybe_turn_suspended_max_ms(turn_suspended_max_ms)
        .build()
}

fn evaluate_turn_sleep_overlap(
    host_id: &str,
    start: i64,
    end: i64,
    duration_ms: i64,
    host_timing_since: Option<i64>,
    stored: &[&StoredHostTimingBracket],
) -> TurnOverlapOutcome {
    if stored.len() >= HOST_TIMING_WINDOW_QUERY_MAX as usize {
        return TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::QueryLimit,
            max_ms: None,
        };
    }
    let span = end.saturating_sub(start) as u64;
    let measured: Vec<_> = stored.iter().filter_map(|b| b.measured.clone()).collect();
    let sleep = bounded_suspension_overlap(host_id, start, end, &measured, TURN_OVERLAP_RESOLUTION_MS);
    let discontinuity = sleep.coverage == OverlapCoverage::Discontinuity
        || stored.iter().any(|b| {
            b.discontinuity.is_some()
                && touches(
                    start,
                    end,
                    b.start_wall_unix_ms.min(b.end_wall_unix_ms),
                    b.start_wall_unix_ms.max(b.end_wall_unix_ms),
                )
        });
    if discontinuity {
        return TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::Discontinuity,
            max_ms: None,
        };
    }
    if sleep.sleep_overlap == SleepOverlapTruth::Confirmed {
        let min_ms = sleep.suspended_min_ms.min(span);
        let max_ms = sleep.suspended_max_ms.saturating_add(sleep.uncovered_ms).min(span);
        return TurnOverlapOutcome::Confirmed { min_ms, max_ms };
    }
    if host_timing_since.is_none_or(|since| start < since.saturating_mul(1000)) {
        return TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::BeforeCoverage,
            max_ms: Some(sleep.suspended_max_ms.saturating_add(sleep.uncovered_ms).min(span)),
        };
    }
    match sleep.coverage {
        OverlapCoverage::Uncovered | OverlapCoverage::Unsupported => TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::Uncovered,
            max_ms: Some(span),
        },
        OverlapCoverage::Partial => TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::PartialCoverage,
            max_ms: Some(sleep.suspended_max_ms.saturating_add(sleep.uncovered_ms).min(span)),
        },
        OverlapCoverage::Discontinuity => TurnOverlapOutcome::Unknown {
            reason: ActiveTimingUnknownReason::Discontinuity,
            max_ms: None,
        },
        OverlapCoverage::Full => {
            if start == end {
                let covering_bracket_has_sleep = measured.iter().any(|b| {
                    b.identity.host_id == host_id
                        && start >= b.start_wall_unix_ms.min(b.end_wall_unix_ms)
                        && start <= b.start_wall_unix_ms.max(b.end_wall_unix_ms)
                        && u128::from(b.suspended_max_ns) >= CLEAN_READ_JITTER_CEILING_NS
                });
                if duration_ms == 0 || !covering_bracket_has_sleep {
                    TurnOverlapOutcome::Clean
                } else {
                    TurnOverlapOutcome::Unknown {
                        reason: ActiveTimingUnknownReason::PartialSleepBracket,
                        max_ms: None,
                    }
                }
            } else {
                let mut total_max_ns: u128 = 0;
                for b in measured.iter().filter(|b| b.identity.host_id == host_id) {
                    let b_lo = b.start_wall_unix_ms.min(b.end_wall_unix_ms);
                    let b_hi = b.start_wall_unix_ms.max(b.end_wall_unix_ms);
                    if b_hi <= start || b_lo >= end {
                        continue;
                    }
                    let ov_start = b.start_wall_unix_ms.max(start);
                    let ov_end = b.end_wall_unix_ms.min(end);
                    if ov_end <= ov_start {
                        continue;
                    }
                    let l_in_ms = (ov_end - ov_start) as u128;
                    let cap_ns = l_in_ms
                        .saturating_add(u128::from(b.epoch_skew_abs_ms()))
                        .saturating_mul(1_000_000);
                    total_max_ns = total_max_ns.saturating_add(u128::from(b.suspended_max_ns).min(cap_ns));
                }
                if total_max_ns < CLEAN_READ_JITTER_CEILING_NS {
                    TurnOverlapOutcome::Clean
                } else {
                    TurnOverlapOutcome::Unknown {
                        reason: ActiveTimingUnknownReason::PartialSleepBracket,
                        max_ms: Some(sleep.suspended_max_ms.min(span)),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "turn_timing_tests.rs"]
mod tests;
