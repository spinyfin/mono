//! Codex rollouts are the sole accounting source for interactive Codex sessions.
//! ACP's prompt totals overlap them and are deliberately never added. The wire
//! journal supplies only the root session identity; child context is not root context.

use super::*;
use boss_engine_coordinator_chat::{
    Direction, Generation, GenerationStore, IntentRecord, IntentRecordKind, WireRecord,
};
use boss_run_cost_capture::decode_codex_message_usage;
use boss_work_db::CoordinatorDriver;

const SOURCE: &str = "codex_rollout";

#[derive(Default)]
pub(super) struct CodexSource {
    captures: Mutex<HashMap<String, Capture>>,
}

impl CodexSource {
    pub async fn acknowledge(&self, sessions: &[String]) {
        for (id, capture) in self.captures.lock().await.iter_mut() {
            if sessions.contains(id) {
                capture.dirty = false;
            }
        }
    }

    pub async fn collect(&self, context: &CoordinatorUsageContext) -> CoordinatorUsageCollection {
        let mut result = CoordinatorUsageCollection::default();
        let codex = |record: &&CoordinatorTmuxRecord| record.driver == CoordinatorDriver::Codex;
        // The main instance first, then each secondary: (store root, live
        // record, whether this is the main instance).
        let sources = std::iter::once((
            context.chat_store_root.as_ref(),
            context.live_record.as_ref().filter(codex),
            true,
        ))
        .chain(context.secondary_sources.iter().map(|source| {
            (
                source.chat_store_root.as_ref(),
                source.live_record.as_ref().filter(codex),
                false,
            )
        }));
        if !context.codex_capture_enabled {
            // No listing means no fact pruning. Keep the durable live identity
            // without reading files or changing its last measured usage.
            result.active_session_ids.extend(
                sources
                    .filter_map(|(_, live, _)| live.and_then(|r| r.chat_generation_id.as_ref()))
                    .map(|id| format!("codex:{id}")),
            );
            return result;
        }
        let mut captures = self.captures.lock().await;
        let mut listed = Vec::new();
        let mut listing_complete = true;
        for (root, live, primary) in sources {
            let Some(root) = root.cloned() else {
                missing(
                    &mut result,
                    live,
                    context.now_epoch_s,
                    "Codex generation directory is unavailable",
                );
                // Legacy callers have no Codex source to list.
                listing_complete &= live.is_none();
                continue;
            };
            let generations = tokio::task::spawn_blocking(move || GenerationStore::new(root).list_generations()).await;
            let Ok(Ok(generations)) = generations else {
                missing(
                    &mut result,
                    live,
                    context.now_epoch_s,
                    "Codex generations could not be listed",
                );
                listing_complete = false;
                continue;
            };
            let mut covered = false;
            for generation in generations {
                let record = live.filter(|r| r.chat_generation_id.as_deref() == Some(generation.id()));
                // A dedicated home is created only by the Codex launch path.
                // Never search the operator's home or a Claude transcript
                // directory.
                if record.is_none() && !generation.dir().join("codex-home").is_dir() {
                    continue;
                }
                let id = format!("codex:{}", generation.id());
                listed.push(id.clone());
                let capture = captures.entry(id.clone()).or_insert_with(|| Capture::new(&generation));
                capture.poll(&generation).await;
                let active = record.is_some();
                if let Some(record) = record {
                    covered = true;
                    result.active_session_ids.push(id.clone());
                    result.covered_spawn_tokens.push(record.spawn_token.clone());
                    if primary && let Some(tokens) = capture.root_context() {
                        result.live_context = Some(LiveCoordinatorContextReading {
                            spawn_token: record.spawn_token.clone(),
                            observed_context_tokens: tokens,
                        });
                    }
                }
                if capture.dirty || capture.active != Some(active) || capture.owner.as_ref() != record {
                    capture.active = Some(active);
                    capture.owner = record.cloned();
                    capture.dirty = true;
                    result
                        .snapshots
                        .push(capture.snapshot(&id, record, context.now_epoch_s));
                }
            }
            if !covered {
                missing(
                    &mut result,
                    live,
                    context.now_epoch_s,
                    "Codex generation has not appeared",
                );
            }
        }
        if listing_complete {
            captures.retain(|id, _| listed.contains(id));
            result.listed_session_ids = Some(listed);
        }
        result
    }
}

