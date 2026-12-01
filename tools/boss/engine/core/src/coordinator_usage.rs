//! Coordinator session token usage capture behind a pluggable source interface.
//!
//! The Boss coordinator currently runs as a long-lived Claude Code CLI session
//! in a dedicated tmux pane (`boss-session`). [`ClaudeTranscriptCoordinatorUsageSource`]
//! reads token usage directly from that session's Claude Code JSONL transcripts
//! and sibling `<session_id>/subagents/*.jsonl` files — never estimating from
//! text length — deduplicates records by `message.id` and `turn_duration` by
//! `uuid`, buckets usage by `(session_id, UTC hour, model)`, and persists
//! idempotent snapshots into `WorkDb::upsert_coordinator_session_usage`.
//!
//! Transcripts are read incrementally with the same [`TranscriptTail`] the run
//! cost capture uses, in its lenient mode: a malformed line is skipped and
//! counted instead of abandoning the file. The Claude message decoding and the
//! subagent discovery are shared with [`crate::run_cost`]; only the hourly
//! bucketing and the [`CoordinatorUsageSource`] seam live here.
//!
//! An incomplete read (a skipped line, an unreadable file) never discards
//! usage that was already measured: the snapshot carries a `capture_gap`, which
//! the store merges into the stored slices and records as a coverage gap.
//!
//! A future ACP coordinator backend that receives `usage_update` messages can
//! implement [`CoordinatorUsageSource`] or push [`CoordinatorSessionSnapshot`]s
//! directly through [`CoordinatorUsageRecorder::record_snapshot`] without
//! changing storage, `boss cost`, or the Token Usage window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use boss_protocol::DRIVER_SLUG_CLAUDE;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::coordinator_handoff::transcript_projects_dir_in_config;
use crate::run_cost::{
    ClaudeRecord, MessageUsage, claude_compact_boundary_uuid, claude_main_call, decode_claude_record,
    enumerate_subagent_transcripts, merge_claude_chunk,
};
use crate::transcript_tail::TranscriptTail;
use crate::work::bg_coordinator::BgResolvedGatekeeperEvent;
use crate::work::{
    COORDINATOR_UNREADABLE_SPAWN_PREFIX, CoordinatorSessionSnapshot, CoordinatorTmuxRecord, CoordinatorUsageSlice,
    WorkDb,
};
use boss_protocol::{BG_COORDINATOR_USAGE_KIND, COORDINATOR_USAGE_KIND};

/// Source identifier persisted on slices captured from Claude Code transcripts.
pub const CLAUDE_TRANSCRIPT_SOURCE: &str = "claude_transcript";

const HOUR_SECS: i64 = 3_600;

/// Inputs supplied to a [`CoordinatorUsageSource`] on each sync pass.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorUsageContext {
    /// Coordinator session working directory (`boss-session` in production, or
    /// the fixture-scoped session directory in an isolated engine). `None` when
    /// the interactive directory could not be resolved; the background lane
    /// still runs independently.
    pub working_directory: Option<PathBuf>,
    /// Optional explicit Claude config directory (`~/.claude` / `CLAUDE_CONFIG_DIR`).
    /// When `None`, resolved from `CLAUDE_CONFIG_DIR` then `$HOME/.claude`.
    pub claude_config_dir: Option<PathBuf>,
    /// Current durable coordinator tmux record from `WorkDb`, if one exists.
    /// The live session's experiment arms are copied from this record's
    /// launch-time `experiment_arms`; a transcript with no matching launch
    /// stays unrecorded.
    pub live_record: Option<CoordinatorTmuxRecord>,
    /// Background coordinator working directory (`<state_root>/bg-coordinator`).
    /// When set, the same transcript pass also captures that directory as
    /// `"bg_coordinator"`.
    pub bg_working_directory: Option<PathBuf>,
    /// Active durable background coordinator record, mapped into the same
    /// live-session shape the interactive capture uses.
    pub bg_live_record: Option<CoordinatorTmuxRecord>,
    /// Retired durable background coordinator record, when the stored
    /// generation has been retired. Keeps spawn-token attribution, launch-model
    /// fallback, and unmeasured placeholders working if the first usage sync
    /// happens after retirement, while reporting the session as `"completed"`
    /// rather than `"active"`.
    pub bg_retired_record: Option<CoordinatorTmuxRecord>,
    /// Durable gatekeeper resolutions keyed by `coordinator_spawn_token`.
    /// Populated by [`CoordinatorUsageRecorder`] from `WorkDb` when `None`.
    /// Remains `None` if unavailable so background resolved counts stay unknown
    /// rather than reporting zero.
    pub bg_resolved_events: Option<HashMap<String, Vec<BgResolvedGatekeeperEvent>>>,
    /// Previously stored `session_id -> spawn_token` mappings for background
    /// coordinator sessions, so completed sessions keep joining their durable
    /// gatekeeper outcomes across rotations and restarts.
    #[builder(default)]
    pub bg_session_spawn_tokens: HashMap<String, String>,
    /// Current wall-clock time (epoch seconds).
    pub now_epoch_s: i64,
}

impl CoordinatorUsageContext {
    fn resolved_claude_config_dir(&self) -> Option<PathBuf> {
        self.claude_config_dir.clone().or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        })
    }
}

/// Latest observed main-session context size for the live coordinator session,
/// keyed by `spawn_token` so readings from an earlier session are never applied
/// to a replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveCoordinatorContextReading {
    pub spawn_token: String,
    pub observed_context_tokens: i64,
}

/// Output of one [`CoordinatorUsageSource::collect`] pass.
#[derive(Debug, Default, Clone)]
pub struct CoordinatorUsageCollection {
    /// Sessions whose slices changed (or were newly discovered) and should be
    /// persisted to `WorkDb`.
    pub snapshots: Vec<CoordinatorSessionSnapshot>,
    /// Session ids that are currently active. Any previously `active` session
    /// in `WorkDb` outside this set is marked `completed` while keeping all of
    /// its stored token counts.
    pub active_session_ids: Vec<String>,
    /// Spawn tokens already backed by a real captured session (even when
    /// unchanged since the last poll), so any prior unmeasured `spawn:<token>`
    /// placeholder can be retired.
    pub covered_spawn_tokens: Vec<String>,
    /// Session ids currently present in the projects directory when the
    /// directory listing succeeded. `None` when the source does not list a
    /// directory or the listing failed, so stale-fact pruning is skipped.
    pub listed_session_ids: Option<Vec<String>>,
    /// Latest observed main-session context for the interactive coordinator.
    pub live_context: Option<LiveCoordinatorContextReading>,
    /// Per-kind listing and active sets. Empty means a single interactive
    /// coordinator lane built from the top-level fields (custom sources).
    pub lanes: Vec<CoordinatorUsageLane>,
}

/// One captured coordinator directory: interactive or background.
#[derive(Debug, Clone)]
pub struct CoordinatorUsageLane {
    pub kind: String,
    pub active_session_ids: Vec<String>,
    pub covered_spawn_tokens: Vec<String>,
    pub listed_session_ids: Option<Vec<String>>,
}

fn recorder_lanes(collection: &CoordinatorUsageCollection) -> Vec<CoordinatorUsageLane> {
    if collection.lanes.is_empty() {
        vec![CoordinatorUsageLane {
            kind: COORDINATOR_USAGE_KIND.to_owned(),
            active_session_ids: collection.active_session_ids.clone(),
            covered_spawn_tokens: collection.covered_spawn_tokens.clone(),
            listed_session_ids: collection.listed_session_ids.clone(),
        }]
    } else {
        collection.lanes.clone()
    }
}

struct PreparedLane {
    kind: String,
    active_sorted: Vec<String>,
    listed_sorted: Option<Vec<String>>,
    covered_spawn_tokens: Vec<String>,
}

#[derive(Clone)]
struct LaneAction {
    kind: String,
    active_sorted: Vec<String>,
    listed_sorted: Option<Vec<String>>,
    mark_inactive: bool,
    prune: bool,
}

/// Small source interface for coordinator token usage.
///
/// Today [`ClaudeTranscriptCoordinatorUsageSource`] reads Claude Code CLI
/// transcripts; the native coordinator chat ACP backend will feed the same
/// [`CoordinatorSessionSnapshot`] / [`CoordinatorUsageSlice`] shape later.
#[async_trait::async_trait]
pub trait CoordinatorUsageSource: Send + Sync {
    fn source_name(&self) -> &'static str;

    async fn collect(&self, context: &CoordinatorUsageContext) -> CoordinatorUsageCollection;

    /// Called with the session ids whose snapshots from the latest `collect`
    /// were durably persisted. A source that skips unchanged sessions must
    /// only treat a snapshot as delivered once it is acknowledged here, so a
    /// failed write is retried on the next pass instead of being stranded.
    async fn acknowledge(&self, _persisted_session_ids: &[String]) {}
}

#[derive(Default)]
struct RecorderBookkeeping {
    last_active_sessions: HashMap<String, Vec<String>>,
    cleared_spawn_tokens: HashSet<String>,
    last_pruned_listed_sessions: HashMap<String, Option<Vec<String>>>,
}

/// Coordinates polling a [`CoordinatorUsageSource`] (or accepting pushed
/// snapshots) and persisting them into [`WorkDb`] without overlapping passes.
pub struct CoordinatorUsageRecorder {
    source: Arc<dyn CoordinatorUsageSource>,
    sync_lock: Mutex<()>,
    last_sync: StdMutex<Option<Instant>>,
    bookkeeping: StdMutex<RecorderBookkeeping>,
    live_context: StdMutex<Option<LiveCoordinatorContextReading>>,
}

impl CoordinatorUsageRecorder {
    pub fn new(source: Arc<dyn CoordinatorUsageSource>) -> Self {
        Self {
            source,
            sync_lock: Mutex::new(()),
            last_sync: StdMutex::new(None),
            bookkeeping: StdMutex::new(RecorderBookkeeping::default()),
            live_context: StdMutex::new(None),
        }
    }

    pub fn for_claude_transcripts() -> Self {
        Self::new(Arc::new(ClaudeTranscriptCoordinatorUsageSource::new()))
    }

