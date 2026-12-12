//! Background coordinator accounting from the engine-owned ACP journal.
//! Result increments include subagents and internal calls. They are computed
//! before journalling, so replay never depends on earlier journal records.
use super::*;
use crate::work::bg_coordinator::BgCoordinatorRecord;
use boss_engine_coordinator_chat::{Direction, WireRecord};

const OWNER_FILE: &str = "usage-owner.json";
const SOURCE: &str = "acp_model_usage";
const USAGE_META: &str = "dev.spinyfin.boss/modelUsage";

pub(crate) fn write_owner(directory: &Path, record: &BgCoordinatorRecord) -> Result<()> {
    std::fs::write(directory.join(OWNER_FILE), serde_json::to_vec(record)?)?;
    Ok(())
}

pub(super) async fn owns_launch(directory: &Path, record: &CoordinatorTmuxRecord) -> bool {
    let Some(root) = directory.parent() else {
        return false;
    };
    let Some(generation) = &record.chat_generation_id else {
        return false;
    };
    let path = crate::bg_coordinator::environment::Paths::under(root)
        .generations
        .join(generation)
        .join(OWNER_FILE);
    let Ok(bytes) = tokio::fs::read(path).await else {
        return false;
    };
    serde_json::from_slice::<BgCoordinatorRecord>(&bytes).is_ok_and(|owner| owner.spawn_token == record.spawn_token)
}

/// Capture after host teardown, before generation retention can remove evidence.
pub(crate) async fn persist_retired(
    db: &WorkDb,
    paths: &crate::bg_coordinator::environment::Paths,
    owner: &BgCoordinatorRecord,
) -> Result<()> {
    let dir = paths.generations.join(&owner.generation_id);
    if !dir.join(OWNER_FILE).is_file() {
        return Ok(()); // An adopted, pre-journal-accounting generation.
    }
    let mut capture = Capture::new(&dir, owner.clone());
    capture.poll().await;
    let events = db.bg_coordinator_resolved_events_for_tokens(std::slice::from_ref(&owner.spawn_token))?;
    let snapshot = capture.snapshot(false, Some(&events));
    db.upsert_coordinator_session_usage(&snapshot)?;
    Ok(())
}

#[derive(Default)]
pub(super) struct JournalSource {
    captures: Mutex<HashMap<String, Capture>>,
}

#[derive(Default)]
pub(super) struct Collection {
    pub collection: CoordinatorUsageCollection,
    pub owned_tokens: HashSet<String>,
    pub session_ids: HashSet<String>,
}

impl JournalSource {
    pub async fn acknowledge(&self, sessions: &[String]) {
        for capture in self.captures.lock().await.values_mut() {
            if sessions.contains(&capture.session_id()) {
                capture.dirty = false;
            }
        }
    }

