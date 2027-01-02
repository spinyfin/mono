//! Read-side companion to [`boss_dispatch_events`].
//!
//! The dispatch pipeline emits JSONL events into
//! `<state-root>/dispatch-events/current.jsonl` and per-execution
//! mirrors at `<state-root>/executions/<id>/dispatch.jsonl`. The
//! engine itself never reads those back — the writer is fire-and-
//! forget. This crate is the read path that `bossctl dispatch tail`
//! / `diagnose` / `ghost-active` go through. It is deliberately
//! file-scan-only: it does NOT touch the engine RPC, so it works
//! when the engine is wedged.
//!
//! All readers here are synchronous: the JSONL files are append-only
//! and small enough to scan in one pass per call. Each `read_current` /
//! `read_execution` returns a [`StreamRead`] — the events in the order
//! they were appended, **plus** a structured [`DamagedLine`] for every
//! line that was not exactly one record.
//!
//! That pairing is load-bearing, not tidiness. These readers used to
//! drop an unparseable line with a `warning:` on stderr and return
//! events alone, which made every timeline they produced of unknown
//! completeness while looking complete — and `bossctl dispatch
//! diagnose`, whose primary evidence is the *absence* of an event,
//! reads through here. Most such lines are also recoverable rather
//! than lost (see [`integrity`] for the writer defect that produced
//! them and why); they are now recovered. A caller that genuinely
//! needs events only says so explicitly via
//! [`StreamRead::into_events_ignoring_damage`].
//!
//! ## Two read paths, one definition of "stalled"
//!
//! The functions above are *pull*, one-shot, and unbounded: fine for a CLI
//! invocation, ruinous for a sweep that runs every 15 seconds forever. The
//! engine's stall detectors used to use them that way and ended up rescanning
//! all ~103 MB of dispatch history, spread over 16k per-execution mirrors,
//! twice a minute — see [`index`] for the profile and the fix. Those sweeps
//! now go through [`TimelineIndex`], which tails only what was appended since
//! the previous pass.
//!
//! Both paths reduce a timeline to the same [`TimelineState`] before deciding
//! anything, so "stalled" has exactly one definition no matter which one you
//! came in through; [`pending_stalls`] and [`persistently_stalled`] remain
//! available as the file-scan-only equivalents and are asserted to agree.

mod index;
pub mod integrity;
mod timeline;

use boss_engine_callback_loops::{Callback, FixedTimer, TaskScope, spawn_fixed};
use boss_engine_callback_registry::CallbackOutcome;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;

use boss_dispatch_events::{DispatchEvent, DispatchEventSink, Outcome as DispatchOutcome, Stage};

pub use index::{RefreshStats, SharedTimelineIndex, TimelineIndex};
pub use integrity::{DamageShape, DamagedLine, StreamRead};
pub use timeline::{LastRealEvent, StageThresholds, StalledStage, TimelineState, is_terminal_event};

/// Default Boss state root used by the file-scan readers when the
/// caller didn't override it. Mirrors the writer's default (see
/// [`boss_dispatch_events::JsonlFileSink`] callers in `boss_engine`'s `app.rs`).
/// Delegates to `boss-log-files` so the `~/Library/Application Support/Boss`
/// location is defined once and shared with the log-path resolvers.
pub fn default_state_root() -> Option<PathBuf> {
    boss_log_files::default_state_root()
}

/// Path to the flat dispatch-event stream under `root`.
pub fn current_path(root: &Path) -> PathBuf {
    root.join("dispatch-events").join("current.jsonl")
}

/// Path to the per-execution mirror under `root`.
pub fn execution_path(root: &Path, execution_id: &str) -> PathBuf {
    root.join("executions").join(execution_id).join("dispatch.jsonl")
}

/// Read every event in the flat dispatch-event stream, in chronological
/// order: any rotated `current.jsonl.<unix_seconds>` segments oldest-first,
/// followed by the live `current.jsonl`. A missing file (rotated or live) is
/// treated as "no events" so callers can run against a state root that
/// hasn't been populated yet, or that has rotated segments only.
///
/// The returned [`StreamRead`] carries every unreadable line alongside the
/// events; see the module docs for why that is not optional.
pub fn read_current(root: &Path) -> Result<StreamRead> {
    let mut out = StreamRead::default();
    for path in boss_log_files::segments_with_live(&current_path(root)) {
        out.absorb(read_jsonl(&path)?);
    }
    Ok(out)
}

/// Read every event in the per-execution mirror for `execution_id`.
/// Missing file is treated as "no events".
pub fn read_execution(root: &Path, execution_id: &str) -> Result<StreamRead> {
    read_jsonl(&execution_path(root, execution_id))
}

fn read_jsonl(path: &Path) -> Result<StreamRead> {
    match fs::File::open(path) {
        Ok(file) => parse_lines(path, BufReader::new(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StreamRead::default()),
        Err(err) => Err(err).with_context(|| format!("opening {}", path.display())),
    }
}

/// Parse one dispatch-JSONL file, recovering what a damaged line still holds
/// and recording what it does not.
///
/// A line that is exactly one record is the fast path and costs one
/// `from_str`. Anything else goes through [`integrity::salvage_damaged_line`]
/// and is reported — including the fully-recoverable concatenated case, so
/// "this file interleaved" never reaches a caller as silence.
fn parse_lines<R: BufRead>(path: &Path, reader: R) -> Result<StreamRead> {
    let mut events: Vec<DispatchEvent> = Vec::new();
    // Salvage results are recorded with the event index they were seen at, then
    // resolved into time-bracketed `DamagedLine`s once the whole file is read —
    // the record *after* the damage does not exist yet at the point the damage
    // is found.
    let mut pending: Vec<(u64, usize, usize, integrity::Salvage)> = Vec::new();

    for (idx, line) in reader.lines().enumerate() {
        let line_number = idx as u64 + 1;
        let line = line.with_context(|| format!("reading line {line_number} from {}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<DispatchEvent>(trimmed) {
            Ok(event) => events.push(event),
            Err(_) => {
                let events_before = events.len();
                let salvage = integrity::salvage_damaged_line(trimmed, events.last().map(|e| e.ts_epoch_ms));
                events.extend(salvage.records.iter().cloned());
                pending.push((line_number, trimmed.len(), events_before, salvage));
            }
        }
    }

    let damage = pending
        .into_iter()
        .map(|(line_number, byte_len, events_before, salvage)| {
            integrity::damaged_line(path, line_number, byte_len, &salvage, &events, events_before)
        })
        .collect();
    Ok(StreamRead { events, damage })
}

/// One entry in the `ghost-active` listing: an execution whose
/// dispatch timeline started but whose last *real* event
/// ([`TimelineState::live_summary`] — i.e. ignoring `stage_stalled`
/// observation records) never reached a terminal stage
/// (`pane_spawned ok`, any `error` outcome, or a post-dispatch
/// observation such as `tmux_adopt` / `execution_finalized` — see
/// [`is_terminal_event`]).
///
/// Surfaced by [`ghost_active`] for inspection through `bossctl
/// dispatch ghost-active`. Detection here is event-shape only: we
/// don't need DB access to spot a timeline that just stops. Callers
/// that can open the work DB (bossctl does) additionally drop
/// entries whose bound work item is already closed — that clause
/// lives at the CLI layer so this crate stays file-scan-only.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GhostActiveEntry {
    pub execution_id: String,
    pub work_item_id: Option<String>,
    pub last_stage: String,
    pub last_outcome: String,
    pub last_ts_epoch_ms: u128,
    /// Milliseconds elapsed since the last event for this execution
    /// at the time `ghost_active` was called.
    pub elapsed_since_last_ms: u128,
    /// True when [`detect_stalled_stage`] flagged the timeline as
    /// stalled past `stalled_threshold_ms`.
    pub stalled: bool,
}

/// A `ghost-active` listing plus the integrity of the mirrors it was derived
/// from.
///
/// "This timeline never reached a terminal stage" is an absence claim, so the
/// listing is only as trustworthy as the files behind it: an unreadable record
/// in a mirror could be the very terminal event whose absence put an execution
/// on this list. Callers must surface `damage` rather than print the entries
/// as settled fact.
#[derive(Debug, Clone, Default)]
pub struct GhostActiveReport {
    pub entries: Vec<GhostActiveEntry>,
    pub damage: Vec<DamagedLine>,
}

/// Return every per-execution timeline that hasn't reached a
/// terminal stage. `now_ms` is the wall-clock anchor used for
/// `elapsed_since_last_ms`; `stalled_threshold_ms` flips the
/// per-entry `stalled` field once the gap since the last event
/// exceeds it.
///
/// Scans `<root>/executions/<id>/dispatch.jsonl` for every
/// execution_id directory. The `current.jsonl` could be used too,
/// but the per-execution mirrors are cheaper to bucket and survive
/// rotation of the flat stream (if we ever add that).
pub fn ghost_active(root: &Path, now_ms: u128, stalled_threshold_ms: u128) -> Result<GhostActiveReport> {
    let mut damage = Vec::new();
    let mut entries = for_each_timeline(root, &mut damage, |execution_id, events| {
        // Fold through `TimelineState` rather than reading `events.last()`
        // directly: a `stage_stalled` record is an *observation*, not a step
        // in the timeline, and can land after a genuine terminal event (e.g.
        // a stray stall check racing a `pane_spawned ok`). Reading the raw
        // last line would then see that non-terminal `stage_stalled` record
        // and keep the execution on this list forever, even though it
        // reached a terminal stage and — per this crate's single definition
        // of "stalled" (see the module docs) — is not live. `live_summary`
        // is exactly the reduction that skips those flags.
        let state = TimelineState::from_events(events)?;
        let last = state.live_summary()?;
        let elapsed = now_ms.saturating_sub(last.ts_epoch_ms);
        Some(GhostActiveEntry {
            execution_id: execution_id.to_owned(),
            work_item_id: last.work_item_id.clone(),
            last_stage: last.stage.clone(),
            last_outcome: last.outcome.clone(),
            last_ts_epoch_ms: last.ts_epoch_ms,
            elapsed_since_last_ms: elapsed,
            stalled: elapsed >= stalled_threshold_ms,
        })
    })?;
    entries.sort_by_key(|e| std::cmp::Reverse(e.elapsed_since_last_ms));
    Ok(GhostActiveReport { entries, damage })
}

/// Walk every per-execution mirror under `root` and collect whatever `visit`
/// returns for each timeline. Directories with no `dispatch.jsonl` (and
/// non-directory entries) are skipped. Any unreadable line encountered on the
/// walk is appended to `damage` — a sweep that reduces timelines to absence
/// claims must be able to say which mirrors it could not read in full.
///
/// Shared by all three file-scan sweeps so the walk, the missing-file
/// handling, and the id-from-directory-name rule are defined once. Note that
/// this is O(every execution ever dispatched) by construction — that is
/// exactly why the engine's periodic detectors no longer come through here;
/// see [`TimelineIndex`].
fn for_each_timeline<T>(
    root: &Path,
    damage: &mut Vec<DamagedLine>,
    mut visit: impl FnMut(&str, &[DispatchEvent]) -> Option<T>,
) -> Result<Vec<T>> {
    let executions_dir = root.join("executions");
    let read_dir = match fs::read_dir(&executions_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("opening {}", executions_dir.display()));
        }
    };

    let mut out = Vec::new();
    for dirent in read_dir {
        let dirent = dirent.with_context(|| format!("reading {}", executions_dir.display()))?;
        let path = dirent.path();
        if !path.is_dir() {
            continue;
        }
        let Some(execution_id) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let dispatch_path = path.join("dispatch.jsonl");
        if !dispatch_path.exists() {
            continue;
        }
        let read = read_jsonl(&dispatch_path)?;
        damage.extend(read.damage);
        if let Some(item) = visit(execution_id, &read.events) {
            out.push(item);
        }
    }
    Ok(out)
}