    pub fn source_name(&self) -> &'static str {
        self.source.source_name()
    }

    /// Latest observed main-session context size (tokens) for `spawn_token`,
    /// or `None` when no reading has been captured for that session.
    pub fn observed_context_tokens_for(&self, spawn_token: &str) -> Option<i64> {
        let guard = self.live_context.lock().ok()?;
        guard
            .as_ref()
            .filter(|reading| reading.spawn_token == spawn_token)
            .map(|reading| reading.observed_context_tokens)
    }

    /// Run one full incremental sync from the configured source into `work_db`,
    /// waiting for any pass already in flight. Returns the number of slices
    /// persisted.
    pub async fn sync(&self, work_db: &WorkDb, context: &CoordinatorUsageContext) -> Result<usize> {
        let _guard = self.sync_lock.lock().await;
        self.sync_locked(work_db, context).await
    }

    async fn sync_locked(&self, work_db: &WorkDb, context: &CoordinatorUsageContext) -> Result<usize> {
        let enriched;
        let effective_context = if context.bg_working_directory.is_some() && context.bg_resolved_events.is_none() {
            let db = work_db.clone();
            let live_token = context
                .bg_live_record
                .as_ref()
                .or(context.bg_retired_record.as_ref())
                .map(|r| r.spawn_token.clone());
            let caller_tokens = context.bg_session_spawn_tokens.clone();
            let loaded = crate::work::db_diagnostics::spawn_blocking(move || -> Result<_> {
                let mut session_tokens = db.bg_coordinator_session_spawn_tokens()?;
                for (session_id, token) in caller_tokens {
                    session_tokens.entry(session_id).or_insert(token);
                }
                let mut tokens: Vec<String> = session_tokens.values().cloned().collect();
                if let Some(token) = live_token
                    && !token.is_empty()
                {
                    tokens.push(token);
                }
                tokens.sort();
                tokens.dedup();
                let events = db.bg_coordinator_resolved_events_for_tokens(&tokens)?;
                let mut by_token: HashMap<String, Vec<BgResolvedGatekeeperEvent>> = HashMap::new();
                for event in events {
                    by_token.entry(event.spawn_token.clone()).or_default().push(event);
                }
                Ok((session_tokens, by_token))
            })
            .await;
            match loaded {
                Ok(Ok((session_tokens, by_token))) => {
                    let mut ctx = context.clone();
                    ctx.bg_session_spawn_tokens = session_tokens;
                    ctx.bg_resolved_events = Some(by_token);
                    enriched = ctx;
                    &enriched
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "failed to load background coordinator resolved gatekeeper events; leaving counts unknown"
                    );
                    context
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "background coordinator gatekeeper resolution lookup task failed; leaving counts unknown"
                    );
                    context
                }
            }
        } else {
            context
        };

        let collection = self.source.collect(effective_context).await;
        if let Ok(mut live) = self.live_context.lock() {
            *live = collection.live_context.clone();
        }
        let lanes = recorder_lanes(&collection);

        let prepared: Vec<PreparedLane> = lanes
            .into_iter()
            .map(|lane| {
                let mut active_sorted = lane.active_session_ids;
                active_sorted.sort();
                active_sorted.dedup();
                let listed_sorted = lane.listed_session_ids.map(|mut ids| {
                    ids.sort();
                    ids.dedup();
                    ids
                });
                PreparedLane {
                    kind: lane.kind,
                    active_sorted,
                    listed_sorted,
                    covered_spawn_tokens: lane.covered_spawn_tokens,
                }
            })
            .collect();

        let (tokens_to_clear, lane_actions) = {
            let mut guard = self.bookkeeping.lock().expect("recorder bookkeeping poisoned");
            // A transient listing failure can recreate a previously cleared
            // placeholder; allow the next covered pass to clear it again.
            for snapshot in &collection.snapshots {
                if let Some(token) = snapshot.session_id.strip_prefix(COORDINATOR_UNREADABLE_SPAWN_PREFIX) {
                    guard.cleared_spawn_tokens.remove(token);
                }
            }
            let mut tokens = Vec::new();
            for lane in &prepared {
                tokens.extend(
                    lane.covered_spawn_tokens
                        .iter()
                        .filter(|t| !guard.cleared_spawn_tokens.contains(*t))
                        .cloned(),
                );
            }
            tokens.sort();
            tokens.dedup();
            let actions: Vec<LaneAction> = prepared
                .iter()
                .map(|lane| LaneAction {
                    kind: lane.kind.clone(),
                    active_sorted: lane.active_sorted.clone(),
                    listed_sorted: lane.listed_sorted.clone(),
                    mark_inactive: guard.last_active_sessions.get(&lane.kind) != Some(&lane.active_sorted),
                    prune: lane.listed_sorted.is_some()
                        && guard.last_pruned_listed_sessions.get(&lane.kind) != Some(&lane.listed_sorted),
                })
                .collect();
            (tokens, actions)
        };

        let db = work_db.clone();
        let snapshots = collection.snapshots;
        let tokens_for_db = tokens_to_clear.clone();
        let actions_for_db = lane_actions.clone();
        let outcome = crate::work::db_diagnostics::spawn_blocking(move || {
            let mut slices_written = 0usize;
            let mut persisted = Vec::with_capacity(snapshots.len());
            let mut first_error = None;
            // One failing write must not strand the snapshots after it: keep going,
            // and acknowledge only what actually committed.
            for snapshot in &snapshots {
                match db.upsert_coordinator_session_usage(snapshot) {
                    Ok(written) => {
                        slices_written += written;
                        persisted.push(snapshot.session_id.clone());
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id = %snapshot.session_id,
                            error = %format!("{error:#}"),
                            "coordinator usage snapshot not persisted; will retry on the next sync"
                        );
                        first_error.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = first_error {
                return (persisted, Err(error));
            }
            for token in &tokens_for_db {
                if let Err(error) = db.clear_coordinator_spawn_placeholder(token) {
                    return (persisted, Err(error));
                }
            }
            for action in &actions_for_db {
                if action.mark_inactive {
                    let active_refs: Vec<&str> = action.active_sorted.iter().map(String::as_str).collect();
                    if let Err(error) = db.mark_inactive_coordinator_sessions_completed(&action.kind, &active_refs) {
                        return (persisted, Err(error));
                    }
                }
                if action.prune
                    && let Some(listed) = action.listed_sorted.as_ref()
                {
                    let listed_refs: Vec<&str> = listed.iter().map(String::as_str).collect();
                    if let Err(error) = db.prune_stale_coordinator_usage_facts(&action.kind, &listed_refs) {
                        return (persisted, Err(error));
                    }
                }
            }
            (persisted, Ok(slices_written))
        })
        .await
        .map_err(|err| anyhow::anyhow!("coordinator usage sync task failed: {err}"))?;

        let (persisted, result) = outcome;
        self.source.acknowledge(&persisted).await;
        let slices_written = result?;
        if let Ok(mut guard) = self.bookkeeping.lock() {
            for token in tokens_to_clear {
                guard.cleared_spawn_tokens.insert(token);
            }
            for action in lane_actions {
                if action.mark_inactive {
                    guard
                        .last_active_sessions
                        .insert(action.kind.clone(), action.active_sorted);
                }
                if action.prune {
                    guard
                        .last_pruned_listed_sessions
                        .insert(action.kind, action.listed_sorted);
                }
            }
        }
        if let Ok(mut last) = self.last_sync.lock() {
            *last = Some(Instant::now());
        }
        Ok(slices_written)
    }

    /// Sync only if at least `min_interval` has elapsed since the previous
    /// completed sync, and skip (rather than queue behind) a pass that is
    /// already running. Used by background refreshes so repeated requests stay
    /// cheap while always reflecting recent turns.
    pub async fn sync_if_stale(
        &self,
        work_db: &WorkDb,
        context: &CoordinatorUsageContext,
        min_interval: Duration,
    ) -> Result<usize> {
        let fresh = self
            .last_sync
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .is_some_and(|instant| instant.elapsed() < min_interval);
        if fresh {
            return Ok(0);
        }
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Ok(0);
        };
        self.sync_locked(work_db, context).await
    }

    /// Direct push entrypoint for event-driven sources (e.g. a future ACP
    /// `usage_update` handler) that already hold a [`CoordinatorSessionSnapshot`].
    pub fn record_snapshot(&self, work_db: &WorkDb, snapshot: &CoordinatorSessionSnapshot) -> Result<usize> {
        work_db.upsert_coordinator_session_usage(snapshot)
    }
}

/// What a session's last emitted snapshot was built from. A session is
/// re-emitted whenever any part changes.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct EmitKey {
    progress: u64,
    status: String,
    spawn_token: Option<String>,
    launched_model: Option<String>,
    gap: Option<String>,
    inbound_turns_measured: bool,
    resolved_gatekeeper_ids: Vec<String>,
}

/// One transcript file read incrementally into a session accumulator.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TrackedTail {
    path: PathBuf,
    tail: TranscriptTail,
    generation: u64,
    next_value_index: usize,
    last_model: Option<String>,
    last_assistant_ts: Option<i64>,
    last_assistant_id: Option<String>,
    skipped_lines: usize,
    first_skip_error: Option<String>,
    read_error: Option<String>,
    /// A subagent transcript. Its calls, compactions and inbound messages
    /// belong to the subagent's own context, so only its token usage counts
    /// toward the coordinator.
    is_subagent: bool,
}

impl TrackedTail {
    fn new(path: &Path, is_subagent: bool) -> Self {
        Self::builder()
            .path(path.to_owned())
            .tail(TranscriptTail::new(path))
            .generation(0)
            .next_value_index(0)
            .skipped_lines(0)
            .is_subagent(is_subagent)
            .build()
    }
}

/// Everything known about one coordinator session, kept across polls so each
/// pass reads only the bytes appended since the previous one.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct SessionCapture {
    parent: TrackedTail,
    subagents: BTreeMap<PathBuf, TrackedTail>,
    acc: SessionTranscriptAccumulator,
    dirty: DirtyFacts,
    progress: u64,
    acknowledged: Option<EmitKey>,
    count_transcript_inbound: bool,
}

/// Outcome of polling one session.
enum PollOutcome {
    Applied,
    /// A transcript was truncated or replaced: everything folded so far
    /// belongs to an obsolete generation and the session must be re-read.
    Rebuild,
}

impl SessionCapture {
    fn new(parent_path: &Path, count_transcript_inbound: bool) -> Self {
        Self {
            parent: TrackedTail::new(parent_path, false),
            subagents: BTreeMap::new(),
            acc: SessionTranscriptAccumulator::default(),
            dirty: DirtyFacts::default(),
            progress: 0,
            acknowledged: None,
            count_transcript_inbound,
        }
    }

    async fn poll(&mut self, subagent_paths: &[PathBuf], fallback_ts: i64) -> PollOutcome {
        // Re-read the remaining sources once when a tracked subagent disappears.
        // The complete fact inventory lets storage mark only its old buckets as
        // missing, just as it does after a recorder restart.
        if self.subagents.keys().any(|path| !path.exists()) {
            return PollOutcome::Rebuild;
        }
        // Subagents first, parent last, so a shared message.id keeps the
        // parent's record if timestamps tie.
        for path in subagent_paths {
            self.subagents
                .entry(path.clone())
                .or_insert_with(|| TrackedTail::new(path, true));
        }
        let paths: Vec<PathBuf> = self.subagents.keys().cloned().collect();
        for path in paths {
            if let Some(tracked) = self.subagents.get_mut(&path)
                && matches!(
                    poll_tracked(
                        tracked,
                        &mut self.acc,
                        &mut self.dirty,
                        &mut self.progress,
                        fallback_ts,
                        self.count_transcript_inbound,
                    )
                    .await,
                    PollOutcome::Rebuild
                )
            {
                return PollOutcome::Rebuild;
            }
        }
        poll_tracked(
            &mut self.parent,
            &mut self.acc,
            &mut self.dirty,
            &mut self.progress,
            fallback_ts,
            self.count_transcript_inbound,
        )
        .await
    }

    fn skipped_lines(&self) -> usize {
        self.parent.skipped_lines + self.subagents.values().map(|t| t.skipped_lines).sum::<usize>()
    }