    pub async fn collect(&self, context: &CoordinatorUsageContext) -> Collection {
        let mut result = Collection::default();
        let Some(root) = context.bg_working_directory.as_ref().and_then(|p| p.parent()) else {
            return result;
        };
        let generations = crate::bg_coordinator::environment::Paths::under(root).generations;
        let Ok(mut dirs) = tokio::fs::read_dir(generations).await else {
            return result;
        };
        let mut captures = self.captures.lock().await;
        let mut present = HashSet::new();
        while let Ok(Some(entry)) = dirs.next_entry().await {
            let dir = entry.path();
            let Ok(bytes) = tokio::fs::read(dir.join(OWNER_FILE)).await else {
                continue;
            };
            let owner: BgCoordinatorRecord = match serde_json::from_slice(&bytes) {
                Ok(owner) => owner,
                Err(error) => {
                    tracing::warn!(?error, path = %dir.display(), "invalid coordinator usage owner");
                    continue;
                }
            };
            present.insert(owner.generation_id.clone());
            result.owned_tokens.insert(owner.spawn_token.clone());
            let active = context
                .bg_live_record
                .as_ref()
                .is_some_and(|r| r.spawn_token == owner.spawn_token);
            let events = context
                .bg_resolved_events
                .as_ref()
                .map(|by_token| by_token.get(&owner.spawn_token).map(Vec::as_slice).unwrap_or_default());
            let capture = captures
                .entry(owner.generation_id.clone())
                .or_insert_with(|| Capture::new(&dir, owner));
            capture.poll().await;
            let session_id = capture.session_id();
            result.session_ids.insert(session_id.clone());
            if active {
                result.collection.active_session_ids.push(session_id);
            }
            // Resolution facts can arrive without new driver output.
            let event_count = events.map(|events| events.len());
            if capture.dirty || capture.last_active != Some(active) || capture.last_event_count != event_count {
                result.collection.snapshots.push(capture.snapshot(active, events));
                capture.last_active = Some(active);
                capture.last_event_count = event_count;
                capture.dirty = true;
            }
        }
        captures.retain(|generation, _| present.contains(generation));
        result
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Capture {
    tail: TranscriptTail,
    owner: BgCoordinatorRecord,
    session: Option<String>,
    #[builder(default)]
    results: HashSet<String>,
    #[builder(default)]
    compaction_calls: HashSet<String>,
    #[builder(default)]
    pending_prompts: HashSet<String>,
    #[builder(default)]
    facts: BTreeMap<String, CoordinatorUsageSlice>,
    gap: Option<String>,
    #[builder(default)]
    work_started: bool,
    #[builder(default)]
    journal_present: bool,
    #[builder(default)]
    journal_incomplete: bool,
    #[builder(default)]
    last_seq: u64,
    #[builder(default = true)]
    dirty: bool,
    last_active: Option<bool>,
    last_event_count: Option<usize>,
}

impl Capture {
    fn new(dir: &Path, owner: BgCoordinatorRecord) -> Self {
        Self::builder()
            .tail(TranscriptTail::new(dir.join("wire.jsonl")))
            .owner(owner)
            .build()
    }

    fn session_id(&self) -> String {
        self.session
            .clone()
            .unwrap_or_else(|| format!("spawn:{}", self.owner.spawn_token))
    }

    async fn poll(&mut self) {
        if !self.tail.path().is_file() && !self.facts.is_empty() {
            self.gap = Some("Coordinator usage journal disappeared; known usage retained".into());
            self.dirty = true;
        }
        self.journal_present = self.tail.path().is_file();
        let generation = self.tail.generation();
        match self.tail.poll_lenient().await {
            Ok(poll) => {
                if self.journal_incomplete != poll.incomplete_tail {
                    self.journal_incomplete = poll.incomplete_tail;
                    self.dirty = true;
                }
                if poll.skipped_lines > 0 || generation != self.tail.generation() {
                    self.gap = Some(
                        "Coordinator usage journal was truncated or contained unreadable records; known usage retained"
                            .into(),
                    );
                    self.dirty = true;
                }
                for value in poll.values {
                    match serde_json::from_value::<WireRecord>(value) {
                        Ok(record) if record.invalid.is_none() => self.apply(&record),
                        _ => {
                            self.gap = Some("Coordinator usage journal contains an invalid wire record".into());
                            self.dirty = true;
                        }
                    }
                }
            }
            Err(error) => {
                self.gap = Some(format!("Coordinator usage journal unreadable: {error}"));
                self.dirty = true;
            }
        }
    }

    fn apply(&mut self, record: &WireRecord) {
        if record.seq != self.last_seq.saturating_add(1) {
            self.gap =
                Some("Coordinator usage journal has missing or reordered records; known usage is a floor".into());
            self.dirty = true;
        }
        self.last_seq = record.seq;
        let Ok(rpc) = serde_json::from_str::<Value>(&record.line) else {
            self.gap = Some("Coordinator usage journal contains an invalid driver message".into());
            self.dirty = true;
            return;
        };
        if record.dir == Direction::ToAgent {
            if rpc["method"] == "session/prompt" {
                self.work_started = true;
                self.pending_prompts.insert(rpc["id"].to_string());
                self.dirty = true;
            }
            return;
        }
        if rpc.get("method").is_none() && self.pending_prompts.remove(&rpc["id"].to_string()) {
            self.dirty = true;
            if !rpc["error"].is_null() {
                self.gap = Some("Driver prompt failed; known usage may omit its unfinished work".into());
            }
        }
        if let Some(session) = rpc["result"]["sessionId"].as_str() {
            self.session = Some(session.to_owned());
            self.dirty = true;
        }
        if rpc["method"] != "session/update" {
            return;
        }
        let params = &rpc["params"];
        if params["sessionId"].as_str() != self.session.as_deref() {
            return;
        }
        let Ok(timestamp) = i64::try_from(record.ts_ms / 1000) else {
            self.gap = Some("Coordinator usage result has no valid journal timestamp".into());
            self.dirty = true;
            return;
        };
        let update = &params["update"];
        if matches!(
            update["sessionUpdate"].as_str(),
            Some(
                "agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update" | "async_task_spawned"
            )
        ) {
            // Autonomous work can start without a client prompt and end before a result.
            self.work_started = true;
            self.dirty = true;
        }
        if update["sessionUpdate"] == "usage_update" && update["_meta"]["dev.spinyfin.boss/contextKnown"] != false {
            // Context readings are never spend. Ignore old adapter zero placeholders.
            if let Some(used) = update["used"].as_i64().filter(|used| *used > 0) {
                let key = format!("context:{}", hour_bucket(timestamp));
                let mut fact = self.slice(timestamp);
                fact.peak_context_tokens = Some(used).max(self.facts.get(&key).and_then(|f| f.peak_context_tokens));
                self.facts.insert(key, fact);
                self.dirty = true;
            }
        }
        if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update"))
            && update["parentToolCallId"].is_null()
            && update.pointer("/_meta/boss/agentSessionId").is_none()
            && let Some(id) = update["toolCallId"].as_str()
        {
            if update.pointer("/_meta/jetbrains/air/contextCompaction").is_some()
                || update["name"]
                    .as_str()
                    .or_else(|| update.pointer("/_meta/claudeCode/toolName").and_then(Value::as_str))
                    .is_some_and(|name| name.eq_ignore_ascii_case("compact"))
            {
                self.compaction_calls.insert(id.to_owned());
            }
            let key = format!("compaction:{id}");
            if self.compaction_calls.contains(id) && update["status"] == "completed" && !self.facts.contains_key(&key) {
                let mut fact = self.slice(timestamp);
                fact.compactions = Some(1);
                self.facts.insert(key, fact);
                self.dirty = true;
            }
        }
        let usage = &update["_meta"][USAGE_META];
        if usage.is_null() {
            return;
        }
        let Some(id) = usage["resultId"].as_str() else {
            self.gap = Some("Driver result omitted its usage identity; known usage is a floor".into());
            self.dirty = true;
            return;
        };
        if !self.results.insert(id.to_owned()) {
            return;
        }
        let Some(models) = usage["models"].as_object().filter(|m| !m.is_empty()) else {
            self.gap = Some("Driver result omitted per-model usage; known usage is a floor".into());
            self.dirty = true;
            return;
        };
        for (index, (model, counters)) in models.iter().enumerate() {
            let delta = [
                "inputTokens",
                "outputTokens",
                "cacheCreationInputTokens",
                "cacheReadInputTokens",
            ]
            .map(|key| counters[key].as_i64().filter(|n| *n >= 0));
            if delta.iter().any(Option::is_none) {
                self.gap = Some("Driver result omitted token classes; known usage is a floor".into());
            }
            let mut slice = self.slice(timestamp);
            slice.model = Some(model.clone());
            // Driver-reported calls belong to the result, not to each model entry.
            slice.rounds = if index == 0 {
                usage["rounds"].as_i64().filter(|n| *n >= 0)
            } else {
                Some(0)
            };
            slice.peak_context_tokens = if index == 0 {
                self.facts
                    .get(&format!("context:{}", hour_bucket(timestamp)))
                    .and_then(|f| f.peak_context_tokens)
            } else {
                Some(0)
            };
            slice.context_unknown = index == 0 && slice.peak_context_tokens.is_none();
            slice.input_tokens = delta[0];
            slice.output_tokens = delta[1];
            slice.cache_creation_tokens = delta[2];
            slice.cache_read_tokens = delta[3];
            if delta.iter().all(Option::is_none) {
                slice.usage_unavailable = Some("Driver result omitted token counters".into());
            }
            self.facts.insert(format!("acp:{id}:{model}"), slice);
        }
        self.dirty = true;
    }

    fn slice(&self, ts: i64) -> CoordinatorUsageSlice {
        CoordinatorUsageSlice::builder()
            .kind(BG_COORDINATOR_USAGE_KIND)
            .session_id(self.session_id())
            .spawn_token(&self.owner.spawn_token)
            .source(SOURCE)
            .driver(DRIVER_SLUG_CLAUDE)
            .launched_model(&self.owner.model)
            .maybe_effort_value(self.owner.effort.clone())
            .maybe_effort_source(self.owner.effort_source.clone())
            .bucket_start_epoch_s(hour_bucket(ts))
            .first_event_at(ts)
            .last_event_at(ts)
            .compactions(0)
            .build()
    }

    fn snapshot(&self, active: bool, events: Option<&[BgResolvedGatekeeperEvent]>) -> CoordinatorSessionSnapshot {
        let status = if active { "active" } else { "completed" };
        let mut facts = self.facts.clone();
        for fact in facts.values_mut() {
            fact.status = status.to_owned();
            fact.inbound_turns = events.map(|_| 0);
        }
        if let Some(events) = events {
            for event in events {
                let mut fact = self.slice(event.resolved_at_epoch_s);
                fact.status = status.to_owned();
                fact.inbound_turns = Some(1);
                facts.insert(format!("gatekeeper:{}", event.event_id), fact);
            }
        }
        let gap = self
            .gap
            .clone()
            .or_else(|| {
                (!active && self.journal_incomplete)
                    .then(|| "Session ended with an incomplete wire record; known usage is a floor".to_owned())
            })
            .or_else(|| {
                (!active && !self.pending_prompts.is_empty())
                    .then(|| "Session ended with an unfinished driver prompt; known usage is a floor".to_owned())
            });
        let mut snapshot = CoordinatorSessionSnapshot::builder()
            .kind(BG_COORDINATOR_USAGE_KIND)
            .session_id(self.session_id())
            .spawn_token(&self.owner.spawn_token)
            .status(status)
            .launched_model(&self.owner.model)
            .maybe_effort_value(self.owner.effort.clone())
            .maybe_effort_source(self.owner.effort_source.clone())
            .maybe_capture_gap(gap)
            .full_replacement(false)
            .facts_complete(false)
            .build();
        let has_usage = self.facts.keys().any(|key| key.starts_with("acp:"));
        if has_usage {
            let mut status_fact = self.slice(self.owner.started_at);
            status_fact.status = status.to_owned();
            facts.insert("usage-status".into(), status_fact);
        } else {
            let reason = if self.session.is_none() {
                "Background coordinator launch has no established driver session; usage unknown"
            } else {
                "Background coordinator driver has not reported token usage; usage unknown"
            };
            let mut slice = self.slice(self.owner.started_at);
            slice.status = status.to_owned();
            let known_zero = !active
                && self.journal_present
                && self.gap.is_none()
                && !self.journal_incomplete
                && !self.work_started
                && self.results.is_empty();
            if known_zero {
                slice.input_tokens = Some(0);
                slice.output_tokens = Some(0);
                slice.cache_creation_tokens = Some(0);
                slice.cache_read_tokens = Some(0);
            } else {
                slice.usage_unavailable = Some(reason.to_owned());
            }
            facts.insert("usage-status".into(), slice);
        }
        snapshot.facts = Some(facts);
        snapshot
    }
}

#[cfg(test)]
mod tests;