fn missing(result: &mut CoordinatorUsageCollection, record: Option<&CoordinatorTmuxRecord>, now: i64, reason: &str) {
    if let Some(record) = record {
        let first_new = result.snapshots.len();
        emit_unmeasured_spawn_placeholder(
            result,
            record,
            COORDINATOR_USAGE_KIND,
            Some(&record.model),
            true,
            now,
            reason.into(),
        );
        for snapshot in &mut result.snapshots[first_new..] {
            for slice in &mut snapshot.slices {
                slice.driver = Some("codex".into());
                slice.source = SOURCE.into();
            }
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Capture {
    wire: TranscriptTail,
    intent: TranscriptTail,
    root_session: Option<String>,
    #[builder(default)]
    new_requests: HashSet<String>,
    #[builder(default)]
    engine_intents: HashSet<u64>,
    #[builder(default)]
    delivered_engine_intents: BTreeMap<u64, i64>,
    #[builder(default)]
    intent_corrupted: bool,
    #[builder(default)]
    intent_read_error: bool,
    #[builder(default)]
    rollouts: HashMap<PathBuf, Rollout>,
    #[builder(default = true)]
    dirty: bool,
    active: Option<bool>,
    owner: Option<CoordinatorTmuxRecord>,
    /// Permanent lost-data gap (e.g. a previously observed rollout disappeared).
    lost_data_gap: Option<String>,
    /// Transient error from listing rollouts; cleared once a later listing succeeds.
    list_gap: Option<String>,
}

impl Capture {
    fn new(generation: &Generation) -> Self {
        Self::builder()
            .wire(TranscriptTail::new(generation.wire_path()))
            .intent(TranscriptTail::new(generation.intent_path()))
            .build()
    }

    async fn poll(&mut self, generation: &Generation) {
        if let Ok(poll) = self.wire.poll_lenient().await {
            for value in poll.values {
                let Ok(record) = serde_json::from_value::<WireRecord>(value) else {
                    continue;
                };
                if record.invalid.is_some() {
                    continue;
                }
                let Ok(rpc) = serde_json::from_str::<Value>(&record.line) else {
                    continue;
                };
                if record.dir == Direction::ToAgent && rpc["method"] == "session/new" {
                    self.new_requests.insert(rpc["id"].to_string());
                } else if record.dir == Direction::FromAgent
                    && self.new_requests.contains(&rpc["id"].to_string())
                    && let Some(id) = rpc["result"]["sessionId"].as_str()
                {
                    self.dirty |= self.root_session.as_deref() != Some(id);
                    self.root_session = Some(id.to_owned());
                }
            }
        }
        let intent_generation = self.intent.generation();
        match self.intent.poll_lenient().await {
            Ok(poll) => {
                if self.intent_read_error {
                    self.intent_read_error = false;
                    self.dirty = true;
                }
                if (poll.skipped_lines > 0 || intent_generation != self.intent.generation()) && !self.intent_corrupted {
                    self.intent_corrupted = true;
                    self.dirty = true;
                }
                for value in poll.values {
                    let Ok(record) = serde_json::from_value::<IntentRecord>(value) else {
                        if !self.intent_corrupted {
                            self.intent_corrupted = true;
                            self.dirty = true;
                        }
                        continue;
                    };
                    match record.kind {
                        IntentRecordKind::Queued { intent_id, origin, .. } => {
                            if origin.is_engine() {
                                self.engine_intents.insert(intent_id);
                            }
                        }
                        IntentRecordKind::Sent { intent_id, .. } => {
                            if self.engine_intents.contains(&intent_id) {
                                let ts_s = i64::try_from(record.ts_ms / 1_000).unwrap_or(0);
                                if self.delivered_engine_intents.insert(intent_id, ts_s) != Some(ts_s) {
                                    self.dirty = true;
                                }
                            }
                        }
                        IntentRecordKind::Requeued { .. }
                        | IntentRecordKind::Steering { .. }
                        | IntentRecordKind::Withdrawn { .. }
                        | IntentRecordKind::Notice { .. } => {}
                    }
                }
            }
            Err(_) => {
                if !self.intent_read_error {
                    self.intent_read_error = true;
                    self.dirty = true;
                }
            }
        }
        let home = generation.dir().join("codex-home");
        let paths = rollout_paths(&home).await;
        match paths {
            Ok(paths) => {
                if self.list_gap.take().is_some() {
                    self.dirty = true;
                }
                for path in &paths {
                    let rollout = self
                        .rollouts
                        .entry(path.clone())
                        .or_insert_with(|| Rollout::new(path.clone()));
                    self.dirty |= rollout.poll().await;
                }
                let present_sessions: HashSet<&str> = paths
                    .iter()
                    .filter_map(|path| self.rollouts.get(path).and_then(|r| r.session.as_deref()))
                    .collect();
                if self.rollouts.iter().any(|(path, rollout)| {
                    !paths.contains(path)
                        && rollout
                            .session
                            .as_deref()
                            .is_none_or(|id| !present_sessions.contains(id))
                }) {
                    let gap = Some("Codex rollout disappeared; known usage retained".to_owned());
                    if self.lost_data_gap != gap {
                        self.lost_data_gap = gap;
                        self.dirty = true;
                    }
                }
            }
            Err(error) => {
                let gap = Some(format!("Codex rollouts could not be listed: {error}"));
                if self.list_gap != gap {
                    self.list_gap = gap;
                    self.dirty = true;
                }
            }
        }
    }

    fn root_context(&self) -> Option<i64> {
        let root = self.root_session.as_deref()?;
        self.rollouts
            .values()
            .filter(|r| r.session.as_deref() == Some(root))
            .filter_map(|r| r.context)
            .max_by_key(|(ts, _)| *ts)
            .map(|(_, used)| used)
    }

    fn snapshot(&self, id: &str, record: Option<&CoordinatorTmuxRecord>, now: i64) -> CoordinatorSessionSnapshot {
        let status = if record.is_some() { "active" } else { "completed" };
        let (effort, effort_source) = record.map(CoordinatorTmuxRecord::resolved_effort).unwrap_or_default();
        let inbound_turns_measured = !self.intent_corrupted && !self.intent_read_error;
        let mut facts = BTreeMap::new();
        let mut gap = self.lost_data_gap.clone().or_else(|| self.list_gap.clone());
        for rollout in self.rollouts.values() {
            gap = gap.or_else(|| rollout.effective_gap());
            let Some(session) = &rollout.session else { continue };
            let is_root = self.root_session.as_deref() == Some(session);
            for (key, fact) in &rollout.facts {
                // Child lifecycle events belong to the child's own context, not
                // the coordinator's; skip them so they never emit empty slices.
                if !is_root && fact.input_tokens.is_none() {
                    continue;
                }
                let mut fact = fact.clone();
                fact.session_id = id.to_owned();
                fact.status = status.into();
                fact.spawn_token = record.map(|r| r.spawn_token.clone());
                fact.launched_model = record.map(|r| r.model.clone());
                fact.effort_value = effort.clone();
                fact.effort_source = effort_source.clone();
                // Child spend belongs to this coordinator; its context does not.
                // Follow `message_fact_slice`: zero peak is neutral under `max`
                // and zero compactions/inbound keep the root's sums known.
                if !is_root {
                    fact.peak_context_tokens = Some(0);
                    fact.context_unknown = false;
                    fact.compactions = Some(0);
                }
                fact.inbound_turns = inbound_turns_measured.then_some(0);
                facts.insert(format!("{session}:{key}"), fact);
            }
        }
        if inbound_turns_measured {
            for (&intent_id, &ts_s) in &self.delivered_engine_intents {
                let mut fact = slice(ts_s, None);
                fact.session_id = id.to_owned();
                fact.status = status.into();
                fact.spawn_token = record.map(|r| r.spawn_token.clone());
                fact.launched_model = record.map(|r| r.model.clone());
                fact.effort_value = effort.clone();
                fact.effort_source = effort_source.clone();
                fact.compactions = Some(0);
                fact.inbound_turns = Some(1);
                facts.insert(format!("inbound:{intent_id}"), fact);
            }
        }
        let has_measured_tokens = facts.values().any(|f| f.input_tokens.is_some());
        if !has_measured_tokens {
            let reason = gap
                .clone()
                .unwrap_or_else(|| "Codex has not reported token usage".to_owned());
            for fact in facts.values_mut() {
                fact.usage_unavailable = Some(reason.clone());
            }
        }
        let slices = if facts.is_empty() {
            let mut standin = slice(record.and_then(|r| r.spawned_at).unwrap_or(now), None);
            standin.session_id = id.into();
            standin.status = status.into();
            standin.spawn_token = record.map(|r| r.spawn_token.clone());
            standin.launched_model = record.map(|r| r.model.clone());
            standin.effort_value = effort.clone();
            standin.effort_source = effort_source.clone();
            standin.usage_unavailable = Some(
                gap.clone()
                    .unwrap_or_else(|| "Codex has not reported token usage".to_owned()),
            );
            vec![standin]
        } else {
            Vec::new()
        };
        CoordinatorSessionSnapshot::builder()
            .session_id(id)
            .status(status)
            .maybe_spawn_token(record.map(|r| r.spawn_token.clone()))
            .maybe_launched_model(record.map(|r| r.model.clone()))
            .maybe_experiment_arms(record.and_then(|r| r.experiment_arms.clone()))
            .maybe_effort_value(effort)
            .maybe_effort_source(effort_source)
            .slices(slices)
            .facts(facts)
            .full_replacement(false)
            .maybe_capture_gap(gap)
            .build()
    }
}

// Worker discovery intentionally caps a run at eight candidate rollouts. A
// long-lived coordinator can create many children, so walk its isolated home
// here while retaining the shared tail's no-symlink file handling.
async fn rollout_paths(home: &Path) -> std::io::Result<Vec<PathBuf>> {
    match tokio::fs::symlink_metadata(home).await {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(std::io::Error::other("Codex home is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let mut dirs = vec![home.join("sessions"), home.join("archived_sessions")];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        let metadata = match tokio::fs::symlink_metadata(&dir).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() {
            continue;
        }
        let mut entries = tokio::fs::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let kind = entry.file_type().await?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file()
                && entry.file_name().to_string_lossy().starts_with("rollout-")
                && entry.path().extension().is_some_and(|ext| ext == "jsonl")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Rollout {
    tail: TranscriptTail,
    session: Option<String>,
    model: Option<String>,
    #[builder(default)]
    facts: BTreeMap<String, CoordinatorUsageSlice>,
    context: Option<(i64, i64)>,
    gap: Option<String>,
    read_gap: Option<String>,
}

impl Rollout {
    fn new(path: PathBuf) -> Self {
        Self::builder().tail(TranscriptTail::new(path)).build()
    }

    fn effective_gap(&self) -> Option<String> {
        self.gap.clone().or_else(|| self.read_gap.clone())
    }

    async fn poll(&mut self) -> bool {
        let generation = self.tail.generation();
        match self.tail.poll_lenient().await {
            Ok(poll) => {
                let mut changed = self.read_gap.take().is_some() || !poll.values.is_empty();
                if poll.skipped_lines > 0 || generation != self.tail.generation() {
                    let gap = Some(
                        "Codex rollout was truncated or contained unreadable records; known usage retained".to_owned(),
                    );
                    if self.gap != gap {
                        self.gap = gap;
                        changed = true;
                    }
                }
                for value in poll.values {
                    self.ingest(&value);
                }
                changed
            }
            Err(error) => {
                let gap = Some(format!("Codex rollout unreadable: {error}"));
                if self.read_gap != gap {
                    self.read_gap = gap;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn ingest(&mut self, value: &Value) {
        let payload = &value["payload"];
        match value["type"].as_str() {
            Some("session_meta") => {
                self.session = payload["id"].as_str().map(str::to_owned);
            }
            Some("turn_context") => {
                self.model = payload["model"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned);
            }
            Some("event_msg") if self.session.is_some() => self.event(value),
            // token_usage_record and ACP prompt totals overlap token_count.
            _ => {}
        }
    }

    fn event(&mut self, value: &Value) {
        let Some(ts) = record_timestamp(value) else {
            self.gap = Some("Codex event omitted its timestamp".into());
            return;
        };
        let payload = &value["payload"];
        let mut fact = slice(ts, self.model.clone());
        fact.compactions = Some(0);
        fact.inbound_turns = Some(0);
        let key = match payload["type"].as_str() {
            Some("token_count") => {
                let total = &payload["info"]["total_token_usage"];
                if total.is_null() {
                    return;
                }
                if ["input_tokens", "output_tokens", "cached_input_tokens"]
                    .iter()
                    .any(|key| total[*key].as_i64().is_none_or(|n| n < 0))
                {
                    self.gap = Some("Codex usage omitted token counters".into());
                    return;
                }
                let usage = decode_codex_message_usage(total);
                let key = format!(
                    "tokens:{}:{}:{}:{:?}",
                    usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_creation_tokens
                );
                if self.facts.contains_key(&key) {
                    return;
                }
                let last = &payload["info"]["last_token_usage"];
                if ["input_tokens", "output_tokens", "cached_input_tokens"]
                    .iter()
                    .any(|key| last[*key].as_i64().is_none_or(|n| n < 0))
                {
                    self.gap = Some("Codex usage omitted per-call counters; hourly usage is incomplete".into());
                    return;
                }
                // Totals identify repeated rate-limit notifications. Spend is
                // the reported call, never a subtraction from an in-memory
                // baseline: that would overcount after a prefix is truncated
                // or a child inherits its parent's cumulative history.
                let delta = decode_codex_message_usage(last);
                fact.input_tokens = Some(delta.input_tokens);
                fact.output_tokens = Some(delta.output_tokens);
                fact.cache_read_tokens = Some(delta.cache_read_tokens);
                fact.cache_creation_tokens = delta.cache_creation_tokens;
                fact.rounds = Some(1);
                fact.peak_context_tokens = last["input_tokens"].as_i64().filter(|n| *n >= 0);
                fact.context_unknown = fact.peak_context_tokens.is_none();
                self.context = fact.peak_context_tokens.map(|used| (ts, used));
                key
            }
            Some("context_compacted") => {
                self.context = None;
                fact.compactions = Some(1);
                format!("compact:{}", value["timestamp"])
            }
            _ => return,
        };
        self.facts.entry(key).or_insert(fact);
    }
}

fn slice(ts: i64, model: Option<String>) -> CoordinatorUsageSlice {
    CoordinatorUsageSlice::builder()
        .session_id("")
        .source(SOURCE)
        .driver("codex")
        .maybe_model(model)
        .bucket_start_epoch_s(hour_bucket(ts))
        .first_event_at(ts)
        .last_event_at(ts)
        .build()
}

#[cfg(test)]
mod tests;