    /// Why this session's capture is incomplete, or `None` when every file was
    /// read in full.
    fn gap_reason(&self, subagent_dir_error: Option<&str>) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(error) = subagent_dir_error {
            parts.push(format!("Coordinator {}", lower_first(error)));
        }
        if let Some(error) = &self.parent.read_error {
            parts.push(format!(
                "Coordinator transcript unreadable ({}): {error}",
                self.parent.path.display()
            ));
        }
        for tracked in self.subagents.values() {
            if let Some(error) = &tracked.read_error {
                parts.push(format!(
                    "Coordinator subagent transcript unreadable ({}): {error}",
                    tracked.path.display()
                ));
            }
        }
        let skipped = self.skipped_lines();
        if skipped > 0 {
            let first = std::iter::once(&self.parent)
                .chain(self.subagents.values())
                .find_map(|tracked| tracked.first_skip_error.as_deref())
                .unwrap_or("unknown error");
            parts.push(format!(
                "{skipped} malformed transcript line(s) skipped (first: {first})"
            ));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

async fn poll_tracked(
    tracked: &mut TrackedTail,
    acc: &mut SessionTranscriptAccumulator,
    dirty: &mut DirtyFacts,
    progress: &mut u64,
    fallback_ts: i64,
    count_transcript_inbound: bool,
) -> PollOutcome {
    if !tracked.path.exists() {
        tracked.read_error = Some("previously observed transcript is missing".into());
        return PollOutcome::Applied;
    }
    match tracked.tail.poll_lenient().await {
        Ok(poll) => {
            tracked.read_error = None;
            if tracked.tail.generation() != tracked.generation {
                return PollOutcome::Rebuild;
            }
            tracked.skipped_lines += poll.skipped_lines;
            if tracked.first_skip_error.is_none() {
                tracked.first_skip_error = poll.first_skip_error;
            }
            *progress += poll.skipped_lines as u64;
            let file_key = tracked.path.to_string_lossy().into_owned();
            for value in &poll.values {
                if let Some(fact) = acc.ingest_value(
                    &file_key,
                    tracked.next_value_index,
                    value,
                    fallback_ts,
                    tracked,
                    count_transcript_inbound,
                ) {
                    dirty.insert(fact);
                    *progress += 1;
                }
                tracked.next_value_index += 1;
            }
        }
        Err(error) => {
            tracked.read_error = Some(error.to_string());
        }
    }
    PollOutcome::Applied
}

#[derive(Default)]
struct SourceState {
    sessions: HashMap<String, SessionCapture>,
    /// Keys of the snapshots handed out by the latest `collect`, moved to the
    /// session's `acknowledged` key once the write commits.
    pending: HashMap<String, (String, EmitKey)>,
}

/// Reads coordinator session usage from Claude Code's project transcript
/// directory (`~/.claude/projects/<encoded-cwd>/*.jsonl` plus sibling
/// `<session_id>/subagents/*.jsonl`).
#[derive(Default)]
pub struct ClaudeTranscriptCoordinatorUsageSource {
    state: Mutex<SourceState>,
}

impl ClaudeTranscriptCoordinatorUsageSource {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl CoordinatorUsageSource for ClaudeTranscriptCoordinatorUsageSource {
    fn source_name(&self) -> &'static str {
        CLAUDE_TRANSCRIPT_SOURCE
    }

    async fn acknowledge(&self, persisted_session_ids: &[String]) {
        let mut state = self.state.lock().await;
        for session_id in persisted_session_ids {
            if let Some((kind, key)) = state.pending.remove(session_id)
                && let Some(capture) = state.sessions.get_mut(&session_capture_key(&kind, session_id))
            {
                capture.acknowledged = Some(key);
                capture.dirty.clear();
            }
        }
        state.pending.clear();
    }

    async fn collect(&self, context: &CoordinatorUsageContext) -> CoordinatorUsageCollection {
        {
            let mut state = self.state.lock().await;
            state.pending.clear();
        }
        let mut collection = CoordinatorUsageCollection::default();
        let mut lanes = Vec::new();
        if let Some(working_dir) = &context.working_directory {
            let interactive = self
                .collect_lane(
                    COORDINATOR_USAGE_KIND,
                    working_dir,
                    context.live_record.as_ref(),
                    true,
                    context,
                )
                .await;
            lanes.push(lane_from(&interactive, COORDINATOR_USAGE_KIND));
            collection.listed_session_ids = interactive.listed_session_ids;
            collection.live_context = interactive.live_context;
            collection.snapshots.extend(interactive.snapshots);
            collection.active_session_ids.extend(interactive.active_session_ids);
            collection.covered_spawn_tokens.extend(interactive.covered_spawn_tokens);
        }
        if let Some(bg_dir) = &context.bg_working_directory {
            let (bg_record, bg_record_is_active) =
                match (context.bg_live_record.as_ref(), context.bg_retired_record.as_ref()) {
                    (Some(record), _) => (Some(record), true),
                    (None, Some(record)) => (Some(record), false),
                    (None, None) => (None, false),
                };
            let bg = self
                .collect_lane(
                    BG_COORDINATOR_USAGE_KIND,
                    bg_dir,
                    bg_record,
                    bg_record_is_active,
                    context,
                )
                .await;
            lanes.push(lane_from(&bg, BG_COORDINATOR_USAGE_KIND));
            collection.snapshots.extend(bg.snapshots);
            collection.active_session_ids.extend(bg.active_session_ids);
            collection.covered_spawn_tokens.extend(bg.covered_spawn_tokens);
            // Keep top-level `listed_session_ids` as the interactive listing only;
            // the recorder prunes from `lanes` so a failed listing cannot complete
            // or delete the other kind.
        }
        collection.lanes = lanes;
        collection
    }
}

impl ClaudeTranscriptCoordinatorUsageSource {
    async fn collect_lane(
        &self,
        kind: &str,
        working_directory: &Path,
        record: Option<&CoordinatorTmuxRecord>,
        record_is_active: bool,
        context: &CoordinatorUsageContext,
    ) -> CoordinatorUsageCollection {
        let mut collection = CoordinatorUsageCollection::default();
        let launched_model = record
            .map(|r| r.model.trim())
            .filter(|m| !m.is_empty())
            .map(str::to_owned);

        let Some(config_dir) = context.resolved_claude_config_dir() else {
            if let Some(rec) = record {
                emit_unmeasured_spawn_placeholder(
                    &mut collection,
                    rec,
                    kind,
                    launched_model.as_deref(),
                    record_is_active,
                    context.now_epoch_s,
                    "Claude config directory is unavailable".to_owned(),
                );
            }
            return collection;
        };

        let projects_dir = transcript_projects_dir_in_config(&config_dir, working_directory);
        let session_files = match list_session_transcripts(&projects_dir).await {
            Ok(files) => files,
            Err(ListSessionsError::NotFound) => {
                if let Some(rec) = record {
                    emit_unmeasured_spawn_placeholder(
                        &mut collection,
                        rec,
                        kind,
                        launched_model.as_deref(),
                        record_is_active,
                        context.now_epoch_s,
                        format!(
                            "Coordinator transcript directory not found ({})",
                            projects_dir.display()
                        ),
                    );
                }
                return collection;
            }
            Err(ListSessionsError::Unreadable(reason)) => {
                if let Some(rec) = record {
                    emit_unmeasured_spawn_placeholder(
                        &mut collection,
                        rec,
                        kind,
                        launched_model.as_deref(),
                        record_is_active,
                        context.now_epoch_s,
                        reason,
                    );
                }
                return collection;
            }
        };

        // Pick which transcript (if any) belongs to the stored coordinator
        // generation: the newest one created at or after that generation's
        // launch. Creation time, not modification time, so the outgoing
        // session of a handoff (which can still be flushing its last lines
        // when the replacement is spawned) is never mistaken for the new one.
        let matched_transcript_path = record.and_then(|rec| {
            let spawned_at = rec.spawned_at.unwrap_or(0);
            session_files
                .iter()
                .filter(|entry| match entry.created_epoch_s {
                    Some(created) => created >= spawned_at.saturating_sub(2),
                    None => entry.mtime_epoch_s.unwrap_or(0) >= spawned_at,
                })
                .max_by(|a, b| a.mtime_epoch_s.cmp(&b.mtime_epoch_s).then_with(|| a.path.cmp(&b.path)))
                .map(|entry| entry.path.clone())
        });

        let mut state = self.state.lock().await;
        let present: HashSet<String> = session_files
            .iter()
            .filter_map(|entry| entry.path.file_stem().and_then(|s| s.to_str()).map(str::to_owned))
            .collect();
        collection.listed_session_ids = Some(present.iter().cloned().collect());
        let kind_prefix = format!("{kind}:");
        state.sessions.retain(|key, _| {
            key.strip_prefix(&kind_prefix)
                .is_none_or(|session_id| present.contains(session_id))
        });
        let mut record_covered = false;

        let is_bg_lane = kind == BG_COORDINATOR_USAGE_KIND;
        for entry in &session_files {
            let Some(session_id) = entry
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let capture_key = session_capture_key(kind, session_id);
            let is_matched_record = matched_transcript_path.as_deref() == Some(entry.path.as_path());
            let is_active = is_matched_record && record_is_active;
            let status = if is_active { "active" } else { "completed" }.to_owned();
            let spawn_token = is_matched_record
                .then(|| record.map(|r| r.spawn_token.clone()))
                .flatten()
                .or_else(|| {
                    is_bg_lane
                        .then(|| context.bg_session_spawn_tokens.get(session_id).cloned())
                        .flatten()
                });
            let session_launched_model = if is_matched_record {
                launched_model.clone()
            } else {
                None
            };
            if is_active {
                collection.active_session_ids.push(session_id.to_owned());
            }
            if is_matched_record && let Some(token) = &spawn_token {
                collection.covered_spawn_tokens.push(token.clone());
                record_covered = true;
            }

            let (subagent_paths, subagent_dir_error) = match enumerate_subagent_transcripts(&entry.path).await {
                Ok(paths) => (paths, None),
                Err(reason) => (Vec::new(), Some(reason)),
            };
            let fallback_ts = entry.mtime_epoch_s.unwrap_or(context.now_epoch_s);

            let count_transcript_inbound = !is_bg_lane;
            let mut capture = state
                .sessions
                .remove(&capture_key)
                .unwrap_or_else(|| SessionCapture::new(&entry.path, count_transcript_inbound));
            if matches!(capture.poll(&subagent_paths, fallback_ts).await, PollOutcome::Rebuild) {
                capture = SessionCapture::new(&entry.path, count_transcript_inbound);
                capture.poll(&subagent_paths, fallback_ts).await;
            }

            let bg_events: Option<&[BgResolvedGatekeeperEvent]> = if is_bg_lane {
                match (&spawn_token, &context.bg_resolved_events) {
                    (Some(token), Some(by_token)) => Some(by_token.get(token).map(Vec::as_slice).unwrap_or(&[])),
                    _ => None,
                }
            } else {
                None
            };
            let inbound_turns_measured = !is_bg_lane || bg_events.is_some();
            let mut resolved_gatekeeper_ids: Vec<String> = bg_events
                .unwrap_or(&[])
                .iter()
                .map(|event| event.event_id.clone())
                .collect();
            resolved_gatekeeper_ids.sort();
            resolved_gatekeeper_ids.dedup();

            if is_active
                && !is_bg_lane
                && let Some(token) = spawn_token.as_ref()
                && let Some(observed_context_tokens) = capture.acc.latest_observed_context_tokens()
            {
                collection.live_context = Some(LiveCoordinatorContextReading {
                    spawn_token: token.clone(),
                    observed_context_tokens,
                });
            }

            let gap = capture.gap_reason(subagent_dir_error.as_deref());
            let key = EmitKey {
                progress: capture.progress,
                status: status.clone(),
                spawn_token: spawn_token.clone(),
                launched_model: session_launched_model.clone(),
                gap: gap.clone(),
                inbound_turns_measured,
                resolved_gatekeeper_ids,
            };
            if capture.acknowledged.as_ref() != Some(&key) {
                let facts_complete = capture.acknowledged.is_none();
                let snapshot = build_snapshot(
                    SnapshotInput::builder()
                        .kind(kind)
                        .session_id(session_id)
                        .status(&status)
                        .maybe_spawn_token(spawn_token.as_deref())
                        .maybe_launched_model(session_launched_model.as_deref())
                        .fallback_ts(fallback_ts)
                        .maybe_gap(gap.as_deref())
                        .maybe_experiment_arms(
                            is_matched_record
                                .then(|| record.and_then(|r| r.experiment_arms.clone()))
                                .flatten(),
                        )
                        .inbound_turns_measured(inbound_turns_measured)
                        .build(),
                    &capture.acc,
                    facts_complete,
                    &capture.dirty,
                    bg_events.unwrap_or(&[]),
                );
                collection.snapshots.push(snapshot);
                state.pending.insert(session_id.to_owned(), (kind.to_owned(), key));
            }
            state.sessions.insert(capture_key, capture);
        }

        if let Some(rec) = record
            && !record_covered
        {
            emit_unmeasured_spawn_placeholder(
                &mut collection,
                rec,
                kind,
                launched_model.as_deref(),
                record_is_active,
                context.now_epoch_s,
                format!("Coordinator transcript not found in {}", projects_dir.display()),
            );
        }

        collection
    }
}

fn session_capture_key(kind: &str, session_id: &str) -> String {
    format!("{kind}:{session_id}")
}

fn lane_from(collection: &CoordinatorUsageCollection, kind: &str) -> CoordinatorUsageLane {
    CoordinatorUsageLane {
        kind: kind.to_owned(),
        active_session_ids: collection.active_session_ids.clone(),
        covered_spawn_tokens: collection.covered_spawn_tokens.clone(),
        listed_session_ids: collection.listed_session_ids.clone(),
    }
}

fn emit_unmeasured_spawn_placeholder(
    collection: &mut CoordinatorUsageCollection,
    rec: &CoordinatorTmuxRecord,
    kind: &str,
    launched_model: Option<&str>,
    is_active: bool,
    now_epoch_s: i64,
    reason: String,
) {
    let session_id = format!("{COORDINATOR_UNREADABLE_SPAWN_PREFIX}{}", rec.spawn_token);
    let ts = rec.spawned_at.unwrap_or(now_epoch_s);
    let status = if is_active { "active" } else { "completed" };
    if is_active {
        collection.active_session_ids.push(session_id.clone());
    }
    collection.snapshots.push(
        CoordinatorSessionSnapshot::builder()
            .session_id(session_id.clone())
            .kind(kind)
            .spawn_token(rec.spawn_token.clone())
            .maybe_experiment_arms(rec.experiment_arms.clone())
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .kind(kind)
                    .session_id(session_id)
                    .spawn_token(rec.spawn_token.clone())
                    .source(CLAUDE_TRANSCRIPT_SOURCE)
                    .driver(DRIVER_SLUG_CLAUDE)
                    .maybe_launched_model(launched_model.map(str::to_owned))
                    .status(status)
                    .bucket_start_epoch_s(hour_bucket(ts))
                    .first_event_at(ts)
                    .last_event_at(ts)
                    .usage_unavailable(reason)
                    .build(),
            ])
            .full_replacement(true)
            .build(),
    );
}

struct SessionTranscriptFile {
    path: PathBuf,
    mtime_epoch_s: Option<i64>,
    created_epoch_s: Option<i64>,
}

enum ListSessionsError {
    NotFound,
    Unreadable(String),
}