/// Per-execution duration breakdown: time spent in each stage,
/// computed as `next_event.ts - this_event.ts`. The last stage's
/// duration is `now - last.ts` **only** when the last event is
/// non-terminal (see [`is_terminal_event`]); for terminal timelines
/// the final entry is `0` so the report doesn't grow forever after
/// dispatch has finished.
///
/// Used by `bossctl dispatch diagnose <id>` to render the timeline
/// without re-doing the math in main.
pub fn stage_durations_ms(events: &[DispatchEvent], now_ms: u128) -> Vec<u128> {
    let mut out = Vec::with_capacity(events.len());
    for i in 0..events.len() {
        let cur = events[i].ts_epoch_ms;
        let next = match events.get(i + 1) {
            Some(next_event) => next_event.ts_epoch_ms,
            None => {
                if is_terminal_event(&events[i]) {
                    cur
                } else {
                    now_ms
                }
            }
        };
        out.push(next.saturating_sub(cur));
    }
    out
}

/// Roll-up of (stage, outcome) → count over a slice of events.
/// `BTreeMap` so callers get stable ordering when they iterate.
pub fn count_by_stage_outcome(events: &[DispatchEvent]) -> BTreeMap<(String, String), usize> {
    let mut out = BTreeMap::new();
    for event in events {
        *out.entry((event.stage.clone(), event.outcome.clone())).or_insert(0) += 1;
    }
    out
}

/// One execution that made it off the ready queue onto a worker slot:
/// the time from its first `request_recorded` event (dispatch became
/// ready) to the `worker_claimed`/`ok` event (a slot was actually
/// claimed). `reason` is the `details.reason` of the last
/// `worker_claimed`/`skipped` event seen before the claim — i.e. the
/// defer reason that was finally cleared — or `"none"` when the
/// execution claimed a slot on its first attempt.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ResolvedWait {
    pub execution_id: String,
    pub work_item_id: Option<String>,
    pub ready_ts_epoch_ms: u128,
    pub dispatched_ts_epoch_ms: u128,
    pub wait_ms: u128,
    pub reason: String,
}

/// One execution that is `ready` right now but hasn't claimed a slot
/// yet (and hasn't hit a terminal error) — a currently-blocked item
/// for `bossctl dispatch stats`'s "top blocked" listing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BlockedNow {
    pub execution_id: String,
    pub work_item_id: Option<String>,
    pub ready_ts_epoch_ms: u128,
    pub wait_so_far_ms: u128,
    pub reason: String,
    /// Dispatch pool this execution targets (`"main"` / `"automation"` /
    /// `"review"`), read from a `request_recorded` event's
    /// `details.pool`. `"unknown"` when no `request_recorded` event has
    /// fired yet — i.e. exactly the never-picked-up class this report
    /// used to drop entirely (see [`compute_wait_stats`]). Feeds
    /// `bossctl dispatch stats`'s per-pool queue summary.
    pub pool: String,
    /// Execution kind recorded when dispatch first picked up this row. This
    /// lets `bossctl dispatch stats` distinguish queued answer agents from
    /// the broader `other_work` dispatch class.
    pub execution_kind: String,
    /// `true` when the drain flagged this row's work item as being at the
    /// human-only `critical` priority (`details.critical` on its
    /// `request_recorded` or `worker_claimed`/`skipped` events). Such a
    /// row is exempt from the interactive concurrency cap and an operator
    /// pause, so a critical row that is still blocked here is waiting on
    /// pool capacity itself, not on the ordinary gates.
    #[builder(default)]
    pub critical: bool,
}

/// count / p50 / p95 / max dispatch wait, bucketed by the defer
/// reason that finally cleared (see [`ResolvedWait::reason`]).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReasonWaitStats {
    pub reason: String,
    pub count: usize,
    pub p50_ms: u128,
    pub p95_ms: u128,
    pub max_ms: u128,
}

/// Full report for `bossctl dispatch stats`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
pub struct DispatchWaitReport {
    pub by_reason: Vec<ReasonWaitStats>,
    /// Currently-blocked executions, longest-waiting first.
    pub blocked_now: Vec<BlockedNow>,
}

/// Reason string used for a [`BlockedNow`] entry that is ready but
/// hasn't been through a single defer/claim attempt yet (the drain
/// loop hasn't reached it since it became ready).
const PENDING_FIRST_ATTEMPT: &str = "pending_first_attempt";

/// Reason string used for a [`ResolvedWait`] entry that claimed a
/// slot on its very first attempt (no `worker_claimed`/`skipped`
/// event preceded the claim).
const NO_DEFERRAL: &str = "none";