async fn list_session_transcripts(
    projects_dir: &Path,
) -> std::result::Result<Vec<SessionTranscriptFile>, ListSessionsError> {
    let mut entries = match tokio::fs::read_dir(projects_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(ListSessionsError::NotFound),
        Err(error) => {
            return Err(ListSessionsError::Unreadable(format!(
                "Coordinator transcript directory unreadable ({}): {error}",
                projects_dir.display()
            )));
        }
    };
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        ListSessionsError::Unreadable(format!(
            "Coordinator transcript directory unreadable ({}): {error}",
            projects_dir.display()
        ))
    })? {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if file_type.is_dir() {
            continue;
        }
        let metadata = tokio::fs::metadata(&path).await.ok();
        let mtime_epoch_s = metadata
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .and_then(system_time_epoch_s);
        let created_epoch_s = metadata
            .as_ref()
            .and_then(|meta| meta.created().ok())
            .and_then(system_time_epoch_s);
        files.push(SessionTranscriptFile {
            path,
            mtime_epoch_s,
            created_epoch_s,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn system_time_epoch_s(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
}

fn hour_bucket(ts: i64) -> i64 {
    ts.div_euclid(HOUR_SECS) * HOUR_SECS
}

#[derive(bon::Builder)]
struct SnapshotInput<'a> {
    kind: &'a str,
    session_id: &'a str,
    status: &'a str,
    spawn_token: Option<&'a str>,
    launched_model: Option<&'a str>,
    fallback_ts: i64,
    gap: Option<&'a str>,
    experiment_arms: Option<String>,
    /// Whether `inbound_turns` is measured for this session (true for
    /// interactive transcripts and for background sessions with a known
    /// `spawn_token` and durable gatekeeper resolution lookup; false when
    /// unknown so message facts emit `None` rather than `0`).
    #[builder(default = true)]
    inbound_turns_measured: bool,
}

/// What the transcript showed about one assistant message as a model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallObservation {
    /// Not a call of the coordinator's own context: a subagent's record, a
    /// sidechain record, or a synthesized one.
    NotACall,
    /// A call whose record carried no `usage` object: it happened, its prompt
    /// size is unknown, and it must not erase a size seen on another chunk.
    Reserved,
    /// A call whose record carried `usage`. The prompt size is `None` when a
    /// token class was missing from it.
    Observed(Option<i64>),
}

impl CallObservation {
    /// Folds a later chunk of the same message in, with the same rules the
    /// worker context shape applies to a repeated message id.
    fn merge(&mut self, later: Self) {
        match later {
            Self::NotACall => {}
            Self::Reserved => {
                if *self == Self::NotACall {
                    *self = Self::Reserved;
                }
            }
            Self::Observed(_) => *self = later,
        }
    }
}

#[derive(Debug, Clone)]
struct MessageUsageRecord {
    timestamp_epoch_s: i64,
    model: Option<String>,
    usage: Option<MessageUsage>,
    call: CallObservation,
    /// Monotonic sequence assigned when this message first appeared as a
    /// main-session model call, used to identify the latest observed context
    /// size across turns (including drops after compaction).
    main_call_order: Option<u64>,
}

/// A point event read from the coordinator's own transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    /// A `compact_boundary` record.
    Compaction,
    /// A turn started by a message delivered to the coordinator rather than
    /// typed by the user.
    InboundTurn,
}

#[derive(Debug, Clone)]
struct EventRecord {
    kind: EventKind,
    timestamp_epoch_s: i64,
    model: Option<String>,
}

#[derive(Debug, Clone)]
struct DurationRecord {
    assistant_message_id: Option<String>,
    timestamp_epoch_s: i64,
    model: Option<String>,
    duration_ms: i64,
}

enum DirtyFact {
    Message(String),
    Duration(String),
    Event(String),
}

/// Facts whose stored value changed since the last acknowledged snapshot.
#[derive(Default)]
struct DirtyFacts {
    messages: HashSet<String>,
    durations: HashSet<String>,
    events: HashSet<String>,
}

impl DirtyFacts {
    fn insert(&mut self, fact: DirtyFact) {
        match fact {
            DirtyFact::Message(id) => self.messages.insert(id),
            DirtyFact::Duration(id) => self.durations.insert(id),
            DirtyFact::Event(id) => self.events.insert(id),
        };
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.durations.clear();
        self.events.clear();
    }
}

#[derive(Default)]
struct SessionTranscriptAccumulator {
    messages: HashMap<String, MessageUsageRecord>,
    durations: HashMap<String, DurationRecord>,
    events: HashMap<String, EventRecord>,
    next_main_call_order: u64,
}

impl SessionTranscriptAccumulator {
    /// Latest observed main-session context size (tokens) for this session.
    ///
    /// Ignores subagent and sidechain calls (`CallObservation::NotACall`) and
    /// calls without usage, returning the most recent main-session call's
    /// prompt size so a compaction drop is reflected immediately.
    fn latest_observed_context_tokens(&self) -> Option<i64> {
        self.messages
            .values()
            .filter_map(|msg| match (msg.main_call_order, msg.call) {
                (Some(order), CallObservation::Observed(Some(tokens))) => Some((order, tokens)),
                _ => None,
            })
            .max_by_key(|(order, _)| *order)
            .map(|(_, tokens)| tokens)
    }
}

/// Whether a record is a turn started by a message delivered to the
/// coordinator (another session, or the engine) rather than typed by the user.
///
/// Claude Code tags such a turn's `user` record with `origin.kind == "peer"`;
/// the user's own turns say `human`, and task notifications say
/// `task-notification`. Only the coordinator's own transcript counts: a
/// subagent's inbound messages are its own. Releases that predate the tag leave
/// no origin, so their deliveries cannot be told from typed turns.
fn is_inbound_turn(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("user")
        && value.get("isSidechain").and_then(Value::as_bool) != Some(true)
        && value
            .get("origin")
            .and_then(|origin| origin.get("kind"))
            .and_then(Value::as_str)
            == Some("peer")
}

impl SessionTranscriptAccumulator {
    fn parent_model_for_bucket(&self, bucket_start: i64) -> Option<String> {
        self.messages
            .values()
            .filter(|msg| {
                msg.call != CallObservation::NotACall
                    && hour_bucket(msg.timestamp_epoch_s) == bucket_start
                    && msg.model.is_some()
            })
            .max_by_key(|msg| msg.timestamp_epoch_s)
            .and_then(|msg| msg.model.clone())
    }

    fn ingest_value(
        &mut self,
        file_key: &str,
        value_idx: usize,
        value: &Value,
        fallback_ts: i64,
        tracked: &mut TrackedTail,
        count_transcript_inbound: bool,
    ) -> Option<DirtyFact> {
        if !tracked.is_subagent {
            let kind = claude_compact_boundary_uuid(value)
                .map(|uuid| (EventKind::Compaction, uuid))
                .or_else(|| {
                    (count_transcript_inbound && is_inbound_turn(value))
                        .then(|| (EventKind::InboundTurn, uuid_of(value)))
                });
            if let Some((kind, uuid)) = kind {
                let key = uuid
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("anon:{file_key}:{value_idx}"));
                let timestamp_epoch_s = record_timestamp(value)
                    .or(tracked.last_assistant_ts)
                    .unwrap_or(fallback_ts);
                self.events.insert(
                    key.clone(),
                    EventRecord {
                        kind,
                        timestamp_epoch_s,
                        model: tracked.last_model.clone(),
                    },
                );
                return Some(DirtyFact::Event(key));
            }
        }
        match decode_claude_record(value) {
            Some(ClaudeRecord::Assistant {
                message_id,
                timestamp,
                model,
                usage,
            }) => {
                let timestamp_epoch_s = timestamp.unwrap_or(fallback_ts);
                let call = match claude_main_call(value) {
                    Some(_) if tracked.is_subagent => CallObservation::NotACall,
                    Some(call) if call.has_usage() => CallObservation::Observed(call.context_tokens()),
                    Some(_) => CallObservation::Reserved,
                    None => CallObservation::NotACall,
                };
                let existing = self
                    .messages
                    .entry(message_id.clone())
                    .or_insert_with(|| MessageUsageRecord {
                        timestamp_epoch_s,
                        model: None,
                        usage: None,
                        call: CallObservation::NotACall,
                        main_call_order: None,
                    });
                if matches!(call, CallObservation::Observed(_) | CallObservation::Reserved)
                    && existing.main_call_order.is_none()
                {
                    self.next_main_call_order += 1;
                    existing.main_call_order = Some(self.next_main_call_order);
                }
                existing.call.merge(call);
                existing.timestamp_epoch_s = existing.timestamp_epoch_s.min(timestamp_epoch_s);
                merge_claude_chunk(&mut existing.usage, usage);
                if let Some(model) = model {
                    existing.model = Some(model);
                }
                tracked.last_assistant_id = Some(message_id.clone());
                if let Some(model) = &existing.model {
                    tracked.last_model = Some(model.clone());
                }
                tracked.last_assistant_ts = Some(existing.timestamp_epoch_s);
                Some(DirtyFact::Message(message_id))
            }
            Some(ClaudeRecord::TurnDuration {
                key,
                timestamp,
                duration_ms,
            }) => {
                let key = key
                    .map(|key| format!("uuid:{key}"))
                    .unwrap_or_else(|| format!("anon:{file_key}:{value_idx}"));
                self.durations.insert(
                    key.clone(),
                    DurationRecord {
                        assistant_message_id: tracked.last_assistant_id.clone(),
                        timestamp_epoch_s: tracked.last_assistant_ts.or(timestamp).unwrap_or(fallback_ts),
                        model: tracked.last_model.clone(),
                        duration_ms,
                    },
                );
                Some(DirtyFact::Duration(key))
            }
            None => None,
        }
    }
}

fn uuid_of(value: &Value) -> Option<&str> {
    value
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|uuid| !uuid.is_empty())
}

fn record_timestamp(value: &Value) -> Option<i64> {
    value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(boss_engine_utils::iso8601::parse_iso8601_lenient)
}

/// An unmeasured stand-in slice for a session whose read produced no usage.
fn unmeasured_slice(input: &SnapshotInput<'_>, reason: String) -> CoordinatorUsageSlice {
    CoordinatorUsageSlice::builder()
        .kind(input.kind)
        .session_id(input.session_id)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .source(CLAUDE_TRANSCRIPT_SOURCE)
        .driver(DRIVER_SLUG_CLAUDE)
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .bucket_start_epoch_s(hour_bucket(input.fallback_ts))
        .first_event_at(input.fallback_ts)
        .last_event_at(input.fallback_ts)
        .usage_unavailable(reason)
        .build()
}

fn message_fact_slice(input: &SnapshotInput<'_>, msg: &MessageUsageRecord) -> CoordinatorUsageSlice {
    let bucket_start = hour_bucket(msg.timestamp_epoch_s);
    let usage = msg.usage.as_ref();
    let slice_unavailable = if usage.is_some() {
        None
    } else {
        Some(
            input
                .gap
                .map(str::to_owned)
                .unwrap_or_else(|| "Coordinator transcript contains no token usage records".to_owned()),
        )
    };
    // A record that is not a call of the coordinator's own context (a
    // subagent's, a sidechain's, a synthesized one) has no prompt of its own and
    // leaves the peak alone: zero is neutral under `max`. A call whose prompt
    // size the transcript does not give makes the peak unknown instead, never
    // zero, exactly as it does for a worker run.
    let (peak_context_tokens, context_unknown) = match msg.call {
        CallObservation::NotACall => (Some(0), false),
        CallObservation::Observed(Some(tokens)) => (Some(tokens), false),
        CallObservation::Observed(None) | CallObservation::Reserved => (None, true),
    };
    CoordinatorUsageSlice::builder()
        .kind(input.kind)
        .session_id(input.session_id)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .source(CLAUDE_TRANSCRIPT_SOURCE)
        .driver(DRIVER_SLUG_CLAUDE)
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .bucket_start_epoch_s(bucket_start)
        .first_event_at(msg.timestamp_epoch_s)
        .last_event_at(msg.timestamp_epoch_s)
        .maybe_model(msg.model.clone())
        .maybe_input_tokens(usage.map(|u| u.input_tokens))
        .maybe_output_tokens(usage.map(|u| u.output_tokens))
        .maybe_cache_creation_tokens(usage.and_then(|u| u.cache_creation_tokens))
        .maybe_cache_creation_5m_tokens(
            usage.and_then(|u| u.cache_creation_ttl_split_known.then_some(u.cache_creation_5m_tokens)),
        )
        .maybe_cache_creation_1h_tokens(
            usage.and_then(|u| u.cache_creation_ttl_split_known.then_some(u.cache_creation_1h_tokens)),
        )
        .maybe_cache_read_tokens(usage.map(|u| u.cache_read_tokens))
        .rounds(1)
        .maybe_usage_unavailable(slice_unavailable)
        .maybe_peak_context_tokens(peak_context_tokens)
        .context_unknown(context_unknown)
        // A message is an observation of a call, so it measures zero
        // compactions and (when inbound/resolved counts are known for this
        // session) zero inbound turns; the events themselves are separate
        // facts. Zero is a measured figure, not a missing one.
        .compactions(0)
        .maybe_inbound_turns(input.inbound_turns_measured.then_some(0))
        .build()
}

fn duration_fact_slice(input: &SnapshotInput<'_>, dur: &DurationRecord) -> CoordinatorUsageSlice {
    let bucket_start = hour_bucket(dur.timestamp_epoch_s);
    CoordinatorUsageSlice::builder()
        .maybe_assistant_message_id(dur.assistant_message_id.clone())
        .kind(input.kind)
        .session_id(input.session_id)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .source(CLAUDE_TRANSCRIPT_SOURCE)
        .driver(DRIVER_SLUG_CLAUDE)
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .bucket_start_epoch_s(bucket_start)
        .first_event_at(dur.timestamp_epoch_s)
        .last_event_at(dur.timestamp_epoch_s)
        .maybe_model(dur.model.clone())
        .agent_active_ms(dur.duration_ms)
        .build()
}

/// A compaction or an inbound turn, counted in the hour it happened. It carries
/// no tokens and no rounds: it adds one to its own counter and nothing else.
fn event_fact_slice(input: &SnapshotInput<'_>, event: &EventRecord) -> CoordinatorUsageSlice {
    let (compactions, inbound_turns) = match event.kind {
        EventKind::Compaction => (1, 0),
        EventKind::InboundTurn => (0, 1),
    };
    CoordinatorUsageSlice::builder()
        .kind(input.kind)
        .session_id(input.session_id)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .source(CLAUDE_TRANSCRIPT_SOURCE)
        .driver(DRIVER_SLUG_CLAUDE)
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .bucket_start_epoch_s(hour_bucket(event.timestamp_epoch_s))
        .first_event_at(event.timestamp_epoch_s)
        .last_event_at(event.timestamp_epoch_s)
        .maybe_model(event.model.clone())
        .compactions(compactions)
        .inbound_turns(inbound_turns)
        .build()
}

/// One durable gatekeeper resolution by the background coordinator, counted in
/// the UTC hour it resolved. Deduplicated by `gatekeeper:<event_id>` in
/// `coordinator_usage_facts`.
fn gatekeeper_fact_slice(
    input: &SnapshotInput<'_>,
    event: &BgResolvedGatekeeperEvent,
    model: Option<String>,
) -> CoordinatorUsageSlice {
    CoordinatorUsageSlice::builder()
        .kind(input.kind)
        .session_id(input.session_id)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .source(CLAUDE_TRANSCRIPT_SOURCE)
        .driver(DRIVER_SLUG_CLAUDE)
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .bucket_start_epoch_s(hour_bucket(event.resolved_at_epoch_s))
        .first_event_at(event.resolved_at_epoch_s)
        .last_event_at(event.resolved_at_epoch_s)
        .maybe_model(model)
        .compactions(0)
        .inbound_turns(1)
        .build()
}