/// Compute dispatch-wait statistics over `events` (typically the full
/// `current.jsonl` stream from [`read_current`]). `now_ms` anchors the
/// "wait so far" for still-blocked executions. `since_ms`, when set,
/// drops any event older than it before grouping — the CLI's
/// `--since` filter.
///
/// This is read-only over the existing dispatch-events stream: it
/// derives wait time and defer reason from events the coordinator
/// already emits (`request_recorded`, `worker_claimed` ok/skipped);
/// it does not change dispatch behavior.
pub fn compute_wait_stats(events: &[DispatchEvent], now_ms: u128, since_ms: Option<u128>) -> DispatchWaitReport {
    let mut by_execution: BTreeMap<&str, Vec<&DispatchEvent>> = BTreeMap::new();
    for event in events {
        if since_ms.is_some_and(|since| event.ts_epoch_ms < since) {
            continue;
        }
        by_execution.entry(event.execution_id.as_str()).or_default().push(event);
    }

    let mut resolved: Vec<ResolvedWait> = Vec::new();
    let mut blocked: Vec<BlockedNow> = Vec::new();

    for (execution_id, evs) in &by_execution {
        // `request_recorded` marks the execution coming off the ready
        // queue for a dispatch attempt — the closest existing event to
        // "became ready to dispatch". Previously, a timeline with none
        // was dropped entirely — but that is exactly the worst-waiter
        // class (an execution stuck BEFORE its first dispatch attempt,
        // e.g. the `status_transition` -> `request_recorded` gap, as seen
        // in the 2026-07-15 post-pause backlog). Anchor on the
        // earliest event we DO have instead of skipping — `evs` is
        // non-empty (it only exists in `by_execution` because at least
        // one event referenced this execution_id) and preserves file
        // order, so `evs[0]` is the earliest surviving event.
        let (ready_ts, work_item_id) = match evs.iter().find(|e| e.stage == "request_recorded") {
            Some(ready) => (ready.ts_epoch_ms, ready.work_item_id.clone()),
            None => (evs[0].ts_epoch_ms, evs[0].work_item_id.clone()),
        };
        // A row held before it ever reaches `request_recorded` — e.g. by
        // the interactive concurrency cap, which skips it before that
        // point — still carries `details.pool` on its `worker_claimed`/
        // `skipped` event. Fall back to that before giving up on
        // `"unknown"`, so a cap-held row still rolls up under its real
        // pool in `summarize_queue_by_pool`.
        let pool = evs
            .iter()
            .find(|e| e.stage == "request_recorded")
            .and_then(|e| e.details.get("pool"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                evs.iter()
                    .rev()
                    .find(|e| e.stage == "worker_claimed" && e.outcome == "skipped")
                    .and_then(|e| e.details.get("pool"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("unknown")
            .to_owned();
        let execution_kind = evs
            .iter()
            .find(|e| e.stage == "request_recorded")
            .and_then(|e| e.details.get("execution_kind"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                evs.iter()
                    .rev()
                    .find_map(|e| e.details.get("execution_kind").and_then(|v| v.as_str()))
            })
            .unwrap_or("unknown")
            .to_owned();

        let critical = evs
            .iter()
            .rev()
            .find_map(|e| e.details.get("critical").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        let last_defer_reason_upto = |upto_ts: Option<u128>| -> String {
            evs.iter()
                .rev()
                .find(|e| {
                    e.stage == "worker_claimed" && e.outcome == "skipped" && upto_ts.is_none_or(|t| e.ts_epoch_ms <= t)
                })
                .and_then(|e| e.details.get("reason").and_then(|v| v.as_str()))
                .unwrap_or(NO_DEFERRAL)
                .to_owned()
        };

        match evs.iter().find(|e| e.stage == "worker_claimed" && e.outcome == "ok") {
            Some(claimed) => {
                resolved.push(ResolvedWait {
                    execution_id: (*execution_id).to_owned(),
                    work_item_id,
                    ready_ts_epoch_ms: ready_ts,
                    dispatched_ts_epoch_ms: claimed.ts_epoch_ms,
                    wait_ms: claimed.ts_epoch_ms.saturating_sub(ready_ts),
                    reason: last_defer_reason_upto(Some(claimed.ts_epoch_ms)),
                });
            }
            None if !evs.iter().any(|e| e.outcome == "error") => {
                let reason = last_defer_reason_upto(None);
                let reason = if reason == NO_DEFERRAL {
                    PENDING_FIRST_ATTEMPT.to_owned()
                } else {
                    reason
                };
                blocked.push(BlockedNow {
                    execution_id: (*execution_id).to_owned(),
                    work_item_id,
                    ready_ts_epoch_ms: ready_ts,
                    wait_so_far_ms: now_ms.saturating_sub(ready_ts),
                    reason,
                    pool,
                    execution_kind,
                    critical,
                });
            }
            // A terminal error before ever claiming a slot means dispatch
            // gave up rather than waited — excluded from wait stats.
            None => {}
        }
    }

    let mut grouped: BTreeMap<String, Vec<u128>> = BTreeMap::new();
    for r in &resolved {
        grouped.entry(r.reason.clone()).or_default().push(r.wait_ms);
    }
    let mut by_reason: Vec<ReasonWaitStats> = grouped
        .into_iter()
        .map(|(reason, mut durations)| {
            durations.sort_unstable();
            ReasonWaitStats {
                count: durations.len(),
                p50_ms: percentile_ms(&durations, 50.0),
                p95_ms: percentile_ms(&durations, 95.0),
                max_ms: durations.last().copied().unwrap_or(0),
                reason,
            }
        })
        .collect();
    by_reason.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));

    blocked.sort_by_key(|b| std::cmp::Reverse(b.wait_so_far_ms));

    DispatchWaitReport {
        by_reason,
        blocked_now: blocked,
    }
}

/// Per-pool rollup of the ready queue, for `bossctl dispatch stats`'s
/// consolidated summary line: how many executions are currently blocked
/// in each pool, and how long the oldest of them has been waiting.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PoolQueueSummary {
    pub pool: String,
    pub queued: usize,
    pub oldest_wait_ms: u128,
}

/// Per-execution-kind rollup of the currently-blocked queue. This is kept
/// alongside the per-pool view because a dispatch class can intentionally
/// group several operationally distinct kinds (notably `answer_agent`) into
/// the same `other_work` class.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExecutionKindQueueSummary {
    pub execution_kind: String,
    pub queued: usize,
    pub oldest_wait_ms: u128,
}

/// Roll [`DispatchWaitReport::blocked_now`] up by pool, sorted by `queued`
/// descending then pool name ascending. `pool` is `"unknown"` for entries
/// whose timeline has no `request_recorded` event yet — see
/// [`compute_wait_stats`].
pub fn summarize_queue_by_pool(blocked_now: &[BlockedNow]) -> Vec<PoolQueueSummary> {
    let mut by_pool: BTreeMap<&str, (usize, u128)> = BTreeMap::new();
    for entry in blocked_now {
        let bucket = by_pool.entry(entry.pool.as_str()).or_insert((0, 0));
        bucket.0 += 1;
        bucket.1 = bucket.1.max(entry.wait_so_far_ms);
    }
    let mut out: Vec<PoolQueueSummary> = by_pool
        .into_iter()
        .map(|(pool, (queued, oldest_wait_ms))| PoolQueueSummary {
            pool: pool.to_owned(),
            queued,
            oldest_wait_ms,
        })
        .collect();
    out.sort_by(|a, b| b.queued.cmp(&a.queued).then_with(|| a.pool.cmp(&b.pool)));
    out
}

/// Roll [`DispatchWaitReport::blocked_now`] up by execution kind, sorted by
/// queued count descending then kind ascending.
pub fn summarize_queue_by_execution_kind(blocked_now: &[BlockedNow]) -> Vec<ExecutionKindQueueSummary> {
    let mut by_kind: BTreeMap<&str, (usize, u128)> = BTreeMap::new();
    for entry in blocked_now {
        let bucket = by_kind.entry(entry.execution_kind.as_str()).or_insert((0, 0));
        bucket.0 += 1;
        bucket.1 = bucket.1.max(entry.wait_so_far_ms);
    }
    let mut out: Vec<ExecutionKindQueueSummary> = by_kind
        .into_iter()
        .map(|(execution_kind, (queued, oldest_wait_ms))| ExecutionKindQueueSummary {
            execution_kind: execution_kind.to_owned(),
            queued,
            oldest_wait_ms,
        })
        .collect();
    out.sort_by(|a, b| {
        b.queued
            .cmp(&a.queued)
            .then_with(|| a.execution_kind.cmp(&b.execution_kind))
    });
    out
}

/// Count `worker_claimed`/`ok` events (successful dispatch completions)
/// within `[now_ms - window_ms, now_ms]` — the dispatch-completion rate
/// for `bossctl dispatch stats`'s "dispatch rate over last N min" line.
pub fn dispatches_in_window(events: &[DispatchEvent], now_ms: u128, window_ms: u128) -> usize {
    let cutoff = now_ms.saturating_sub(window_ms);
    events
        .iter()
        .filter(|e| {
            e.stage == "worker_claimed" && e.outcome == "ok" && e.ts_epoch_ms >= cutoff && e.ts_epoch_ms <= now_ms
        })
        .count()
}

/// Nearest-rank percentile over an already-ascending-sorted slice.
/// Empty input yields `0`.
fn percentile_ms(sorted_ascending: &[u128], pct: f64) -> u128 {
    if sorted_ascending.is_empty() {
        return 0;
    }
    let rank = ((pct / 100.0) * sorted_ascending.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted_ascending.len() - 1);
    sorted_ascending[idx]
}

/// Walk every per-execution mirror under `root` and return the
/// stalls that haven't yet been surfaced. An execution is stalled
/// when its last "real" stage event (any non-`stage_stalled` event)
/// is non-terminal AND older than the per-stage threshold from
/// `thresholds`. To avoid duplicate `stage_stalled` lines for the
/// same wedge, we skip executions whose timeline already contains a
/// `stage_stalled` line referencing the current stalled stage.
///
/// This is the **file-scan-only** form: it reads every mirror on disk and
/// holds no state between calls, so it works against a state root belonging
/// to a wedged or stopped engine. The engine's own 15s detector uses
/// [`TimelineIndex::pending_stalls`] instead, which answers the same question
/// incrementally; the two are asserted to agree.
pub fn pending_stalls(root: &Path, now_ms: u128, thresholds: &StageThresholds) -> Result<Vec<StalledStage>> {
    // Damage is collected but not returned: this is the write-only
    // `stage_stalled` telemetry path with no operator-facing report behind it,
    // and it is asserted to agree with `TimelineIndex::pending_stalls`, whose
    // own `RefreshStats::malformed_lines` is the surface where the engine
    // already logs stream damage every pass.
    let mut damage = Vec::new();
    for_each_timeline(root, &mut damage, |execution_id, events| {
        TimelineState::from_events(events)?.stall_to_emit(execution_id, now_ms, thresholds)
    })
}

/// Walk every per-execution mirror under `root` and return timelines
/// whose current (non-`stage_stalled`) stage has been stuck for at least
/// `threshold_ms` — independent of the smaller per-stage
/// [`StageThresholds`] used to decide when to emit the `stage_stalled`
/// event itself (see [`pending_stalls`]).
///
/// Unlike `pending_stalls`, this does NOT dedupe against a prior
/// `stage_stalled` line: `stage_stalled` is write-only telemetry with no
/// alert or attention item behind it (`dispatch_events.rs`'s own doc
/// calls this out — "does NOT auto-remediate"), so a stall that has sat
/// past a much larger, operator-facing threshold needs to keep
/// surfacing on every pass. The caller (the attention-escalation sweep)
/// owns its own idempotency via a DB-side open-attention-item upsert, so
/// re-including an already-surfaced stall here is what lets that sweep
/// refresh the item's elapsed-time text on each tick instead of freezing
/// it at the first trip.
///
/// As with [`pending_stalls`], this is the file-scan-only form; the engine's
/// escalation sweep uses [`TimelineIndex::persistently_stalled`].
pub fn persistently_stalled(root: &Path, now_ms: u128, threshold_ms: u128) -> Result<Vec<StalledStage>> {
    // See [`pending_stalls`] for why damage is not propagated from this path.
    let mut damage = Vec::new();
    for_each_timeline(root, &mut damage, |execution_id, events| {
        TimelineState::from_events(events)?.persistent_stall(execution_id, now_ms, threshold_ms)
    })
}

/// Convert a [`StalledStage`] into a fully-populated
/// `stage_stalled` dispatch event for the writer to emit. Kept here
/// (next to the detector) so the wire shape stays in one place.
pub fn build_stalled_event(stall: &StalledStage) -> DispatchEvent {
    let mut event = DispatchEvent::new(Stage::StageStalled, DispatchOutcome::Ok, &stall.execution_id);
    if let Some(work_item_id) = &stall.work_item_id {
        event = event.with_work_item(work_item_id.clone());
    }
    event.with_details(serde_json::json!({
        "stalled_stage": stall.stalled_stage,
        "stalled_outcome": stall.stalled_outcome,
        "stalled_at_ts_epoch_ms": stall.last_ts_epoch_ms as u64,
        "elapsed_in_stage_ms": stall.elapsed_in_stage_ms as u64,
    }))
}

/// Run one detector pass against `index` and emit a `stage_stalled` event
/// per stall via `sink`. Designed to be called on a cadence by
/// [`spawn_stage_stalled_detector`].
///
/// The scan runs on a blocking thread: even the incremental path touches the
/// filesystem, and the initial build reads the whole stream once. Parking
/// that on a tokio worker is how this sweep came to dominate a 60s sample of
/// one in the first place.
///
/// Each emitted event is folded straight back into the index, so the pass
/// dedupes against its own output immediately rather than waiting for the
/// record to come back around through the file tail.
pub async fn run_stage_stalled_pass(
    index: &SharedTimelineIndex,
    thresholds: &StageThresholds,
    sink: &dyn DispatchEventSink,
) -> Result<usize> {
    let now_ms = boss_engine_utils::epoch_time::now_epoch_ms();
    let scan = {
        let index = index.clone();
        let thresholds = thresholds.clone();
        tokio::task::spawn_blocking(move || index.refresh_and_pending_stalls(now_ms, &thresholds))
    };
    let (stats, stalls) = scan.await.context("stage_stalled detector: scan task panicked")??;

    tracing::debug!(
        bytes_scanned = stats.bytes_scanned,
        records_applied = stats.records_applied,
        malformed_lines = stats.malformed_lines,
        rebuilt = stats.rebuilt,
        tracked_timelines = stats.tracked_timelines,
        "stage_stalled detector: incremental scan",
    );

    let count = stalls.len();
    for stall in &stalls {
        let event = build_stalled_event(stall);
        sink.emit(event.clone()).await;
        index.apply(&event);
    }
    Ok(count)
}

/// Spawn a tokio task that runs [`run_stage_stalled_pass`] every
/// `interval`. The task has no shutdown path — engine process exit
/// drops the handle (same pattern as the merge poller).
///
/// `index` is shared with the persistent-stall escalation sweep, so the
/// dispatch stream is tailed once per pass rather than once per sweep.
pub fn spawn_stage_stalled_detector(
    index: SharedTimelineIndex,
    sink: Arc<dyn DispatchEventSink>,
    thresholds: StageThresholds,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_fixed(
        TaskScope,
        Callback::named("stage_stalled_detector"),
        // Stagger startup so an engine bring-up isn't paying for this
        // sweep while the rest of init is still running.
        FixedTimer::after_pass(interval).initial_delay(interval),
        move || {
            let index = index.clone();
            let sink = Arc::clone(&sink);
            let thresholds = thresholds.clone();
            async move {
                match run_stage_stalled_pass(&index, &thresholds, sink.as_ref()).await {
                    Ok(emitted) if emitted > 0 => {
                        tracing::info!(
                            emitted,
                            default_threshold_ms = thresholds.default_ms() as u64,
                            "stage_stalled detector: emitted events",
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(?err, "stage_stalled detector: sweep failed");
                    }
                }
                CallbackOutcome::default()
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_dispatch_events::{DispatchEvent, JsonlFileSink, Outcome, Stage};
    use serde_json::json;
    use tempfile::TempDir;

    async fn write(sink: &JsonlFileSink, ev: DispatchEvent) {
        use boss_dispatch_events::DispatchEventSink;
        sink.emit(ev).await;
    }

    #[tokio::test]
    async fn read_current_returns_events_in_file_order() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        write(&sink, DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-1")).await;
        write(&sink, DispatchEvent::new(Stage::WorkerClaimed, Outcome::Ok, "exec-1")).await;
        write(&sink, DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-1")).await;

        let events = read_current(dir.path()).unwrap().events;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].stage, "request_recorded");
        assert_eq!(events[2].stage, "pane_spawned");
    }

    /// Regression test for the rotation "amputated history" risk called out
    /// in the fix that added rotation to `current.jsonl`: once the live
    /// stream has rotated, `read_current` must still surface events from the
    /// rotated segment(s), in chronological order, ahead of whatever the
    /// live file now holds. `bossctl dispatch tail`/`diagnose` go through
    /// this exact function.
    #[tokio::test]
    async fn read_current_spans_rotated_segments_and_live_file() {
        let dir = TempDir::new().unwrap();
        let current_path = current_path(dir.path());
        fs::create_dir_all(current_path.parent().unwrap()).unwrap();

        let old_event = DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-old");
        fs::write(
            boss_log_files::rotated_segment_path(&current_path, 1_000),
            format!("{}\n", serde_json::to_string(&old_event).unwrap()),
        )
        .unwrap();

        let sink = JsonlFileSink::new(dir.path());
        write(&sink, DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-new")).await;

        let events = read_current(dir.path()).unwrap().events;
        assert_eq!(
            events.len(),
            2,
            "expected one event from the rotated segment and one live"
        );
        assert_eq!(events[0].execution_id, "exec-old", "rotated segment must come first");
        assert_eq!(events[1].execution_id, "exec-new", "live file must come last");
    }

    #[tokio::test]
    async fn read_execution_filters_to_one_mirror() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        write(&sink, DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-a")).await;
        write(&sink, DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-b")).await;
        write(&sink, DispatchEvent::new(Stage::WorkerClaimed, Outcome::Ok, "exec-a")).await;

        let a = read_execution(dir.path(), "exec-a").unwrap().events;
        let b = read_execution(dir.path(), "exec-b").unwrap().events;
        assert_eq!(a.len(), 2);
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn read_current_on_missing_root_yields_empty() {
        let dir = TempDir::new().unwrap();
        let events = read_current(dir.path()).unwrap().events;
        assert!(events.is_empty());
    }

    fn record_line(ts: u128, stage: &str) -> String {
        format!(
            "{{\"ts_epoch_ms\":{ts},\"stage\":\"{stage}\",\"outcome\":\"ok\",\
             \"execution_id\":\"e\",\"work_item_id\":null,\"worker_id\":null,\
             \"cube_repo_id\":null,\"cube_lease_id\":null,\"cube_workspace_id\":null,\
             \"details\":null}}"
        )
    }

    fn parse_str(text: &str) -> StreamRead {
        parse_lines(Path::new("current.jsonl"), std::io::BufReader::new(text.as_bytes())).unwrap()
    }

    #[test]
    fn parse_lines_skips_blank_lines_without_reporting_damage() {
        let text = format!(
            "\n{}\n\n{}\n",
            record_line(1, "request_recorded"),
            record_line(2, "worker_claimed")
        );
        let read = parse_str(&text);
        assert_eq!(read.events.len(), 2);
        assert!(read.is_intact(), "a blank line is not damage");
    }

    /// The production defect, end to end through the file reader: a line
    /// holding two whole records must yield BOTH events (they were never lost,
    /// only unparseable as one value) and must still be reported as damage.
    #[test]
    fn parse_lines_recovers_concatenated_records_and_still_reports_the_line() {
        let text = format!(
            "{}\n{}{}\n{}\n",
            record_line(1, "request_recorded"),
            record_line(2, "worker_claimed"),
            record_line(3, "host_selected"),
            record_line(4, "pane_spawned"),
        );
        let read = parse_str(&text);
        let stages: Vec<&str> = read.events.iter().map(|e| e.stage.as_str()).collect();
        assert_eq!(
            stages,
            vec!["request_recorded", "worker_claimed", "host_selected", "pane_spawned"],
            "both concatenated records must be recovered, in order, in place"
        );
        assert_eq!(read.damage.len(), 1);
        let damage = &read.damage[0];
        assert_eq!(damage.line_number, 2);
        assert_eq!(damage.recovered, 2);
        assert_eq!(damage.lost_bytes, 0);
        assert_eq!(damage.shape, DamageShape::Concatenated);
        assert_eq!(damage.prev_ts_epoch_ms, Some(1), "bracketed by the record before");
        assert_eq!(damage.next_ts_epoch_ms, Some(4), "and the record after");
        assert!(
            read.lines_with_lost_records().next().is_none(),
            "a fully-recovered line must not be reported as having lost records"
        );
    }

    /// A truncated record must be reported as an actual loss — the case where
    /// an absence in the timeline genuinely cannot be trusted.
    #[test]
    fn parse_lines_reports_a_truncated_record_as_lost() {
        let text = format!(
            "{}\n{{\"ts_epoch_ms\":2,\"stage\":\"worker_cla\n{}\n",
            record_line(1, "request_recorded"),
            record_line(3, "pane_spawned"),
        );
        let read = parse_str(&text);
        assert_eq!(read.events.len(), 2, "only the two intact records survive");
        assert_eq!(read.damage.len(), 1);
        assert_eq!(read.damage[0].shape, DamageShape::Unrecoverable);
        assert!(read.damage[0].lost_bytes > 0);
        assert_eq!(read.lines_with_lost_records().count(), 1);
        assert!(
            read.damage[0].could_hide_ts(2),
            "the damaged region must claim the timestamp gap it spans"
        );
    }

    /// A stream carrying both corruption shapes must not report itself intact,
    /// and must keep them distinguishable: one lost records, one did not.
    #[test]
    fn parse_lines_distinguishes_recovered_from_lost_across_one_file() {
        let text = format!(
            "{}{}\nnot-json-at-all\n{}\n",
            record_line(1, "request_recorded"),
            record_line(2, "worker_claimed"),
            record_line(4, "pane_spawned"),
        );
        let read = parse_str(&text);
        assert!(!read.is_intact());
        assert_eq!(read.damage.len(), 2);
        assert_eq!(read.recovered_records(), 2);
        assert_eq!(read.lines_with_lost_records().count(), 1);
        assert_eq!(read.events.len(), 3);
    }

    /// `read_current` spans several files; damage must stay attributed to the
    /// file it was found in rather than collapsing into one count.
    #[tokio::test]
    async fn read_current_attributes_damage_to_the_segment_it_came_from() {
        let dir = TempDir::new().unwrap();
        let current = current_path(dir.path());
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::write(
            boss_log_files::rotated_segment_path(&current, 1_000),
            format!(
                "{}{}\n",
                record_line(1, "request_recorded"),
                record_line(2, "worker_claimed")
            ),
        )
        .unwrap();
        fs::write(&current, "garbage-line\n").unwrap();

        let read = read_current(dir.path()).unwrap();
        assert_eq!(read.events.len(), 2);
        assert_eq!(read.damage.len(), 2);
        assert!(read.damage[0].path.to_string_lossy().contains("current.jsonl.1000"));
        assert_eq!(read.damage[0].shape, DamageShape::Concatenated);
        assert!(read.damage[1].path.ends_with("current.jsonl"));
        assert_eq!(read.damage[1].shape, DamageShape::Unrecoverable);
    }

    /// `ghost-active` decides purely on the absence of a terminal event, so it
    /// must hand back the integrity of the mirrors it read.
    #[tokio::test]
    async fn ghost_active_reports_damage_from_the_mirrors_it_scanned() {
        let dir = TempDir::new().unwrap();
        let mirror = execution_path(dir.path(), "exec-torn");
        fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        fs::write(&mirror, format!("{}\ntorn-record\n", record_line(1, "worker_claimed"))).unwrap();

        let report = ghost_active(dir.path(), 10_000, 5_000).unwrap();
        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.damage.len(),
            1,
            "the unreadable mirror line must reach the caller"
        );
        assert_eq!(report.damage[0].shape, DamageShape::Unrecoverable);
    }

    #[tokio::test]
    async fn ghost_active_lists_executions_with_non_terminal_last_event() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        // exec-stuck: stops at cube_change_created (non-terminal)
        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-stuck"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-stuck");
        event.ts_epoch_ms = 1000;
        write(&sink, event).await;

        // exec-ok: reaches pane_spawned ok → not ghost-active
        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-ok"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-ok");
        event.ts_epoch_ms = 2000;
        write(&sink, event).await;

        // exec-failed: reaches run_started error → not ghost-active
        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-failed"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::RunStarted, Outcome::Error, "exec-failed");
        event.ts_epoch_ms = 3000;
        write(&sink, event).await;

        let entries = ghost_active(dir.path(), 10_000, 5_000).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].execution_id, "exec-stuck");
        assert_eq!(entries[0].last_stage, "cube_change_created");
        assert_eq!(entries[0].elapsed_since_last_ms, 9_000);
        assert!(entries[0].stalled);
    }

    /// The regression this crate exists to prevent: a `stage_stalled`
    /// observation written *after* a genuine terminal event must not pin the
    /// execution on the list forever. Before this fix, `ghost_active` read
    /// `events.last()` directly and a trailing `stage_stalled` record — which
    /// is never terminal — kept a completed execution on the list
    /// permanently, even though its last *real* event was `pane_spawned ok`.
    #[tokio::test]
    async fn ghost_active_drops_an_execution_whose_trailing_event_is_a_stray_stall_flag() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-done"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-done");
        event.ts_epoch_ms = 1_000;
        write(&sink, event).await;
        let mut spawned = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-done");
        spawned.ts_epoch_ms = 2_000;
        write(&sink, spawned).await;
        // Stray stall observation racing the terminal event, appended after it.
        let mut stalled = DispatchEvent::new(Stage::StageStalled, Outcome::Ok, "exec-done");
        stalled.ts_epoch_ms = 3_000;
        stalled.details = serde_json::json!({
            "stalled_stage": "cube_change_created",
            "stalled_outcome": "ok",
            "stalled_at_ts_epoch_ms": 1_000,
        });
        write(&sink, stalled).await;

        let entries = ghost_active(dir.path(), 10_000, 5_000).unwrap().entries;
        assert!(
            entries.is_empty(),
            "an execution whose last real event is terminal must not be ghost-active, \
             regardless of a trailing stage_stalled record: {entries:?}"
        );
    }

    /// The opposite of the stray-flag drop: a genuinely stalled
    /// execution whose last *real* event is non-terminal must stay on
    /// the list even when a trailing `stage_stalled` observation is
    /// the last line of the mirror. `stage_stalled` is a stall
    /// observation, not a terminal stage — treating it as one would
    /// drop the exact rows this listing exists to surface.
    ///
    /// Also pins the field-semantics change: `last_stage` /
    /// `elapsed_since_last_ms` / `stalled` are taken from the real
    /// event, not from the trailing flag (so elapsed is measured from
    /// `cube_change_created` at t=1_000, not the stall record at t=3_000).
    #[tokio::test]
    async fn ghost_active_keeps_a_never_recovered_stall_and_reports_the_real_event() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-stuck"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-stuck");
        event.ts_epoch_ms = 1_000;
        write(&sink, event).await;
        let mut stalled = DispatchEvent::new(Stage::StageStalled, Outcome::Ok, "exec-stuck");
        stalled.ts_epoch_ms = 3_000;
        stalled.details = serde_json::json!({
            "stalled_stage": "cube_change_created",
            "stalled_outcome": "ok",
            "stalled_at_ts_epoch_ms": 1_000,
        });
        write(&sink, stalled).await;

        let entries = ghost_active(dir.path(), 10_000, 5_000).unwrap().entries;
        assert_eq!(
            entries.len(),
            1,
            "a never-recovered stall must stay listed: {entries:?}"
        );
        assert_eq!(entries[0].execution_id, "exec-stuck");
        assert_eq!(entries[0].last_stage, "cube_change_created");
        assert_eq!(entries[0].last_outcome, "ok");
        assert_eq!(entries[0].elapsed_since_last_ms, 9_000);
        assert!(entries[0].stalled);
    }

    #[tokio::test]
    async fn ghost_active_stalled_flag_respects_threshold() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        // event at t=9000, now=10000 → elapsed=1000 → not stalled
        write(
            &sink,
            DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-fresh"),
        )
        .await;
        let mut event = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-fresh");
        event.ts_epoch_ms = 9_000;
        write(&sink, event).await;

        let entries = ghost_active(dir.path(), 10_000, 5_000).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].elapsed_since_last_ms, 1_000);
        assert!(!entries[0].stalled);
    }

    #[tokio::test]
    async fn stage_durations_ms_uses_now_for_last_non_terminal_event() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        let mut a = DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "e");
        a.ts_epoch_ms = 100;
        write(&sink, a).await;
        let mut b = DispatchEvent::new(Stage::WorkerClaimed, Outcome::Ok, "e");
        b.ts_epoch_ms = 250;
        write(&sink, b).await;
        let mut c = DispatchEvent::new(Stage::CubeRepoEnsured, Outcome::Ok, "e");
        c.ts_epoch_ms = 700;
        write(&sink, c).await;

        let events = read_execution(dir.path(), "e").unwrap().events;
        let durations = stage_durations_ms(&events, 1_500);
        assert_eq!(durations, vec![150, 450, 800]);
    }

    #[tokio::test]
    async fn stage_durations_ms_uses_zero_for_terminal_last_event() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        let mut a = DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "e");
        a.ts_epoch_ms = 100;
        write(&sink, a).await;
        let mut b = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "e");
        b.ts_epoch_ms = 250;
        write(&sink, b).await;

        let events = read_execution(dir.path(), "e").unwrap().events;
        let durations = stage_durations_ms(&events, 9_999_999);
        // Terminal event => duration is 0, not 9_999_999 - 250.
        assert_eq!(durations, vec![150, 0]);
    }

    fn flat_thresholds(ms: u64) -> StageThresholds {
        StageThresholds::new(Duration::from_millis(ms))
    }

    #[tokio::test]
    async fn pending_stalls_emits_when_threshold_passed_and_no_prior_flag() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        // Fresh request_recorded then a CubeChangeCreated that hasn't
        // moved on — past the 5s threshold at now=10s.
        let mut a = DispatchEvent::new(Stage::RequestRecorded, Outcome::Ok, "exec-stuck");
        a.ts_epoch_ms = 0;
        write(&sink, a).await;
        let mut b = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-stuck");
        b.ts_epoch_ms = 1_000;
        write(&sink, b).await;

        let stalls = pending_stalls(dir.path(), 10_000, &flat_thresholds(5_000)).unwrap();
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].execution_id, "exec-stuck");
        assert_eq!(stalls[0].stalled_stage, "cube_change_created");
        assert_eq!(stalls[0].elapsed_in_stage_ms, 9_000);
    }

    #[tokio::test]
    async fn pending_stalls_skips_terminal_timelines() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        // pane_spawned: ok is terminal.
        let mut a = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-done");
        a.ts_epoch_ms = 1_000;
        write(&sink, a).await;

        let stalls = pending_stalls(dir.path(), 9_999_999, &flat_thresholds(5_000)).unwrap();
        assert!(stalls.is_empty());
    }

    /// File-scan path of the 2026-09-04 incident: a run whose dispatch
    /// ended at `pane_spawned` was re-adopted across an engine restart
    /// (`tmux_adopt`), then completed via the run-done proposals seam
    /// (`execution_finalized`). Neither post-dispatch record may re-open
    /// the timeline, so no stall is ever pending for it — while a run that
    /// is genuinely stuck in the pipeline alongside it still is.
    #[tokio::test]
    async fn pending_stalls_ignores_post_dispatch_observations_but_still_reports_a_real_stall() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        let mut spawned = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-adopted");
        spawned.ts_epoch_ms = 1_000;
        write(&sink, spawned).await;
        let mut adopted = DispatchEvent::new(Stage::TmuxAdopt, Outcome::Ok, "exec-adopted");
        adopted.ts_epoch_ms = 2_000;
        write(&sink, adopted).await;
        let stalls = pending_stalls(dir.path(), 9_999_999, &flat_thresholds(5_000)).unwrap();
        assert!(
            stalls.is_empty(),
            "tmux_adopt must not be reported as a stalled stage: {stalls:?}"
        );

        let mut finalized = DispatchEvent::new(Stage::ExecutionFinalized, Outcome::Ok, "exec-adopted");
        finalized.ts_epoch_ms = 3_000;
        finalized.details = serde_json::json!({ "path": "no_op" });
        write(&sink, finalized).await;
        let mut stuck = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-stuck");
        stuck.ts_epoch_ms = 3_000;
        write(&sink, stuck).await;

        let stalls = pending_stalls(dir.path(), 9_999_999, &flat_thresholds(5_000)).unwrap();
        assert_eq!(
            stalls.len(),
            1,
            "only the genuinely stuck dispatch may be reported: {stalls:?}"
        );
        assert_eq!(stalls[0].execution_id, "exec-stuck");
        assert_eq!(stalls[0].stalled_stage, "cube_change_created");
    }

    #[tokio::test]
    async fn pending_stalls_skips_executions_already_flagged_for_the_same_stage() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        let mut a = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-flagged");
        a.ts_epoch_ms = 1_000;
        write(&sink, a).await;
        let mut flag = DispatchEvent::new(Stage::StageStalled, Outcome::Ok, "exec-flagged");
        flag.ts_epoch_ms = 6_500;
        flag.details = serde_json::json!({
            "stalled_stage": "cube_change_created",
            "stalled_outcome": "ok",
            "stalled_at_ts_epoch_ms": 1_000,
        });
        write(&sink, flag).await;

        let stalls = pending_stalls(dir.path(), 10_000, &flat_thresholds(5_000)).unwrap();
        assert!(stalls.is_empty(), "got {stalls:?}");
    }

    #[tokio::test]
    async fn pending_stalls_re_emits_when_stage_advances() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        // Stalled at cube_workspace_leased, already flagged.
        let mut a = DispatchEvent::new(Stage::CubeWorkspaceLeased, Outcome::Ok, "exec-x");
        a.ts_epoch_ms = 1_000;
        write(&sink, a).await;
        let mut flag = DispatchEvent::new(Stage::StageStalled, Outcome::Ok, "exec-x");
        flag.ts_epoch_ms = 6_500;
        flag.details = serde_json::json!({
            "stalled_stage": "cube_workspace_leased",
            "stalled_outcome": "ok",
            "stalled_at_ts_epoch_ms": 1_000,
        });
        write(&sink, flag).await;

        // Now stage advances to cube_change_created, but stalls again.
        let mut b = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-x");
        b.ts_epoch_ms = 7_000;
        write(&sink, b).await;

        // At now=15s the new stage has been stuck for 8s.
        let stalls = pending_stalls(dir.path(), 15_000, &flat_thresholds(5_000)).unwrap();
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].stalled_stage, "cube_change_created");
    }

    #[tokio::test]
    async fn pending_stalls_honours_per_stage_threshold_overrides() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        // worker_claimed at t=0, now=35_000 → 35s in stage. Default
        // threshold is 120s (would NOT fire), but worker_claimed has
        // a 30s override → should fire.
        let mut a = DispatchEvent::new(Stage::WorkerClaimed, Outcome::Ok, "exec-claimed");
        a.ts_epoch_ms = 0;
        write(&sink, a).await;

        // pane_spawned-style longer stage: cube_change_created at
        // t=0 (also 35s elapsed) but no override → falls under the
        // 120s default and should NOT fire.
        let mut b = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-changing");
        b.ts_epoch_ms = 0;
        write(&sink, b).await;

        let thresholds =
            StageThresholds::new(Duration::from_secs(120)).with_override("worker_claimed", Duration::from_secs(30));
        let stalls = pending_stalls(dir.path(), 35_000, &thresholds).unwrap();
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].execution_id, "exec-claimed");
        assert_eq!(stalls[0].stalled_stage, "worker_claimed");
    }

    fn ev(stage: Stage, outcome: Outcome, execution_id: &str, ts: u128, details: serde_json::Value) -> DispatchEvent {
        let mut event = DispatchEvent::new(stage, outcome, execution_id);
        event.ts_epoch_ms = ts;
        event.details = details;
        event
    }

    #[test]
    fn compute_wait_stats_buckets_resolved_wait_by_last_defer_reason() {
        let events = vec![
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-a",
                0,
                serde_json::Value::Null,
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Skipped,
                "exec-a",
                100,
                serde_json::json!({"reason": "chain_serialized"}),
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Ok,
                "exec-a",
                500,
                serde_json::Value::Null,
            ),
            // exec-b dispatches on its first attempt — no defer.
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-b",
                0,
                serde_json::Value::Null,
            ),
            ev(Stage::WorkerClaimed, Outcome::Ok, "exec-b", 50, serde_json::Value::Null),
        ];
        let report = compute_wait_stats(&events, 1_000, None);
        assert_eq!(report.by_reason.len(), 2);
        let chain = report
            .by_reason
            .iter()
            .find(|r| r.reason == "chain_serialized")
            .unwrap();
        assert_eq!(chain.count, 1);
        assert_eq!(chain.p50_ms, 500);
        assert_eq!(chain.max_ms, 500);
        let none = report.by_reason.iter().find(|r| r.reason == "none").unwrap();
        assert_eq!(none.count, 1);
        assert_eq!(none.max_ms, 50);
        assert!(report.blocked_now.is_empty());
    }

    #[test]
    fn compute_wait_stats_lists_currently_blocked_longest_first() {
        let events = vec![
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-slow",
                0,
                serde_json::Value::Null,
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Skipped,
                "exec-slow",
                100,
                serde_json::json!({"reason": "pool_exhausted"}),
            ),
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-fresh",
                900,
                serde_json::Value::Null,
            ),
        ];
        let report = compute_wait_stats(&events, 1_000, None);
        assert!(report.by_reason.is_empty());
        assert_eq!(report.blocked_now.len(), 2);
        assert_eq!(report.blocked_now[0].execution_id, "exec-slow");
        assert_eq!(report.blocked_now[0].reason, "pool_exhausted");
        assert_eq!(report.blocked_now[0].wait_so_far_ms, 1_000);
        assert_eq!(report.blocked_now[1].execution_id, "exec-fresh");
        assert_eq!(report.blocked_now[1].reason, "pending_first_attempt");
        assert_eq!(report.blocked_now[1].wait_so_far_ms, 100);
    }

    /// The pre-request_recorded blind spot (first seen 2026-07-15): an
    /// execution that never received a `request_recorded` event — e.g. it
    /// is stuck between `status_transition` and its first dispatch
    /// attempt — must still show up as blocked, with its wait measured
    /// from the earliest event we do have, not dropped from the report
    /// entirely.
    #[test]
    fn compute_wait_stats_includes_never_picked_up_executions() {
        let events = vec![ev(
            Stage::StatusTransition,
            Outcome::Ok,
            "exec-stuck-pre-pickup",
            0,
            serde_json::Value::Null,
        )];
        let report = compute_wait_stats(&events, 840_000, None);
        assert_eq!(report.blocked_now.len(), 1);
        let entry = &report.blocked_now[0];
        assert_eq!(entry.execution_id, "exec-stuck-pre-pickup");
        assert_eq!(entry.ready_ts_epoch_ms, 0);
        assert_eq!(entry.wait_so_far_ms, 840_000);
        assert_eq!(entry.reason, "pending_first_attempt");
        assert_eq!(entry.pool, "unknown", "no request_recorded event means pool is unknown");
    }

    /// A never-picked-up execution that DOES eventually claim a slot (some
    /// paths, e.g. force-dispatch, can skip `request_recorded` entirely)
    /// must land in `by_reason`, anchored on its earliest event, rather
    /// than being dropped.
    #[test]
    fn compute_wait_stats_resolves_execution_with_no_request_recorded() {
        let events = vec![
            ev(
                Stage::StatusTransition,
                Outcome::Ok,
                "exec-force",
                0,
                serde_json::Value::Null,
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Ok,
                "exec-force",
                300,
                serde_json::Value::Null,
            ),
        ];
        let report = compute_wait_stats(&events, 1_000, None);
        assert!(report.blocked_now.is_empty());
        assert_eq!(report.by_reason.len(), 1);
        assert_eq!(report.by_reason[0].max_ms, 300);
    }

    /// `pool` is read from `request_recorded`'s `details.pool` when that
    /// event exists, powering the per-pool queue summary.
    #[test]
    fn compute_wait_stats_reads_pool_from_request_recorded_details() {
        let events = vec![ev(
            Stage::RequestRecorded,
            Outcome::Ok,
            "exec-auto",
            0,
            serde_json::json!({"pool": "automation"}),
        )];
        let report = compute_wait_stats(&events, 1_000, None);
        assert_eq!(report.blocked_now[0].pool, "automation");
    }

    /// A row held by the interactive concurrency cap is skipped before it
    /// ever emits `request_recorded` (see `coordinator.rs`'s cap-hold
    /// path), so `pool` must fall back to the `worker_claimed`/`skipped`
    /// event's own `details.pool` instead of defaulting to `"unknown"`.
    #[test]
    fn compute_wait_stats_falls_back_to_worker_claimed_pool_when_no_request_recorded() {
        let events = vec![ev(
            Stage::WorkerClaimed,
            Outcome::Skipped,
            "exec-cap-held",
            0,
            serde_json::json!({"reason": "interactive_concurrency_cap", "pool": "main"}),
        )];
        let report = compute_wait_stats(&events, 1_000, None);
        assert_eq!(report.blocked_now.len(), 1);
        assert_eq!(
            report.blocked_now[0].pool, "main",
            "no request_recorded event, but the skip event's own details.pool must still be used"
        );
    }

    #[test]
    fn compute_wait_stats_excludes_executions_that_errored_before_claiming() {
        let events = vec![
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-failed",
                0,
                serde_json::Value::Null,
            ),
            ev(
                Stage::RunStarted,
                Outcome::Error,
                "exec-failed",
                200,
                serde_json::Value::Null,
            ),
        ];
        let report = compute_wait_stats(&events, 1_000, None);
        assert!(report.by_reason.is_empty());
        assert!(report.blocked_now.is_empty());
    }

    #[test]
    fn compute_wait_stats_since_filter_drops_older_events() {
        let events = vec![
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-old",
                0,
                serde_json::Value::Null,
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Ok,
                "exec-old",
                100,
                serde_json::Value::Null,
            ),
            ev(
                Stage::RequestRecorded,
                Outcome::Ok,
                "exec-new",
                500,
                serde_json::Value::Null,
            ),
            ev(
                Stage::WorkerClaimed,
                Outcome::Ok,
                "exec-new",
                600,
                serde_json::Value::Null,
            ),
        ];
        let report = compute_wait_stats(&events, 1_000, Some(400));
        assert_eq!(report.by_reason.len(), 1);
        assert_eq!(report.by_reason[0].count, 1);
        assert_eq!(report.by_reason[0].max_ms, 100);
    }

    #[test]
    fn percentile_ms_nearest_rank_over_sorted_slice() {
        let sorted = vec![10, 20, 30, 40, 50];
        assert_eq!(percentile_ms(&sorted, 50.0), 30);
        assert_eq!(percentile_ms(&sorted, 95.0), 50);
        assert_eq!(percentile_ms(&[], 50.0), 0);
    }

    fn blocked(execution_id: &str, wait_so_far_ms: u128, pool: &str) -> BlockedNow {
        BlockedNow {
            execution_id: execution_id.to_owned(),
            work_item_id: None,
            ready_ts_epoch_ms: 0,
            wait_so_far_ms,
            reason: "pool_exhausted".to_owned(),
            pool: pool.to_owned(),
            execution_kind: "other_work".to_owned(),
            critical: false,
        }
    }

    #[test]
    fn summarize_queue_by_pool_groups_and_finds_oldest_per_pool() {
        let entries = vec![
            blocked("exec-a", 1_000, "main"),
            blocked("exec-b", 5_000, "main"),
            blocked("exec-c", 2_000, "automation"),
        ];
        let summary = summarize_queue_by_pool(&entries);
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].pool, "main");
        assert_eq!(summary[0].queued, 2);
        assert_eq!(summary[0].oldest_wait_ms, 5_000);
        assert_eq!(summary[1].pool, "automation");
        assert_eq!(summary[1].queued, 1);
        assert_eq!(summary[1].oldest_wait_ms, 2_000);
    }

    #[test]
    fn summarize_queue_by_pool_sorts_by_queued_desc_then_pool_name() {
        let entries = vec![
            blocked("exec-a", 1_000, "review"),
            blocked("exec-b", 1_000, "automation"),
        ];
        let summary = summarize_queue_by_pool(&entries);
        // Tied queue depth (1 each) -> alphabetical.
        assert_eq!(summary[0].pool, "automation");
        assert_eq!(summary[1].pool, "review");
    }

    #[test]
    fn summarize_queue_by_execution_kind_keeps_answer_agents_distinct() {
        let mut answer_agent = blocked("exec-answer", 9_000, "main");
        answer_agent.execution_kind = "answer_agent".to_owned();
        let entries = vec![
            answer_agent,
            blocked("exec-work-a", 5_000, "main"),
            blocked("exec-work-b", 2_000, "main"),
        ];

        let summary = summarize_queue_by_execution_kind(&entries);
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].execution_kind, "other_work");
        assert_eq!(summary[0].queued, 2);
        assert_eq!(summary[1].execution_kind, "answer_agent");
        assert_eq!(summary[1].queued, 1);
        assert_eq!(summary[1].oldest_wait_ms, 9_000);
    }

    #[test]
    fn summarize_queue_by_pool_empty_input_yields_empty_output() {
        assert!(summarize_queue_by_pool(&[]).is_empty());
    }

    #[test]
    fn dispatches_in_window_counts_only_worker_claimed_ok_within_window() {
        let events = vec![
            ev(Stage::WorkerClaimed, Outcome::Ok, "e1", 9_000, serde_json::Value::Null),
            ev(Stage::WorkerClaimed, Outcome::Ok, "e2", 9_500, serde_json::Value::Null),
            // Outside the window.
            ev(Stage::WorkerClaimed, Outcome::Ok, "e3", 1_000, serde_json::Value::Null),
            // Skipped, not a completed dispatch.
            ev(
                Stage::WorkerClaimed,
                Outcome::Skipped,
                "e4",
                9_600,
                serde_json::Value::Null,
            ),
        ];
        assert_eq!(dispatches_in_window(&events, 10_000, 5_000), 2);
    }

    #[test]
    fn dispatches_in_window_empty_events_yields_zero() {
        assert_eq!(dispatches_in_window(&[], 10_000, 5_000), 0);
    }

    #[tokio::test]
    async fn persistently_stalled_includes_entries_past_flat_threshold_ignoring_prior_flag() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());

        let mut a = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-x");
        a.ts_epoch_ms = 0;
        write(&sink, a).await;
        // Already flagged by the (smaller-threshold) stage_stalled
        // detector — persistently_stalled must still return this entry,
        // unlike `pending_stalls`.
        let mut flag = DispatchEvent::new(Stage::StageStalled, Outcome::Ok, "exec-x");
        flag.ts_epoch_ms = 6_500;
        flag.details = serde_json::json!({
            "stalled_stage": "cube_change_created",
            "stalled_outcome": "ok",
            "stalled_at_ts_epoch_ms": 0,
        });
        write(&sink, flag).await;

        let stalls = persistently_stalled(dir.path(), 400_000, 300_000).unwrap();
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].execution_id, "exec-x");
        assert_eq!(stalls[0].stalled_stage, "cube_change_created");
        assert_eq!(stalls[0].elapsed_in_stage_ms, 400_000);
    }

    #[tokio::test]
    async fn persistently_stalled_excludes_entries_under_threshold() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        let mut a = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-fresh");
        a.ts_epoch_ms = 0;
        write(&sink, a).await;

        let stalls = persistently_stalled(dir.path(), 100_000, 300_000).unwrap();
        assert!(stalls.is_empty());
    }

    #[tokio::test]
    async fn persistently_stalled_excludes_terminal_timelines() {
        let dir = TempDir::new().unwrap();
        let sink = JsonlFileSink::new(dir.path());
        let mut a = DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec-done");
        a.ts_epoch_ms = 0;
        write(&sink, a).await;

        let stalls = persistently_stalled(dir.path(), 9_999_999, 300_000).unwrap();
        assert!(stalls.is_empty());
    }

    #[test]
    fn persistently_stalled_on_missing_root_yields_empty() {
        let dir = TempDir::new().unwrap();
        let stalls = persistently_stalled(dir.path(), 1_000_000, 300_000).unwrap();
        assert!(stalls.is_empty());
    }

    /// End-to-end detector pass over the incremental index: a genuine stall
    /// must still land a `stage_stalled` record on disk, in both the flat
    /// stream and the per-execution mirror, carrying exactly the `details`
    /// payload downstream consumers (and the planned `bossctl doctor`
    /// signature spec) pin against.
    #[tokio::test]
    async fn run_stage_stalled_pass_emits_the_unchanged_record_shape() {
        let dir = TempDir::new().unwrap();
        let mut wedged = DispatchEvent::new(Stage::WorkerClaimed, Outcome::Ok, "exec-wedged");
        // Long in the past, so the pass's real `now` is far past any threshold.
        wedged.ts_epoch_ms = 1_700_000_000_000;
        wedged.work_item_id = Some("task-42".to_owned());
        write(&JsonlFileSink::new(dir.path()), wedged).await;

        let index = SharedTimelineIndex::new(dir.path());
        let sink: Arc<dyn DispatchEventSink> = Arc::new(JsonlFileSink::new(dir.path()));
        let thresholds =
            StageThresholds::new(Duration::from_secs(120)).with_override("worker_claimed", Duration::from_secs(30));

        let registry = boss_engine_callback_registry::CallbackRegistry::for_fixtures();
        let handle =
            registry.sync_scope(|| spawn_stage_stalled_detector(index, sink, thresholds, Duration::from_secs(15)));
        tokio::task::yield_now().await;
        assert!(
            read_execution(dir.path(), "exec-wedged")
                .unwrap()
                .events
                .iter()
                .all(|event| event.stage != "stage_stalled"),
            "fixture timer stays parked"
        );
        let driver = boss_engine_callback_registry::FixtureDriver::new(
            registry,
            Arc::new(boss_engine_callback_registry::StatementCoverage::new()),
        );
        driver.invoke_all().await;

        let mirror = read_execution(dir.path(), "exec-wedged").unwrap().events;
        assert_eq!(mirror.len(), 2, "the flag must reach the per-execution mirror");
        assert_eq!(read_current(dir.path()).unwrap().events.len(), 2, "and the flat stream");

        let flagged = &mirror[1];
        assert_eq!(flagged.stage, "stage_stalled");
        assert_eq!(flagged.outcome, "ok");
        assert_eq!(flagged.execution_id, "exec-wedged");
        assert_eq!(flagged.work_item_id.as_deref(), Some("task-42"));

        let mut keys: Vec<&str> = flagged
            .details
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "elapsed_in_stage_ms",
                "stalled_at_ts_epoch_ms",
                "stalled_outcome",
                "stalled_stage"
            ]
        );
        assert_eq!(flagged.details["stalled_stage"], serde_json::json!("worker_claimed"));
        assert_eq!(flagged.details["stalled_outcome"], serde_json::json!("ok"));
        assert_eq!(
            flagged.details["stalled_at_ts_epoch_ms"],
            serde_json::json!(1_700_000_000_000_u64)
        );
        assert!(flagged.details["elapsed_in_stage_ms"].as_u64().unwrap() >= 30_000);

        // The pass must dedupe against its own output rather than re-flagging
        // the same wedge every 15 seconds.
        driver.invoke_all().await;
        handle.abort();
        assert_eq!(read_execution(dir.path(), "exec-wedged").unwrap().events.len(), 2);
    }

    /// Replay of the 2026-09-04 false-stall incident through the real
    /// detector pass, with the engine's production thresholds
    /// (`app/server.rs`): two runs dispatched to `pane_spawned`, re-adopted
    /// by an engine restart (`tmux_adopt`), then completed through the
    /// run-done proposals seam — one as a PR-producing completion, one as a
    /// declared no-op — while a third run is genuinely wedged in
    /// `worker_claimed`. The pass must write a `stage_stalled` record for
    /// the wedged run only; the two finished runs must never be flagged,
    /// however many passes run after their completion. Before the fix the
    /// `tmux_adopt` record re-opened both finished timelines and the pass
    /// flagged them `stalled_stage=tmux_adopt` on its first sweep past the
    /// 120s default threshold — about a hundred seconds after both had
    /// closed as `done`.
    #[tokio::test]
    async fn run_stage_stalled_pass_never_flags_a_run_that_completed_after_adoption() {
        let dir = TempDir::new().unwrap();
        let writer = JsonlFileSink::new(dir.path());
        // Anchored well in the past so the pass's real `now` is beyond every
        // threshold for every record below.
        let t0: u128 = 1_700_000_000_000;
        let at = |stage: Stage, outcome: Outcome, execution_id: &str, offset_ms: u128, details: serde_json::Value| {
            let mut event = DispatchEvent::new(stage, outcome, execution_id);
            event.ts_epoch_ms = t0 + offset_ms;
            event.work_item_id = Some(format!("task-{execution_id}"));
            event.details = details;
            event
        };

        for (execution_id, completion_path) in [("exec-no-op", "no_op"), ("exec-pr", "stop_staged")] {
            write(
                &writer,
                at(Stage::RequestRecorded, Outcome::Ok, execution_id, 0, json!(null)),
            )
            .await;
            write(
                &writer,
                at(Stage::WorkerClaimed, Outcome::Ok, execution_id, 500, json!(null)),
            )
            .await;
            write(
                &writer,
                at(
                    Stage::CubeWorkspaceLeased,
                    Outcome::Ok,
                    execution_id,
                    4_000,
                    json!(null),
                ),
            )
            .await;
            write(
                &writer,
                at(Stage::RunStarted, Outcome::Ok, execution_id, 5_000, json!(null)),
            )
            .await;
            write(
                &writer,
                at(Stage::PaneSpawned, Outcome::Ok, execution_id, 6_000, json!(null)),
            )
            .await;
            // Engine restart: the boot-time adoption pass rebuilds the live
            // state for the still-running worker and records it.
            write(
                &writer,
                at(
                    Stage::TmuxAdopt,
                    Outcome::Ok,
                    execution_id,
                    60_000,
                    json!({ "slot_id": 3, "repaired_intent": false }),
                ),
            )
            .await;
            // ~18s later the worker's run-done proposal closes the run.
            write(
                &writer,
                at(
                    Stage::ExecutionFinalized,
                    Outcome::Ok,
                    execution_id,
                    78_000,
                    json!({ "path": completion_path, "released_lease": true }),
                ),
            )
            .await;
        }
        write(
            &writer,
            at(Stage::RequestRecorded, Outcome::Ok, "exec-wedged", 0, json!(null)),
        )
        .await;
        write(
            &writer,
            at(Stage::WorkerClaimed, Outcome::Ok, "exec-wedged", 500, json!(null)),
        )
        .await;

        let index = SharedTimelineIndex::new(dir.path());
        let sink: Arc<dyn DispatchEventSink> = Arc::new(JsonlFileSink::new(dir.path()));
        // Mirrors the production `StageThresholds` built in `app/server.rs`.
        let thresholds = StageThresholds::new(Duration::from_secs(120))
            .with_override("worker_claimed", Duration::from_secs(30))
            .with_override("host_selected", Duration::from_secs(30))
            .with_override("cube_repo_ensure_attempted", Duration::from_secs(60))
            .with_override("cube_repo_ensured", Duration::from_secs(60))
            .with_override("cube_workspace_lease_attempted", Duration::from_secs(30));

        // Several sweeps, as the engine would run every 15s: the finished
        // runs must stay clean on every one of them, not just the first.
        let mut flagged = 0;
        for _ in 0..3 {
            flagged += run_stage_stalled_pass(&index, &thresholds, sink.as_ref())
                .await
                .unwrap();
        }
        assert_eq!(
            flagged, 1,
            "exactly one stall — the wedged dispatch — across every pass"
        );

        for execution_id in ["exec-no-op", "exec-pr"] {
            let mirror = read_execution(dir.path(), execution_id).unwrap().events;
            let stalls: Vec<_> = mirror.iter().filter(|e| e.stage == "stage_stalled").collect();
            assert!(
                stalls.is_empty(),
                "{execution_id} completed cleanly and must carry no stage_stalled record: {stalls:?}"
            );
            assert_eq!(mirror.last().unwrap().stage, "execution_finalized");
        }
        let wedged = read_execution(dir.path(), "exec-wedged").unwrap().events;
        let stall = wedged.last().unwrap();
        assert_eq!(
            stall.stage, "stage_stalled",
            "a genuinely wedged dispatch is still reported"
        );
        assert_eq!(stall.details["stalled_stage"], json!("worker_claimed"));

        // And the file-scan surface `bossctl dispatch ghost-active` reads
        // agrees: only the wedged run is open, and it is stalled.
        let now = boss_engine_utils::epoch_time::now_epoch_ms();
        let entries = ghost_active(dir.path(), now, 120_000).unwrap().entries;
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].execution_id, "exec-wedged");
        assert!(entries[0].stalled);
    }

    /// A stall that appears *after* the index is already tailing must be
    /// caught on the next pass — the incremental path has to notice new
    /// executions, not just track the ones present at startup.
    #[tokio::test]
    async fn run_stage_stalled_pass_catches_a_stall_that_starts_mid_stream() {
        let dir = TempDir::new().unwrap();
        let index = SharedTimelineIndex::new(dir.path());
        let sink: Arc<dyn DispatchEventSink> = Arc::new(JsonlFileSink::new(dir.path()));
        let thresholds = StageThresholds::new(Duration::from_secs(30));

        assert_eq!(
            run_stage_stalled_pass(&index, &thresholds, sink.as_ref())
                .await
                .unwrap(),
            0
        );

        let mut late = DispatchEvent::new(Stage::CubeChangeCreated, Outcome::Ok, "exec-late");
        late.ts_epoch_ms = 1_700_000_000_000;
        write(&JsonlFileSink::new(dir.path()), late).await;

        assert_eq!(
            run_stage_stalled_pass(&index, &thresholds, sink.as_ref())
                .await
                .unwrap(),
            1
        );
        let mirror = read_execution(dir.path(), "exec-late").unwrap().events;
        assert_eq!(mirror[1].stage, "stage_stalled");
        assert_eq!(
            mirror[1].details["stalled_stage"],
            serde_json::json!("cube_change_created")
        );
    }
}