fn build_snapshot(
    input: SnapshotInput<'_>,
    acc: &SessionTranscriptAccumulator,
    facts_complete: bool,
    dirty: &DirtyFacts,
    bg_events: &[BgResolvedGatekeeperEvent],
) -> CoordinatorSessionSnapshot {
    let mut facts = BTreeMap::new();
    if facts_complete {
        for (key, message) in &acc.messages {
            facts.insert(format!("message:{key}"), message_fact_slice(&input, message));
        }
        for (key, duration) in &acc.durations {
            facts.insert(format!("duration:{key}"), duration_fact_slice(&input, duration));
        }
        for (key, event) in &acc.events {
            facts.insert(format!("event:{key}"), event_fact_slice(&input, event));
        }
    } else {
        for key in &dirty.messages {
            if let Some(message) = acc.messages.get(key) {
                facts.insert(format!("message:{key}"), message_fact_slice(&input, message));
            }
        }
        for key in &dirty.durations {
            if let Some(duration) = acc.durations.get(key) {
                facts.insert(format!("duration:{key}"), duration_fact_slice(&input, duration));
            }
        }
        for key in &dirty.events {
            if let Some(event) = acc.events.get(key) {
                facts.insert(format!("event:{key}"), event_fact_slice(&input, event));
            }
        }
    }
    for event in bg_events {
        let model = acc.parent_model_for_bucket(hour_bucket(event.resolved_at_epoch_s));
        facts.insert(
            format!("gatekeeper:{}", event.event_id),
            gatekeeper_fact_slice(&input, event, model),
        );
    }

    let slices = if acc.messages.is_empty() && acc.durations.is_empty() && acc.events.is_empty() && bg_events.is_empty()
    {
        let reason = input
            .gap
            .map(str::to_owned)
            .unwrap_or_else(|| "Coordinator transcript contains no token usage records".to_owned());
        vec![unmeasured_slice(&input, reason)]
    } else {
        Vec::new()
    };

    CoordinatorSessionSnapshot::builder()
        .session_id(input.session_id)
        .kind(input.kind)
        .maybe_spawn_token(input.spawn_token.map(str::to_owned))
        .maybe_launched_model(input.launched_model.map(str::to_owned))
        .status(input.status)
        .slices(slices)
        .full_replacement(false)
        .maybe_capture_gap(input.gap.map(str::to_owned))
        .maybe_experiment_arms(input.experiment_arms.clone())
        .facts(facts)
        .facts_complete(facts_complete)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::COORDINATOR_USAGE_KIND;
    use tempfile::TempDir;

    pub(super) fn live_record(token: &str, model: &str, spawned_at: i64) -> CoordinatorTmuxRecord {
        CoordinatorTmuxRecord::builder()
            .session_name("boss-coordinator")
            .spawn_token(token)
            .spawn_state("created")
            .model(model)
            .spawned_at(spawned_at)
            .build()
    }

    pub(super) fn setup_projects_dir(dir: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let working_dir = dir.path().join("boss-session");
        let claude_config = dir.path().join("claude-config");
        let projects_dir = transcript_projects_dir_in_config(&claude_config, &working_dir);
        std::fs::create_dir_all(&working_dir).unwrap();
        std::fs::create_dir_all(&projects_dir).unwrap();
        (working_dir, claude_config, projects_dir)
    }

    #[tokio::test]
    async fn captures_parent_and_subagents_per_hour_and_model_without_double_counting() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);

        // Hour 1: 2026-11-25T10:00:00Z = 1795600800
        // Hour 2: 2026-11-25T11:00:00Z = 1795604400
        let parent_path = projects_dir.join("sess-alpha.jsonl");
        let subagents_dir = projects_dir.join("sess-alpha").join("subagents");
        std::fs::create_dir_all(&subagents_dir).unwrap();

        std::fs::write(
            &parent_path,
            concat!(
                // Streaming chunk 1 for msg-1 (partial output)
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":2,"cache_creation_input_tokens":50,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":50,"ephemeral_1h_input_tokens":0}}}}"#,
                "\n",
                // Streaming chunk 2 for msg-1 (final output replaces chunk 1)
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:05Z","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":50,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":50,"ephemeral_1h_input_tokens":0}}}}"#,
                "\n",
                // Split chunk without usage must not erase msg-1 usage
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:06Z","message":{"id":"msg-1","model":"claude-opus-4-6"}}"#,
                "\n",
                // Turn duration in hour 1
                r#"{"type":"system","subtype":"turn_duration","uuid":"td-1","timestamp":"2026-11-25T10:05:10Z","durationMs":4500}"#,
                "\n",
                // Message in hour 2
                r#"{"type":"assistant","timestamp":"2026-11-25T11:15:00Z","message":{"id":"msg-2","model":"claude-opus-4-6","usage":{"input_tokens":200,"output_tokens":40,"cache_creation_input_tokens":100,"cache_read_input_tokens":2000}}}"#,
                "\n",
                // Mid-write partial line without trailing newline must be ignored cleanly
                r#"{"type":"assistant","timestamp":"2026-11-25T11:16:00Z","message":{"id":"partial""#,
            ),
        )
        .unwrap();

        // Subagent uses Haiku in hour 1 and repeats msg-1 (must deduplicate!)
        std::fs::write(
            subagents_dir.join("agent-explore.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:05Z","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":50,"cache_read_input_tokens":1000}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-11-25T10:12:00Z","message":{"id":"msg-sub-1","model":"claude-haiku-4-5","usage":{"input_tokens":60,"output_tokens":15,"cache_creation_input_tokens":10,"cache_read_input_tokens":300,"cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":0}}}}"#,
                "\n",
                r#"{"type":"system","subtype":"turn_duration","uuid":"td-sub-1","timestamp":"2026-11-25T10:12:05Z","durationMs":1200}"#,
                "\n",
            ),
        )
        .unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(live_record("tok-alpha", "opus", 1_795_514_000))
            .now_epoch_s(1_795_520_000)
            .build();

        let written = recorder.sync(&db, &ctx).await.unwrap();
        assert_eq!(written, 3, "hour1 opus, hour1 haiku subagent, hour2 opus");

        // Re-syncing unchanged files is a no-op and never double counts.
        let written_again = recorder.sync(&db, &ctx).await.unwrap();
        assert_eq!(written_again, 0);

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|r| r.execution_kind == COORDINATOR_USAGE_KIND));
        assert!(records.iter().all(|r| r.driver.as_deref() == Some("claude")));

        let sum_in: i64 = records.iter().filter_map(|r| r.input_tokens).sum();
        let sum_out: i64 = records.iter().filter_map(|r| r.output_tokens).sum();
        let sum_cw: i64 = records.iter().filter_map(|r| r.cache_creation_tokens).sum();
        let sum_cr: i64 = records.iter().filter_map(|r| r.cache_read_tokens).sum();
        let sum_ms: i64 = records.iter().filter_map(|r| r.agent_active_ms).sum();
        assert_eq!(sum_in, 100 + 60 + 200);
        assert_eq!(sum_out, 25 + 15 + 40);
        assert_eq!(sum_cw, 50 + 10 + 100);
        assert_eq!(sum_cr, 1000 + 300 + 2000);
        assert_eq!(sum_ms, 4500 + 1200);

        // Window query scoped to hour 2 returns only hour 2's slice.
        let hour2 = db.cost_records_for_window(1_795_604_400, 1_795_608_000).unwrap();
        assert_eq!(hour2.len(), 1);
        assert_eq!(hour2[0].input_tokens, Some(200));
        assert_eq!(hour2[0].model.as_deref(), Some("claude-opus-4-6"));
    }

    fn insert_gatekeeper_event(
        db: &WorkDb,
        id: &str,
        state: &str,
        disposition: Option<&str>,
        resolved_at: Option<&str>,
        spawn_token: &str,
    ) {
        let product = db
            .list_products()
            .unwrap()
            .into_iter()
            .next()
            .map(|p| p.id)
            .unwrap_or_else(|| crate::test_support::create_product(db));
        let task = crate::test_support::create_active_chore(db, &product, &format!("gk-task-{id}"));
        let exec = crate::test_support::create_execution_started_now(db, &task);
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, created_at,
                 original_payload_json, state, disposition, resolved_at, task_description_sha256,
                 task_snapshot_updated_at, trigger_kind, coordinator_spawn_token)
                 VALUES (?1, ?2, ?3, ?4, '1795601000', '{}', ?5, ?6, ?7, 'sha', '1795601000',
                         'operator_question', ?8)",
                rusqlite::params![id, task, product, exec, state, disposition, resolved_at, spawn_token],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn captures_background_coordinator_transcripts_as_a_distinct_kind() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        let bg_working_dir = dir.path().join("bg-coordinator");
        let bg_projects_dir = transcript_projects_dir_in_config(&claude_config, &bg_working_dir);
        std::fs::create_dir_all(&bg_working_dir).unwrap();
        std::fs::create_dir_all(&bg_projects_dir).unwrap();

        // Interactive coordinator receives a peer-tagged inbound turn.
        std::fs::write(
            projects_dir.join("sess-interactive.jsonl"),
            concat!(
                r#"{"type":"user","uuid":"peer-int","timestamp":"2026-11-25T10:04:00Z","origin":{"kind":"peer"},"message":{"role":"user","content":"worker note"}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-int","model":"claude-opus-4-6","usage":{"input_tokens":10,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
                "\n",
            ),
        )
        .unwrap();
        // Background coordinator receives an ACP `session/prompt` user turn
        // (plain user record, no `origin.kind == "peer"`), plus a stray peer
        // record that must not be mistaken for a resolved question.
        std::fs::write(
            bg_projects_dir.join("sess-bg.jsonl"),
            concat!(
                r#"{"type":"user","uuid":"acp-bg-1","timestamp":"2026-11-25T10:04:00Z","message":{"role":"user","content":"Boss gatekeeper event: gk-ans\nEvaluate this event and resolve it through boss gatekeeper resolve."}}"#,
                "\n",
                r#"{"type":"user","uuid":"peer-bg-ignored","timestamp":"2026-11-25T10:04:30Z","origin":{"kind":"peer"},"message":{"role":"user","content":"stray peer"}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-bg","model":"claude-opus-4-6","usage":{"input_tokens":40,"output_tokens":8,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
                "\n",
            ),
        )
        .unwrap();

        // Durable gatekeeper outcomes for `tok-bg`:
        // - 2 genuine coordinator resolutions (answered in 10:00, forwarded in 10:00)
        // - 1 still evaluating (must not count)
        // - 1 passthrough_unavailable (turn exited unresolved; must not count)
        // - 1 passthrough_timeout (timed out; must not count)
        // - 1 superseded_by_operator (cancelled; must not count)
        // - 1 superseded_by_newer_event (cancelled; must not count)
        // Hour 10:00 UTC on 2026-11-25 = 1795600800
        insert_gatekeeper_event(
            &db,
            "gk-ans",
            "resolved",
            Some("answered"),
            Some("1795601100"),
            "tok-bg",
        );
        insert_gatekeeper_event(
            &db,
            "gk-fwd",
            "resolved",
            Some("forwarded"),
            Some("1795601200"),
            "tok-bg",
        );
        insert_gatekeeper_event(&db, "gk-eval", "evaluating", None, None, "tok-bg");
        insert_gatekeeper_event(
            &db,
            "gk-unavail",
            "passthrough",
            Some("passthrough_unavailable"),
            Some("1795601300"),
            "tok-bg",
        );
        insert_gatekeeper_event(
            &db,
            "gk-timeout",
            "passthrough",
            Some("passthrough_timeout"),
            Some("1795601400"),
            "tok-bg",
        );
        insert_gatekeeper_event(
            &db,
            "gk-op-cancel",
            "resolved",
            Some("superseded_by_operator"),
            Some("1795601500"),
            "tok-bg",
        );
        insert_gatekeeper_event(
            &db,
            "gk-newer-cancel",
            "resolved",
            Some("superseded_by_newer_event"),
            Some("1795601600"),
            "tok-bg",
        );

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(live_record("tok-int", "opus", 1_795_514_000))
            .bg_working_directory(bg_working_dir)
            .bg_live_record(live_record("tok-bg", "opus", 1_795_514_000))
            .now_epoch_s(1_795_602_000)
            .build();
        recorder.sync(&db, &ctx).await.unwrap();

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let interactive = records
            .iter()
            .find(|r| r.execution_kind == COORDINATOR_USAGE_KIND)
            .expect("interactive coordinator slice");
        let background = records
            .iter()
            .find(|r| r.execution_kind == BG_COORDINATOR_USAGE_KIND)
            .expect("background coordinator slice");
        assert_eq!(interactive.input_tokens, Some(10));
        assert_eq!(background.input_tokens, Some(40));
        assert_ne!(interactive.execution_id, background.execution_id);

        let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
        let inbound = |kind: &str| {
            usage
                .runs
                .iter()
                .filter(|r| r.execution_kind == kind)
                .filter_map(|r| r.inbound_turns)
                .sum::<i64>()
        };
        assert_eq!(inbound(BG_COORDINATOR_USAGE_KIND), 2);
        assert_eq!(inbound(COORDINATOR_USAGE_KIND), 1);

        // Replaying the same events (repeated sync + simulated restart with a
        // fresh recorder) must deduplicate by event id and never double-count.
        assert_eq!(recorder.sync(&db, &ctx).await.unwrap(), 0);
        let restarted = CoordinatorUsageRecorder::for_claude_transcripts();
        restarted.sync(&db, &ctx).await.unwrap();
        let usage_after_replay = db.usage_records_for_window(0, i64::MAX).unwrap();
        let bg_after_replay: i64 = usage_after_replay
            .runs
            .iter()
            .filter(|r| r.execution_kind == BG_COORDINATOR_USAGE_KIND)
            .filter_map(|r| r.inbound_turns)
            .sum();
        assert_eq!(bg_after_replay, 2);

        // Resolving one more event later (without any new transcript lines)
        // must still update the count on the next sync.
        insert_gatekeeper_event(
            &db,
            "gk-late",
            "resolved",
            Some("re_briefed"),
            Some("1795601700"),
            "tok-bg",
        );
        restarted.sync(&db, &ctx).await.unwrap();
        let usage_after_late = db.usage_records_for_window(0, i64::MAX).unwrap();
        let bg_after_late: i64 = usage_after_late
            .runs
            .iter()
            .filter(|r| r.execution_kind == BG_COORDINATOR_USAGE_KIND)
            .filter_map(|r| r.inbound_turns)
            .sum();
        assert_eq!(bg_after_late, 3);
    }

    #[tokio::test]
    async fn background_resolved_count_preserves_unknown_vs_zero_and_runs_without_interactive_dir() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let claude_config = dir.path().join("claude-config");
        let bg_working_dir = dir.path().join("bg-coordinator");
        let bg_projects_dir = transcript_projects_dir_in_config(&claude_config, &bg_working_dir);
        std::fs::create_dir_all(&bg_working_dir).unwrap();
        std::fs::create_dir_all(&bg_projects_dir).unwrap();

        let acp_session = concat!(
            r#"{"type":"user","uuid":"acp-1","timestamp":"2026-11-25T10:04:00Z","message":{"role":"user","content":"Boss gatekeeper event: gk-pending\nEvaluate this event."}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-bg","model":"claude-opus-4-6","usage":{"input_tokens":50,"output_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
            "\n",
        );

        // 1. Live background session with a known spawn_token and 0 resolved
        //    questions (one still evaluating), captured with no interactive
        //    working_directory at all.
        std::fs::write(bg_projects_dir.join("sess-bg-zero.jsonl"), acp_session).unwrap();
        insert_gatekeeper_event(&db, "gk-pending", "evaluating", None, None, "tok-bg-zero");

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx_zero = CoordinatorUsageContext::builder()
            .claude_config_dir(claude_config.clone())
            .bg_working_directory(bg_working_dir.clone())
            .bg_live_record(live_record("tok-bg-zero", "opus", 1_795_514_000))
            .now_epoch_s(1_795_602_000)
            .build();
        recorder.sync(&db, &ctx_zero).await.unwrap();

        let usage_zero = db.usage_records_for_window(0, i64::MAX).unwrap();
        let zero_slice = usage_zero
            .runs
            .iter()
            .find(|r| r.execution_id.ends_with("sess-bg-zero"))
            .expect("live bg slice captured even when interactive directory is None");
        assert_eq!(
            zero_slice.inbound_turns,
            Some(0),
            "known spawn_token with zero resolved events must be measured 0"
        );

        // 2. Historical background session with no spawn_token (spawn is in the
        //    future, and no stored spawn_token in DB) -> resolved count is
        //    unknown (None), never 0.
        std::fs::write(bg_projects_dir.join("sess-bg-orphan.jsonl"), acp_session).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let ctx_orphan = CoordinatorUsageContext::builder()
            .claude_config_dir(claude_config)
            .bg_working_directory(bg_working_dir)
            .bg_live_record(live_record("tok-bg-future", "opus", now + 600))
            .now_epoch_s(now)
            .build();
        recorder.sync(&db, &ctx_orphan).await.unwrap();

        let usage_orphan = db.usage_records_for_window(0, i64::MAX).unwrap();
        let orphan_slice = usage_orphan
            .runs
            .iter()
            .find(|r| r.execution_id.ends_with("sess-bg-orphan"))
            .expect("historical bg slice captured");
        assert_eq!(
            orphan_slice.inbound_turns, None,
            "background session without a spawn_token must report unknown (None), never 0"
        );
    }

    #[tokio::test]
    async fn first_sync_after_bg_retirement_preserves_token_attribution_and_marks_completed() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let claude_config = dir.path().join("claude-config");
        let bg_working_dir = dir.path().join("bg-coordinator");
        let bg_projects_dir = transcript_projects_dir_in_config(&claude_config, &bg_working_dir);
        std::fs::create_dir_all(&bg_working_dir).unwrap();
        std::fs::create_dir_all(&bg_projects_dir).unwrap();

        // Assistant record omits `model` so launch-model fallback is exercised too.
        let transcript = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-ret-1","usage":{"input_tokens":80,"output_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
            "\n",
        );
        std::fs::write(bg_projects_dir.join("sess-bg-retired.jsonl"), transcript).unwrap();
        insert_gatekeeper_event(
            &db,
            "gk-ret-1",
            "resolved",
            Some("answered"),
            Some("1795601100"),
            "tok-bg-retired",
        );
        insert_gatekeeper_event(
            &db,
            "gk-ret-2",
            "resolved",
            Some("forwarded"),
            Some("1795601200"),
            "tok-bg-retired",
        );

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = CoordinatorUsageContext::builder()
            .claude_config_dir(claude_config.clone())
            .bg_working_directory(bg_working_dir)
            .bg_retired_record(live_record("tok-bg-retired", "claude-opus-4-6", 1_795_514_000))
            .now_epoch_s(1_795_602_000)
            .build();
        recorder.sync(&db, &ctx).await.unwrap();

        let session_tokens = db.bg_coordinator_session_spawn_tokens().unwrap();
        assert_eq!(
            session_tokens.get("sess-bg-retired").map(String::as_str),
            Some("tok-bg-retired"),
            "retired generation's session must be associated with its spawn_token"
        );

        let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
        let retired_run = usage
            .runs
            .iter()
            .find(|r| r.execution_id.ends_with("sess-bg-retired"))
            .expect("retired background slice must be captured");
        assert_eq!(retired_run.run_status, "completed");
        assert_eq!(retired_run.execution_status, "completed");
        assert_eq!(retired_run.inbound_turns, Some(2));
        assert_eq!(retired_run.execution_model.as_deref(), Some("claude-opus-4-6"));

        // When a generation is retired before any transcript is written, an
        // unmeasured placeholder is still emitted as `completed`.
        let missing_bg_dir = dir.path().join("bg-coordinator-missing");
        let missing_ctx = CoordinatorUsageContext::builder()
            .claude_config_dir(claude_config)
            .bg_working_directory(missing_bg_dir)
            .bg_retired_record(live_record("tok-bg-no-transcript", "claude-opus-4-6", 1_795_601_000))
            .now_epoch_s(1_795_602_000)
            .build();
        let placeholder_recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        placeholder_recorder.sync(&db, &missing_ctx).await.unwrap();

        let usage_after_placeholder = db.usage_records_for_window(0, i64::MAX).unwrap();
        let placeholder = usage_after_placeholder
            .runs
            .iter()
            .find(|r| r.execution_id.contains("tok-bg-no-transcript"))
            .expect("retired generation without transcript must emit a placeholder");
        assert_eq!(placeholder.run_status, "completed");
        assert_eq!(placeholder.execution_model.as_deref(), Some("claude-opus-4-6"));
    }

    #[tokio::test]
    async fn rereading_after_engine_restart_does_not_double_count() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);

        std::fs::write(
            projects_dir.join("sess-restart.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m1","model":"claude-opus-4-6","usage":{"input_tokens":500,"output_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":4000}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let ctx = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(live_record("tok-1", "opus", 1_795_514_000))
            .now_epoch_s(1_795_515_000)
            .build();

        let recorder_before_restart = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder_before_restart.sync(&db, &ctx).await.unwrap();

        // Brand-new recorder with empty in-memory cache simulates an engine restart.
        let recorder_after_restart = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder_after_restart.sync(&db, &ctx).await.unwrap();

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(500));
        assert_eq!(records[0].output_tokens, Some(100));
        assert_eq!(records[0].cache_creation_tokens, Some(20));
        assert_eq!(records[0].cache_read_tokens, Some(4000));
    }

    #[tokio::test]
    async fn usage_survives_coordinator_restart_handoff_and_transcript_deletion() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);

        let sess1 = projects_dir.join("sess-1.jsonl");
        std::fs::write(
            &sess1,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"s1-m1","model":"claude-opus-4-6","usage":{"input_tokens":300,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":1000}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx1 = CoordinatorUsageContext::builder()
            .working_directory(working_dir.clone())
            .claude_config_dir(claude_config.clone())
            .live_record(live_record("tok-1", "opus", 1_795_514_000))
            .now_epoch_s(1_795_515_000)
            .build();
        recorder.sync(&db, &ctx1).await.unwrap();

        // Coordinator restarts/hands off to session 2, and old transcript is removed.
        std::fs::remove_file(&sess1).unwrap();
        let sess2 = projects_dir.join("sess-2.jsonl");
        std::fs::write(
            &sess2,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T12:10:00Z","message":{"id":"s2-m1","model":"claude-opus-4-6","usage":{"input_tokens":700,"output_tokens":150,"cache_creation_input_tokens":40,"cache_read_input_tokens":2500}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let ctx2 = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(live_record("tok-2", "opus", 1_795_521_000))
            .now_epoch_s(1_795_522_000)
            .build();
        recorder.sync(&db, &ctx2).await.unwrap();

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 2, "both pre-handoff and post-handoff sessions persist");
        assert_eq!(records[0].run_status, "completed");
        assert_eq!(records[0].input_tokens, Some(300));
        assert_eq!(records[1].run_status, "active");
        assert_eq!(records[1].input_tokens, Some(700));
    }

    #[tokio::test]
    async fn unreadable_or_missing_transcript_records_unknown_never_zero() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let working_dir = dir.path().join("boss-session");
        let claude_config = dir.path().join("claude-config");
        std::fs::create_dir_all(&working_dir).unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = CoordinatorUsageContext::builder()
            .working_directory(working_dir.clone())
            .claude_config_dir(claude_config.clone())
            .live_record(live_record("tok-missing", "opus", 1_795_514_000))
            .now_epoch_s(1_795_514_500)
            .build();

        // Projects dir does not exist yet -> records unknown placeholder, never zero.
        recorder.sync(&db, &ctx).await.unwrap();
        let missing = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].input_tokens, None);
        assert_eq!(missing[0].output_tokens, None);
        assert!(
            missing[0]
                .usage_unavailable
                .as_deref()
                .is_some_and(|r| r.contains("not found"))
        );

        // Corrupt JSON transcript -> records unknown with parse reason, retires placeholder.
        let projects_dir = transcript_projects_dir_in_config(&claude_config, &working_dir);
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::write(projects_dir.join("sess-corrupt.jsonl"), "not valid json\n").unwrap();
        recorder.sync(&db, &ctx).await.unwrap();
        let corrupt = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(corrupt.len(), 1);
        assert_eq!(corrupt[0].input_tokens, None);
        assert!(
            corrupt[0]
                .usage_unavailable
                .as_deref()
                .is_some_and(|r| r.contains("invalid JSON"))
        );
    }

    fn assistant_line(id: &str, ts: &str, input: i64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-4-6","usage":{{"input_tokens":{input},"output_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}}}"#
        ) + "\n"
    }

    fn window_totals(db: &WorkDb) -> (Option<i64>, Option<String>) {
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        (
            records.iter().filter_map(|r| r.input_tokens).reduce(|a, b| a + b),
            records.iter().find_map(|r| r.usage_unavailable.clone()),
        )
    }

    fn context(working_dir: &Path, claude_config: &Path) -> CoordinatorUsageContext {
        CoordinatorUsageContext::builder()
            .working_directory(working_dir.to_owned())
            .claude_config_dir(claude_config.to_owned())
            .live_record(live_record("tok-gap", "opus", 1_795_514_000))
            .now_epoch_s(1_795_520_000)
            .build()
    }

    #[tokio::test]
    async fn a_corrupt_line_is_skipped_and_never_discards_good_lines_or_stored_usage() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        let path = projects_dir.join("sess-gap.jsonl");
        std::fs::write(
            &path,
            assistant_line("m1", "2026-11-25T10:05:00Z", 100)
                + "this is not json\n"
                + &assistant_line("m2", "2026-11-25T10:06:00Z", 200),
        )
        .unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = context(&working_dir, &claude_config);
        recorder.sync(&db, &ctx).await.unwrap();
        let (input, reason) = window_totals(&db);
        assert_eq!(input, Some(300), "good, corrupt, good: both good messages are counted");
        assert!(reason.is_some_and(|r| r.contains("1 malformed transcript line(s) skipped")));

        // Later corruption of the same file keeps everything already captured.
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{broken\n").unwrap();
        file.write_all(assistant_line("m3", "2026-11-25T10:07:00Z", 50).as_bytes())
            .unwrap();
        drop(file);
        recorder.sync(&db, &ctx).await.unwrap();
        let (input, reason) = window_totals(&db);
        assert_eq!(input, Some(350));
        assert!(reason.is_some_and(|r| r.contains("2 malformed transcript line(s) skipped")));

        // After an engine restart the whole file is re-read: same totals.
        let restarted = CoordinatorUsageRecorder::for_claude_transcripts();
        restarted.sync(&db, &ctx).await.unwrap();
        assert_eq!(window_totals(&db).0, Some(350));
    }

    #[tokio::test]
    async fn a_removed_subagent_file_keeps_known_totals_and_marks_the_session_incomplete() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        std::fs::write(
            projects_dir.join("sess-sub.jsonl"),
            assistant_line("p1", "2026-11-25T10:05:00Z", 100),
        )
        .unwrap();
        let subagents = projects_dir.join("sess-sub").join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        let sub_file = subagents.join("agent-a.jsonl");
        std::fs::write(&sub_file, assistant_line("s1", "2026-11-25T10:06:00Z", 40)).unwrap();

        let ctx = context(&working_dir, &claude_config);
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &ctx)
            .await
            .unwrap();
        assert_eq!(window_totals(&db), (Some(140), None));

        // The subagent transcript disappears before the next engine run.
        std::fs::remove_file(&sub_file).unwrap();
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &ctx)
            .await
            .unwrap();
        let (input, reason) = window_totals(&db);
        assert_eq!(input, Some(140), "known usage is kept");
        assert!(reason.is_some(), "the shrunken read is marked incomplete");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_parent_transcript_keeps_stored_usage() {
        use std::os::unix::fs::PermissionsExt;

        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        let path = projects_dir.join("sess-perm.jsonl");
        std::fs::write(&path, assistant_line("m1", "2026-11-25T10:05:00Z", 100)).unwrap();
        let ctx = context(&working_dir, &claude_config);
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &ctx)
            .await
            .unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&path).is_ok() {
            return; // running with privileges that ignore file modes
        }
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &ctx)
            .await
            .unwrap();
        let (input, reason) = window_totals(&db);
        assert_eq!(input, Some(100), "an unreadable reread never deletes measured usage");
        assert!(reason.is_some_and(|r| r.contains("unreadable")));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[tokio::test]
    async fn a_failed_write_is_retried_on_the_next_sync_not_stranded() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        std::fs::write(
            projects_dir.join("sess-a.jsonl"),
            assistant_line("a1", "2026-11-25T10:05:00Z", 10),
        )
        .unwrap();
        std::fs::write(
            projects_dir.join("sess-b.jsonl"),
            assistant_line("b1", "2026-11-25T10:05:00Z", 20),
        )
        .unwrap();
        std::fs::write(
            projects_dir.join("sess-c.jsonl"),
            assistant_line("c1", "2026-11-25T10:05:00Z", 30),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER block_sess_b BEFORE INSERT ON coordinator_usage_slices
                 WHEN NEW.session_id = 'sess-b'
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END;",
            )
            .unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = context(&working_dir, &claude_config);
        assert!(recorder.sync(&db, &ctx).await.is_err());
        assert_eq!(
            window_totals(&db).0,
            Some(40),
            "the sessions around the failing one are still persisted"
        );

        db.connect()
            .unwrap()
            .execute_batch("DROP TRIGGER block_sess_b;")
            .unwrap();
        // The transcripts did not change, yet the unpersisted session is retried.
        let written = recorder.sync(&db, &ctx).await.unwrap();
        assert_eq!(written, 1, "only the stranded session is written again");
        assert_eq!(window_totals(&db).0, Some(60));
    }

    #[tokio::test]
    async fn the_outgoing_session_is_not_tagged_with_the_new_launch() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
        std::fs::write(
            projects_dir.join("sess-outgoing.jsonl"),
            assistant_line("o1", "2026-11-25T10:05:00Z", 10),
        )
        .unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        // The replacement launch was spawned after the outgoing transcript was
        // created, and has not written a transcript of its own yet.
        let ctx = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(live_record("tok-new", "opus", now + 600))
            .now_epoch_s(now)
            .build();
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &ctx)
            .await
            .unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let outgoing = records.iter().find(|r| r.input_tokens == Some(10)).unwrap();
        assert_eq!(outgoing.run_status, "completed");
        assert!(
            records
                .iter()
                .any(|r| r.input_tokens.is_none()
                    && r.usage_unavailable.as_deref().is_some_and(|u| u.contains("not found"))),
            "the new launch still shows its unknown placeholder"
        );
    }

    struct StubAcpSource;

    #[async_trait::async_trait]
    impl CoordinatorUsageSource for StubAcpSource {
        fn source_name(&self) -> &'static str {
            "acp_usage_update"
        }

        async fn collect(&self, _context: &CoordinatorUsageContext) -> CoordinatorUsageCollection {
            CoordinatorUsageCollection {
                snapshots: vec![
                    CoordinatorSessionSnapshot::builder()
                        .session_id("acp-sess-1")
                        .slices(vec![
                            CoordinatorUsageSlice::builder()
                                .session_id("acp-sess-1")
                                .source(self.source_name())
                                .driver("claude")
                                .bucket_start_epoch_s(1_795_514_400)
                                .first_event_at(1_795_514_500)
                                .last_event_at(1_795_514_900)
                                .model("claude-opus-4-6")
                                .input_tokens(420)
                                .output_tokens(80)
                                .cache_creation_tokens(10)
                                .cache_read_tokens(900)
                                .rounds(2)
                                .build(),
                        ])
                        .full_replacement(false)
                        .build(),
                ],
                active_session_ids: vec!["acp-sess-1".to_owned()],
                covered_spawn_tokens: Vec::new(),
                listed_session_ids: None,
                lanes: Vec::new(),
                live_context: None,
            }
        }
    }

    #[tokio::test]
    async fn custom_source_interface_feeds_same_storage_and_cost_queries() {
        let (_db_dir, db) = crate::test_support::open_db();
        let recorder = CoordinatorUsageRecorder::new(Arc::new(StubAcpSource));
        assert_eq!(recorder.source_name(), "acp_usage_update");
        let ctx = CoordinatorUsageContext::builder()
            .working_directory(PathBuf::from("/unused"))
            .now_epoch_s(1_795_515_000)
            .build();
        recorder.sync(&db, &ctx).await.unwrap();

        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.runs.len(), 1);
        assert_eq!(records.runs[0].execution_kind, COORDINATOR_USAGE_KIND);
        assert_eq!(records.runs[0].input_tokens, Some(420));
        assert_eq!(records.runs[0].output_tokens, Some(80));
    }
}

#[cfg(test)]
#[path = "coordinator_usage_context_tests.rs"]
mod context_tests;

#[cfg(test)]
mod persistence_regressions {
    use super::tests::setup_projects_dir;
    use super::*;
    use std::io::Write;

    fn append(path: &Path, id: &str, timestamp: &str, tokens: i64) {
        let value = serde_json::json!({"type":"assistant", "timestamp":timestamp,
            "message":{"id":id,"model":"claude-opus-4-6","usage":{"input_tokens":tokens,
            "output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}});
        writeln!(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
            "{value}"
        )
        .unwrap();
    }

    #[tokio::test]
    async fn missing_subagent_then_restart_and_same_and_later_hour_appends() {
        missing_subagent_appends(true).await;
    }

    #[tokio::test]
    async fn missing_subagent_same_recorder_and_later_hour_appends() {
        missing_subagent_appends(false).await;
    }

    async fn missing_subagent_appends(restart: bool) {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("session.jsonl");
        let subdir = projects.join("session/subagents");
        std::fs::create_dir_all(&subdir).unwrap();
        let sub = subdir.join("agent.jsonl");
        append(&parent, "parent", "2026-11-25T10:05:00Z", 100);
        append(&sub, "subagent", "2026-11-25T10:06:00Z", 700);
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();
        std::fs::remove_file(&sub).unwrap();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 800);
        assert!(records.iter().all(|r| r.usage_unavailable.is_some()));
        let recorder = if restart {
            CoordinatorUsageRecorder::for_claude_transcripts()
        } else {
            recorder
        };
        append(&parent, "new-same-hour", "2026-11-25T10:30:00Z", 200);
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 1000);
        assert!(records.iter().all(|r| r.usage_unavailable.is_some()));
        append(&parent, "new-later-hour", "2026-11-25T11:05:00Z", 300);
        recorder.sync(&db, &context).await.unwrap();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records.iter().filter_map(|r| r.input_tokens).sum::<i64>(), 1300);
        // Only the hour containing the missing subagent carries the gap; the
        // later hour whose capture is complete has no gap.
        assert!(records[0].usage_unavailable.is_some());
        assert_eq!(records[1].usage_unavailable, None);
    }

    #[tokio::test]
    async fn user_only_fallback_retires_when_usage_arrives() {
        for later_hour in [false, true] {
            let (_db_dir, db) = crate::test_support::open_db();
            let dir = tempfile::TempDir::new().unwrap();
            let (working, config, projects) = setup_projects_dir(&dir);
            let parent = projects.join("session.jsonl");
            std::fs::write(&parent, "{\"type\":\"user\"}\n").unwrap();
            let context = CoordinatorUsageContext::builder()
                .working_directory(working)
                .claude_config_dir(config)
                .now_epoch_s(1795608000)
                .build();
            let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
            recorder.sync(&db, &context).await.unwrap();
            let records = db.cost_records_for_window(0, i64::MAX).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].input_tokens, None);
            let ts = system_time_epoch_s(std::fs::metadata(&parent).unwrap().modified().unwrap()).unwrap();
            let ts = ts + if later_hour { HOUR_SECS } else { 0 };
            let timestamp = chrono::DateTime::from_timestamp(ts, 0).unwrap().to_rfc3339();
            append(&parent, "first-usage", &timestamp, 100);
            recorder.sync(&db, &context).await.unwrap();
            let records = db.cost_records_for_window(0, i64::MAX).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].input_tokens, Some(100));
            assert_eq!(records[0].usage_unavailable, None);
        }
    }

    #[tokio::test]
    async fn recreated_spawn_placeholder_retires_without_transcript_append() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("session.jsonl");
        append(&parent, "first", "2026-11-25T10:05:00Z", 100);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .live_record(super::tests::live_record("recover-token", "opus", now - 60))
            .now_epoch_s(now)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();
        let hidden = projects.with_extension("hidden");
        std::fs::rename(&projects, &hidden).unwrap();
        recorder.sync(&db, &context).await.unwrap();
        assert_eq!(db.cost_records_for_window(0, i64::MAX).unwrap().len(), 2);
        std::fs::rename(&hidden, &projects).unwrap();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(100));
        assert_eq!(records[0].usage_unavailable, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_parent_then_readable_again_keeps_counts_and_clears_gap() {
        use std::os::unix::fs::PermissionsExt;

        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("sess-transient.jsonl");
        append(&parent, "m1", "2026-11-25T10:05:00Z", 150);
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(150));
        assert_eq!(records[0].usage_unavailable, None);

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&parent).is_ok() {
            return; // running with privileges that ignore file modes
        }
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(150));
        assert!(
            records[0]
                .usage_unavailable
                .as_deref()
                .is_some_and(|r| r.contains("unreadable"))
        );

        // Once readable again, the transient gap clears and counts are kept.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o600)).unwrap();
        recorder.sync(&db, &context).await.unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(150));
        assert_eq!(records[0].usage_unavailable, None);
    }

    #[tokio::test]
    async fn handoff_preserves_outgoing_session_launched_model_and_spawn_token() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let outgoing = projects.join("sess-old.jsonl");
        append(&outgoing, "m1", "2026-11-25T10:05:00Z", 200);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx1 = CoordinatorUsageContext::builder()
            .working_directory(working.clone())
            .claude_config_dir(config.clone())
            .live_record(tests::live_record("tok-old", "opus", now - 600))
            .now_epoch_s(now)
            .build();
        recorder.sync(&db, &ctx1).await.unwrap();

        // Handoff to a new coordinator session while the outgoing transcript remains on disk.
        let ctx2 = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .live_record(tests::live_record("tok-new", "sonnet", now + 600))
            .now_epoch_s(now + 605)
            .build();
        recorder.sync(&db, &ctx2).await.unwrap();

        let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
        let old_run = usage
            .runs
            .iter()
            .find(|r| r.execution_id.ends_with("sess-old"))
            .expect("outgoing session slice");
        assert_eq!(old_run.execution_status, "completed");
        assert_eq!(old_run.execution_model.as_deref(), Some("opus"));

        let spawn_token: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT spawn_token FROM coordinator_usage_slices WHERE session_id = 'sess-old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(spawn_token.as_deref(), Some("tok-old"));
    }

    #[tokio::test]
    async fn prunes_facts_and_capture_state_for_completed_unlisted_sessions_while_keeping_slices() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let old_path = projects.join("sess-pruned.jsonl");
        append(&old_path, "m1", "2026-11-25T10:05:00Z", 300);
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();

        let facts_before: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM coordinator_usage_facts WHERE session_id = 'sess-pruned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(facts_before, 1);

        // Claude Code cleans up the old transcript file.
        std::fs::remove_file(&old_path).unwrap();
        recorder.sync(&db, &context).await.unwrap();

        let conn = db.connect().unwrap();
        let facts_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM coordinator_usage_facts WHERE session_id = 'sess-pruned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let state_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM coordinator_usage_capture_state WHERE session_id = 'sess-pruned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        assert_eq!(facts_after, 0, "facts for unlisted completed session must be pruned");
        assert_eq!(
            state_after, 0,
            "capture state for unlisted completed session must be pruned"
        );

        let slices = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(slices.len(), 1, "durable coordinator_usage_slices must survive pruning");
        assert_eq!(slices[0].input_tokens, Some(300));
    }

    #[tokio::test]
    async fn non_usage_transcript_lines_do_not_trigger_db_writes() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("sess-quiet.jsonl");
        append(&parent, "m1", "2026-11-25T10:05:00Z", 100);
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        assert_eq!(recorder.sync(&db, &context).await.unwrap(), 1);

        // Appending user and tool_result lines must not trigger a slice write.
        let mut file = std::fs::OpenOptions::new().append(true).open(&parent).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","timestamp":"2026-11-25T10:06:00Z","message":{{"role":"user","content":"hi"}}}}"#
        )
        .unwrap();
        writeln!(file, r#"{{"type":"progress","timestamp":"2026-11-25T10:06:01Z"}}"#).unwrap();
        drop(file);

        assert_eq!(recorder.sync(&db, &context).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn gapped_streaming_chunks_and_closing_duration_stay_in_original_hour() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working, config, projects) = setup_projects_dir(&dir);
        let parent = projects.join("session.jsonl");
        append(&parent, "message", "2026-11-25T10:59:59Z", 100);
        let context = CoordinatorUsageContext::builder()
            .working_directory(working)
            .claude_config_dir(config)
            .now_epoch_s(1795608000)
            .build();
        CoordinatorUsageRecorder::for_claude_transcripts()
            .sync(&db, &context)
            .await
            .unwrap();
        // A truncated source after restart contains only the later chunk.
        std::fs::write(&parent, "").unwrap();
        append(&parent, "message", "2026-11-25T11:00:01Z", 200);
        let duration = serde_json::json!({"type":"system","subtype":"turn_duration",
            "uuid":"duration","timestamp":"2026-11-25T11:00:02Z","durationMs":4000});
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&parent).unwrap(),
            "{duration}"
        )
        .unwrap();
        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        recorder.sync(&db, &context).await.unwrap();
        let rows = db.cost_records_for_window(1795600800, 1795604400).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, Some(200));
        assert_eq!(rows[0].agent_active_ms, Some(4000));
        assert!(db.cost_records_for_window(1795604400, 1795608000).unwrap().is_empty());
        append(&parent, "next", "2026-11-25T11:59:59Z", 300);
        recorder.sync(&db, &context).await.unwrap();
        let duration = serde_json::json!({"type":"system","subtype":"turn_duration",
            "uuid":"next-duration","timestamp":"2026-11-25T12:00:02Z","durationMs":5000});
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&parent).unwrap(),
            "{duration}"
        )
        .unwrap();
        recorder.sync(&db, &context).await.unwrap();
        let rows = db.cost_records_for_window(1795604400, 1795608000).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent_active_ms, Some(5000));
        assert!(db.cost_records_for_window(1795608000, i64::MAX).unwrap().is_empty());
    }

    #[test]
    fn coordinator_cost_records_carry_launched_model_into_top_run_caveats() {
        let (_dir, db) = crate::test_support::open_db();
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("inferred")
                .slices(vec![
                    CoordinatorUsageSlice::builder()
                        .session_id("inferred")
                        .source("claude_transcript")
                        .driver("claude")
                        .launched_model("opus")
                        .bucket_start_epoch_s(3_600)
                        .first_event_at(3_610)
                        .last_event_at(3_900)
                        .input_tokens(10)
                        .output_tokens(0)
                        .cache_creation_tokens(0)
                        .cache_read_tokens(0)
                        .build(),
                ])
                .build(),
        )
        .unwrap();
        db.upsert_coordinator_session_usage(
            &CoordinatorSessionSnapshot::builder()
                .session_id("synth")
                .slices(vec![
                    CoordinatorUsageSlice::builder()
                        .session_id("synth")
                        .source("claude_transcript")
                        .driver("claude")
                        .launched_model("sonnet")
                        .bucket_start_epoch_s(3_600)
                        .first_event_at(3_610)
                        .last_event_at(3_900)
                        .model(crate::run_cost::SYNTHETIC_MODEL)
                        .input_tokens(5)
                        .output_tokens(0)
                        .cache_creation_tokens(0)
                        .cache_read_tokens(0)
                        .build(),
                ])
                .build(),
        )
        .unwrap();

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 2);
        let by_session = |suffix: &str| records.iter().find(|r| r.execution_id.ends_with(suffix)).unwrap();
        assert_eq!(by_session("inferred").model, None);
        assert_eq!(by_session("inferred").execution_model.as_deref(), Some("opus"));
        assert_eq!(
            by_session("synth").model.as_deref(),
            Some(crate::run_cost::SYNTHETIC_MODEL)
        );
        assert_eq!(by_session("synth").execution_model.as_deref(), Some("sonnet"));

        let top = crate::cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
        let detail = |suffix: &str, code: &str| {
            top.rows
                .iter()
                .find(|r| r.execution_id.ends_with(suffix))
                .unwrap()
                .caveats
                .iter()
                .find(|c| c.code == code)
                .and_then(|c| c.detail.clone())
        };
        assert_eq!(detail("inferred", "model_from_launch_tuple").as_deref(), Some("opus"));
        assert_eq!(detail("synth", "synthetic_model").as_deref(), Some("sonnet"));
    }

    #[tokio::test]
    async fn historical_usage_slices_are_never_relabeled_when_configured_settings_change() {
        let (_db_dir, db) = crate::test_support::open_db();
        let dir = tempfile::TempDir::new().unwrap();
        let (working_dir, claude_config, projects_dir) = super::tests::setup_projects_dir(&dir);

        let settings = crate::settings::SettingsStore::new(dir.path().join("settings.toml"));
        settings
            .set_string(crate::settings::COORDINATOR_MODEL_SETTING, "opus")
            .unwrap();

        // First generation runs on opus and writes transcript usage.
        let sess1_path = projects_dir.join("sess-opus.jsonl");
        std::fs::write(
            &sess1_path,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"msg-opus-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":500}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx1 = CoordinatorUsageContext::builder()
            .working_directory(working_dir.clone())
            .claude_config_dir(claude_config.clone())
            .live_record(super::tests::live_record("tok-opus", "opus", 1_795_514_000))
            .now_epoch_s(1_795_520_000)
            .build();
        assert_eq!(recorder.sync(&db, &ctx1).await.unwrap(), 1);

        // User changes configured settings to sonnet and a new generation starts on sonnet.
        settings
            .set_string(crate::settings::COORDINATOR_MODEL_SETTING, "sonnet")
            .unwrap();
        let sess2_path = projects_dir.join("sess-sonnet.jsonl");
        std::fs::write(
            &sess2_path,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-11-25T11:05:00Z","message":{"id":"msg-sonnet-1","model":"claude-sonnet-4-5","usage":{"input_tokens":200,"output_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":800}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let ctx2 = CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(super::tests::live_record("tok-sonnet", "sonnet", 1_795_604_400))
            .now_epoch_s(1_795_608_000)
            .build();
        assert_eq!(recorder.sync(&db, &ctx2).await.unwrap(), 1);

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 2);
        let opus_row = records
            .iter()
            .find(|r| r.model.as_deref() == Some("claude-opus-4-6"))
            .expect("historical opus slice must retain claude-opus-4-6");
        assert_eq!(opus_row.input_tokens, Some(100));
        assert_eq!(opus_row.execution_model.as_deref(), Some("opus"));

        let sonnet_row = records
            .iter()
            .find(|r| r.model.as_deref() == Some("claude-sonnet-4-5"))
            .expect("new sonnet slice must be recorded under claude-sonnet-4-5");
        assert_eq!(sonnet_row.input_tokens, Some(200));
        assert_eq!(sonnet_row.execution_model.as_deref(), Some("sonnet"));
    }
}
