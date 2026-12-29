//! Reported usage in Grok ACP turns, Antigravity planner steps, and Kiro
//! native credit records.
//!
//! Keep optional categories optional: neither Grok nor Antigravity reports
//! cache writes, and Kiro reports credits (never exact token classes), so a
//! Kiro transcript leaves every token column unknown (`None`) and folds its
//! overlapping credit records strictly by `(session_id, turn_id, portion)`
//! identity — never by comparing floating-point amounts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use boss_engine_storage_values::provider_credits::{
    ProviderCreditAmount, ProviderCreditPortion, ProviderCreditRecord, ProviderCreditSource, ProviderCreditUnit,
};
use boss_protocol::RoundTokens;
use serde_json::{Map, Value};

use super::context_shape::CallContext;
use super::{RunCostSnapshot, SYNTHETIC_MODEL, nonnegative_i64};

const GROK_SUMMARY_ID: &str = "grok:summary";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeRecordOrigin {
    Transcript,
    GrokTurnUsage,
    Sidecar,
    BedrockStep,
}

#[derive(Debug, Clone)]
struct NativeRecord {
    origin: NativeRecordOrigin,
    snapshot: RunCostSnapshot,
}

#[derive(Debug, Default)]
pub(super) struct NativeUsage {
    // Step indices and prompt IDs are scoped to a transcript, never the process.
    records: BTreeMap<(PathBuf, String), NativeRecord>,
    kiro: KiroCredits,
}

impl NativeUsage {
    pub(super) fn ingest(&mut self, path: &Path, value: &Value) {
        self.kiro.ingest(path, value);
        let parsed = if value.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE") {
            let Some(index) = planner_step_index(value) else {
                return;
            };
            let input_tokens = count(value, "input_tokens");
            let output_tokens = count(value, "output_tokens");
            let cache_read_tokens = count(value, "cache_read_tokens");
            if is_aborted_unmeasured_planner_step(value, input_tokens, output_tokens, cache_read_tokens) {
                return;
            }
            let snapshot = RunCostSnapshot {
                model: clean_model_name(value.get("model").and_then(Value::as_str)),
                input_tokens,
                output_tokens,
                cache_read_tokens,
                rounds: Some(1),
                ..Default::default()
            };
            Some((format!("agy:{index}"), snapshot, NativeRecordOrigin::Transcript))
        } else if path.file_name().and_then(|name| name.to_str()) == Some("usage.jsonl") {
            bedrock(value)
        } else {
            grok(value)
        };
        if let Some((id, snapshot, origin)) = parsed {
            let scope = grok_turn_scope(path, &id);
            let key = (scope, id);
            if origin == NativeRecordOrigin::GrokTurnUsage
                && let Some(existing) = self.records.get_mut(&key)
            {
                if existing.origin == NativeRecordOrigin::GrokTurnUsage {
                    // Usage updates have no verified per-call delta contract.
                    // Keep the latest snapshot for this turn, even for one call.
                    existing.snapshot = snapshot;
                }
                // `turn_completed` and sidecar rows are the complete turn.
                return;
            }
            self.records.insert(key, NativeRecord { origin, snapshot });
        }
    }

    /// Ingest a Grok `usage.json` (`SessionUsageFile`) sidecar sitting beside
    /// `updates_path`. Turn entries share the `(updates_path, "grok:<turnId>")`
    /// key with `updates.jsonl` `turn_completed` records so polling both never
    /// double-counts a completed turn while still recovering turns whose
    /// `updates.jsonl` lacked `turn_completed` (e.g. mid-turn kill or crash).
    ///
    /// Each successful read replaces prior sidecar-only records for this
    /// session; transcript-origin records are never removed because the
    /// `updates.jsonl` tail is incremental and will not re-read them. The
    /// session `grok:summary` is stored beside the per-turn records and the
    /// exclusive view (summary vs per-turn sum, whichever has more known
    /// tokens) is chosen at `snapshot()` time, so the result does not depend on
    /// poll order or on an unreadable sidecar in between. Turns without a real
    /// `turnId`/`prompt_id` are skipped rather than keyed as `turn-{n}` /
    /// `idx-{idx}`, which cannot match `updates.jsonl` prompt ids.
    pub(super) fn ingest_grok_usage_file(&mut self, updates_path: &Path, value: &Value) {
        let scope = grok_turn_scope(updates_path, "grok:");
        self.records
            .retain(|(record_scope, _), record| record_scope != &scope || record.origin != NativeRecordOrigin::Sidecar);

        if let Some(turns) = value.get("turns").and_then(Value::as_array) {
            for turn in turns {
                let Some(id) = turn
                    .get("turnId")
                    .or_else(|| turn.get("prompt_id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let Some(snapshot) = decode_grok_usage_object(turn, value.get("primaryModelId")) else {
                    continue;
                };
                // A `turn_completed` row for the same turn is the complete turn;
                // a partial `turn_usage` accumulation is superseded by the sidecar.
                let key = (scope.clone(), format!("grok:{id}"));
                if self
                    .records
                    .get(&key)
                    .is_some_and(|existing| existing.origin == NativeRecordOrigin::Transcript)
                {
                    continue;
                }
                self.records.insert(
                    key,
                    NativeRecord {
                        origin: NativeRecordOrigin::Sidecar,
                        snapshot,
                    },
                );
            }
        }

        if let Some(snapshot) = decode_grok_usage_object(value, value.get("primaryModelId")) {
            self.records.insert(
                (scope, GROK_SUMMARY_ID.to_owned()),
                NativeRecord {
                    origin: NativeRecordOrigin::Sidecar,
                    snapshot,
                },
            );
        }
    }

    /// Records that contribute to the run total. Per scope, Grok per-turn
    /// records and the session `grok:summary` are exclusive: the summary is
    /// used only when its known token total exceeds the per-turn sum
    /// (truncated or killed `updates.jsonl`).
    fn effective_records(&self) -> Vec<&NativeRecord> {
        let mut summary_wins: BTreeSet<&PathBuf> = BTreeSet::new();
        for ((scope, id), row) in &self.records {
            if id != GROK_SUMMARY_ID {
                continue;
            }
            let per_turn: i64 = self
                .records
                .iter()
                .filter(|((s, i), _)| s == scope && i != GROK_SUMMARY_ID && i.starts_with("grok:"))
                .map(|(_, r)| snapshot_known_tokens(&r.snapshot))
                .sum();
            if snapshot_known_tokens(&row.snapshot) > per_turn {
                summary_wins.insert(scope);
            }
        }
        self.records
            .iter()
            .filter(|((scope, id), _)| {
                if !id.starts_with("grok:") {
                    return true;
                }
                if summary_wins.contains(scope) {
                    id == GROK_SUMMARY_ID
                } else {
                    id != GROK_SUMMARY_ID
                }
            })
            .map(|(_, row)| row)
            .collect()
    }

    pub(super) fn observe_kiro_session_json(&mut self, transcript_path: &Path, value: &Value) {
        self.kiro.observe_session_json(transcript_path, value);
    }

    pub(super) fn merge_from(&mut self, other: &Self) {
        self.records.extend(other.records.clone());
        self.kiro.merge_from(&other.kiro);
    }

    pub(super) fn has_kiro_credits(&self) -> bool {
        !self.kiro.entries.is_empty()
    }

    pub(super) fn provider_credit_records(&self) -> Vec<ProviderCreditRecord> {
        self.kiro.records()
    }

    pub(super) fn snapshot(&self) -> Option<RunCostSnapshot> {
        let effective = self.effective_records();
        if effective.is_empty() {
            return self.kiro.snapshot();
        }
        // Missing usage on even one response makes that category incomplete.
        // Do not present the remaining responses as the complete run total.
        let sum = |field: fn(&RunCostSnapshot) -> Option<i64>| {
            effective.iter().try_fold(0_i64, |total, row| {
                field(&row.snapshot).map(|n| total.saturating_add(n))
            })
        };
        let models: BTreeSet<_> = effective
            .iter()
            .filter_map(|row| row.snapshot.model.as_deref())
            .collect();
        // A single-record multi-model turn (Grok `modelUsage` with several keys)
        // carries its own mixed flag because its names are not kept per row.
        let model_mixed = models.len() > 1 || effective.iter().any(|row| row.snapshot.model_mixed);
        // Exactly one observed model is reported even when other rows omit
        // the model: the transcript did name it.
        let model = (models.len() == 1 && !model_mixed).then(|| (*models.first().unwrap()).to_owned());
        let input_tokens = sum(|row| row.input_tokens);
        let output_tokens = sum(|row| row.output_tokens);
        let cache_read_tokens = sum(|row| row.cache_read_tokens);
        let cache_creation_tokens = effective
            .iter()
            .any(|row| row.snapshot.cache_creation_tokens.is_some())
            .then(|| sum(|row| row.cache_creation_tokens))
            .flatten();
        Some(RunCostSnapshot {
            full_replacement: true,
            model_mixed,
            model,
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            rounds: sum(|row| row.rounds),
            agent_active_ms: sum(|row| row.agent_active_ms),
            usage_unavailable: (input_tokens.is_none()
                || output_tokens.is_none()
                || cache_read_tokens.is_none()
                || effective.iter().any(|row| {
                    row.origin == NativeRecordOrigin::BedrockStep && row.snapshot.cache_creation_tokens.is_none()
                }))
            .then(|| "One or more provider responses omit valid token usage".into()),
            ..Default::default()
        })
    }
}

/// One plugin step, including task subagents and automatic compaction. The
/// compound identity is encoded without delimiter collisions and remains
/// scoped to this run's sidecar across incremental polling and replay.
fn bedrock(value: &Value) -> Option<(String, RunCostSnapshot, NativeRecordOrigin)> {
    let identity =
        ["session_id", "message_id", "part_id"].map(|key| value.get(key)?.as_str().filter(|id| !id.is_empty()));
    let [Some(session), Some(message), Some(part)] = identity else {
        return None;
    };
    Some((
        format!("bedrock:{}", serde_json::json!([session, message, part])),
        RunCostSnapshot {
            model: clean_model_name(value.get("model").and_then(Value::as_str)),
            input_tokens: count(value, "input_tokens"),
            // OpenRouter's harness counts reasoning apart from output and its
            // plugin writes it as a field of its own; a Bedrock row has none.
            output_tokens: count(value, "output_tokens")
                .map(|output| output.saturating_add(count(value, "reasoning_tokens").unwrap_or(0))),
            cache_creation_tokens: count(value, "cache_write_tokens"),
            cache_read_tokens: count(value, "cache_read_tokens"),
            rounds: Some(1),
            ..Default::default()
        },
        NativeRecordOrigin::BedrockStep,
    ))
}

#[derive(Debug, Clone)]
struct KiroCreditEntry {
    amount: f64,
    source: ProviderCreditSource,
    cli_version: Option<String>,
}

/// Folds Kiro's overlapping native credit representations (`turn_completion`,
/// `metadata.meteringUsage`, `usage_summary`, cumulative `session_usage`, and
/// cumulative `session_metadata` `creditSplit`) by `(session_id, turn_id,
/// portion)` identity. Never compares credit amounts and never writes any token
/// column.
#[derive(Debug, Default)]
struct KiroCredits {
    entries: BTreeMap<(String, Option<String>, ProviderCreditPortion), KiroCreditEntry>,
    observed_models: BTreeSet<String>,
    session_cli_versions: BTreeMap<String, String>,
    path_session_ids: BTreeMap<PathBuf, String>,
}

impl KiroCredits {
    fn observe_session_json(&mut self, transcript_path: &Path, value: &Value) {
        let Some(obj) = value.as_object() else {
            return;
        };
        let session_id = opt_str(obj, "sessionId")
            .or_else(|| opt_str(obj, "session_id"))
            .or_else(|| opt_str(obj, "id"))
            .map(str::to_owned)
            .or_else(|| path_derived_session_id(transcript_path));
        if let Some(id) = session_id {
            self.path_session_ids.insert(transcript_path.to_owned(), id.clone());
            if let Some(version) = extract_cli_version(obj, None) {
                self.record_session_cli_version(&id, &version);
            }
        }
        if let Some(model) = extract_kiro_model(obj, None) {
            self.observed_models.insert(model);
        }
    }

    fn ingest(&mut self, path: &Path, value: &Value) {
        let Some(root) = value.as_object() else {
            return;
        };
        // Skip envelopes owned by other drivers so their payload fields can
        // never be misread as Kiro records.
        if let Some(top_type) = opt_str(root, "type")
            && matches!(
                top_type,
                "assistant"
                    | "system"
                    | "event_msg"
                    | "turn_context"
                    | "response_item"
                    | "token_usage_record"
                    | "compacted"
                    | "PLANNER_RESPONSE"
            )
        {
            return;
        }
        let payload = root.get("payload").and_then(Value::as_object);
        let body = payload.unwrap_or(root);
        let record_type = opt_str(body, "type");

        let is_kiro_record = matches!(
            record_type,
            Some(
                "usage_summary"
                    | "session_metadata"
                    | "turn_completion"
                    | "session_usage"
                    | "metadata"
                    | "turn_start"
                    | "turn_end"
            )
        ) || body.contains_key("meteringUsage")
            || body
                .get("metadata")
                .and_then(Value::as_object)
                .is_some_and(|meta| meta.contains_key("meteringUsage"));
        if !is_kiro_record {
            return;
        }

        let Some(session_id) = self.resolve_session_id(path, root, body) else {
            return;
        };
        if let Some(model) = extract_kiro_model(body, Some(root)) {
            self.observed_models.insert(model);
        }
        let cli_version = extract_cli_version(body, Some(root));
        if let Some(version) = cli_version.as_deref() {
            self.record_session_cli_version(&session_id, version);
        }
        let effective_version = cli_version.or_else(|| self.session_cli_versions.get(&session_id).cloned());

        match record_type {
            Some("usage_summary") => {
                if let Some(turn_id) = extract_turn_id(body, root)
                    && let Some(amount) = extract_usage_summary_credits(body)
                {
                    self.record_entry(
                        session_id,
                        Some(turn_id),
                        ProviderCreditPortion::Main,
                        amount,
                        ProviderCreditSource::UsageSummary,
                        effective_version,
                    );
                }
            }
            Some("session_metadata") => {
                let key = opt_str(body, "key");
                if key == Some("creditSplit") {
                    if let Some(split) = body.get("value").and_then(Value::as_object) {
                        for (portion, amount) in extract_split_portions(split) {
                            self.record_entry(
                                session_id.clone(),
                                None,
                                portion,
                                amount,
                                ProviderCreditSource::CreditSplit,
                                effective_version.clone(),
                            );
                        }
                    }
                } else if matches!(key, Some("modelId" | "model"))
                    && let Some(model) = body.get("value").and_then(Value::as_str).and_then(valid_kiro_model)
                {
                    self.observed_models.insert(model.to_owned());
                } else if matches!(key, Some("cliVersion" | "cli_version"))
                    && let Some(version) = body.get("value").and_then(Value::as_str).map(str::trim)
                    && !version.is_empty()
                {
                    self.record_session_cli_version(&session_id, version);
                }
            }
            Some("turn_completion") => {
                if let Some(turn_id) = extract_turn_id(body, root) {
                    for (portion, amount) in extract_credit_amounts_from_object(body) {
                        self.record_entry(
                            session_id.clone(),
                            Some(turn_id.clone()),
                            portion,
                            amount,
                            ProviderCreditSource::TurnCompletion,
                            effective_version.clone(),
                        );
                    }
                }
            }
            Some("session_usage") => {
                for (portion, amount) in extract_credit_amounts_from_object(body) {
                    self.record_entry(
                        session_id.clone(),
                        None,
                        portion,
                        amount,
                        ProviderCreditSource::SessionUsage,
                        effective_version.clone(),
                    );
                }
            }
            _ => {
                // `metadata.meteringUsage` (either `type == "metadata"` with a
                // `meteringUsage` field, or a nested `metadata.meteringUsage`
                // object on another Kiro record).
                let meta_obj = body.get("metadata").and_then(Value::as_object);
                let metering = body
                    .get("meteringUsage")
                    .or_else(|| meta_obj.and_then(|meta| meta.get("meteringUsage")));
                let Some(metering) = metering else {
                    return;
                };
                let amounts = extract_metering_usage(metering);
                if amounts.is_empty() {
                    return;
                }
                let turn_id =
                    extract_turn_id(body, root).or_else(|| meta_obj.and_then(|meta| extract_turn_id(meta, root)));
                let explicit_cumulative = opt_str(body, "scope") == Some("session")
                    || body.get("cumulative").and_then(Value::as_bool) == Some(true)
                    || meta_obj.is_some_and(|meta| {
                        opt_str(meta, "scope") == Some("session")
                            || meta.get("cumulative").and_then(Value::as_bool) == Some(true)
                    });
                let scope_turn_id = match (turn_id, explicit_cumulative) {
                    (Some(id), false) => Some(id),
                    (None, true) => None,
                    _ => return,
                };
                for (portion, amount) in amounts {
                    self.record_entry(
                        session_id.clone(),
                        scope_turn_id.clone(),
                        portion,
                        amount,
                        ProviderCreditSource::MeteringUsage,
                        effective_version.clone(),
                    );
                }
            }
        }
    }

    fn resolve_session_id(&self, path: &Path, root: &Map<String, Value>, body: &Map<String, Value>) -> Option<String> {
        opt_str(body, "sessionId")
            .or_else(|| opt_str(body, "session_id"))
            .or_else(|| opt_str(root, "sessionId"))
            .or_else(|| opt_str(root, "session_id"))
            .or_else(|| {
                body.get("metadata")
                    .and_then(Value::as_object)
                    .and_then(|meta| opt_str(meta, "sessionId").or_else(|| opt_str(meta, "session_id")))
            })
            .map(str::to_owned)
            .or_else(|| self.path_session_ids.get(path).cloned())
            .or_else(|| path_derived_session_id(path))
    }

    fn record_session_cli_version(&mut self, session_id: &str, version: &str) {
        self.session_cli_versions
            .insert(session_id.to_owned(), version.to_owned());
        for ((entry_session, _, _), entry) in &mut self.entries {
            if entry_session == session_id && entry.cli_version.is_none() {
                entry.cli_version = Some(version.to_owned());
            }
        }
    }

    fn record_entry(
        &mut self,
        session_id: String,
        turn_id: Option<String>,
        portion: ProviderCreditPortion,
        amount: f64,
        source: ProviderCreditSource,
        cli_version: Option<String>,
    ) {
        let key = (session_id, turn_id, portion);
        if let Some(existing) = self.entries.get_mut(&key) {
            let incoming_version = cli_version.or_else(|| existing.cli_version.clone());
            // Native `usage_summary` is the canonical per-turn source; an
            // overlapping stream `turn_completion` or `meteringUsage` for the
            // same `(session_id, turn_id, portion)` never replaces it.
            if key.1.is_some()
                && existing.source == ProviderCreditSource::UsageSummary
                && source != ProviderCreditSource::UsageSummary
            {
                existing.cli_version = incoming_version;
                return;
            }
            *existing = KiroCreditEntry {
                amount,
                source,
                cli_version: incoming_version,
            };
        } else {
            self.entries.insert(
                key,
                KiroCreditEntry {
                    amount,
                    source,
                    cli_version,
                },
            );
        }
    }

    fn merge_from(&mut self, other: &Self) {
        self.observed_models.extend(other.observed_models.iter().cloned());
        self.path_session_ids
            .extend(other.path_session_ids.iter().map(|(k, v)| (k.clone(), v.clone())));
        for (session, version) in &other.session_cli_versions {
            self.record_session_cli_version(session, version);
        }
        for ((session_id, turn_id, portion), entry) in &other.entries {
            self.record_entry(
                session_id.clone(),
                turn_id.clone(),
                *portion,
                entry.amount,
                entry.source,
                entry.cli_version.clone(),
            );
        }
    }

    fn records(&self) -> Vec<ProviderCreditRecord> {
        #[derive(Default)]
        struct GroupedCreditRecord {
            cli_version: Option<String>,
            amounts: Vec<ProviderCreditAmount>,
        }
        let mut grouped: BTreeMap<(&str, Option<&str>), GroupedCreditRecord> = BTreeMap::new();
        for ((session_id, turn_id, portion), entry) in &self.entries {
            let slot = grouped.entry((session_id.as_str(), turn_id.as_deref())).or_default();
            if slot.cli_version.is_none() && entry.cli_version.is_some() {
                slot.cli_version = entry.cli_version.clone();
            }
            slot.amounts.push(ProviderCreditAmount {
                portion: *portion,
                amount: entry.amount,
                source: entry.source,
            });
        }
        grouped
            .into_iter()
            .map(|((session_id, turn_id), record)| ProviderCreditRecord {
                unit: ProviderCreditUnit::KiroCredit,
                session_id: session_id.to_owned(),
                turn_id: turn_id.map(str::to_owned),
                cli_version: record
                    .cli_version
                    .or_else(|| self.session_cli_versions.get(session_id).cloned()),
                amounts: record.amounts,
            })
            .collect()
    }

    /// Kiro reports credits, never exact token classes. Emit a snapshot only to
    /// propagate observed model identity while keeping every token column
    /// strictly `None` (SQL `NULL`).
    fn snapshot(&self) -> Option<RunCostSnapshot> {
        if self.observed_models.is_empty() {
            return None;
        }
        let model_mixed = self.observed_models.len() > 1;
        let model = (!model_mixed).then(|| self.observed_models.iter().next().unwrap().clone());
        Some(RunCostSnapshot {
            model_mixed,
            model,
            ..Default::default()
        })
    }
}

fn opt_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_kiro_model(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && trimmed != "auto" && trimmed != "<synthetic>").then_some(trimmed)
}

fn extract_kiro_model(primary: &Map<String, Value>, fallback: Option<&Map<String, Value>>) -> Option<String> {
    for obj in std::iter::once(primary).chain(fallback) {
        for key in ["modelId", "model_id", "model"] {
            if let Some(model) = opt_str(obj, key).and_then(valid_kiro_model) {
                return Some(model.to_owned());
            }
        }
        if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
            for key in ["modelId", "model_id", "model"] {
                if let Some(model) = opt_str(meta, key).and_then(valid_kiro_model) {
                    return Some(model.to_owned());
                }
            }
        }
    }
    None
}

fn extract_cli_version(primary: &Map<String, Value>, fallback: Option<&Map<String, Value>>) -> Option<String> {
    for obj in std::iter::once(primary).chain(fallback) {
        for key in ["cliVersion", "cli_version"] {
            if let Some(version) = opt_str(obj, key) {
                return Some(version.to_owned());
            }
        }
        if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
            for key in ["cliVersion", "cli_version"] {
                if let Some(version) = opt_str(meta, key) {
                    return Some(version.to_owned());
                }
            }
        }
        if let Some(version) = obj
            .get("_meta")
            .and_then(|meta| {
                meta.pointer("/kiro/cliVersion")
                    .or_else(|| meta.pointer("/kiro/cli_version"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(version.to_owned());
        }
    }
    None
}

fn extract_turn_id(body: &Map<String, Value>, root: &Map<String, Value>) -> Option<String> {
    for key in [
        "turnId",
        "turn_id",
        "executionId",
        "execution_id",
        "promptId",
        "prompt_id",
    ] {
        if let Some(id) = opt_str(body, key) {
            return Some(id.to_owned());
        }
    }
    for key in [
        "turnId",
        "turn_id",
        "executionId",
        "execution_id",
        "promptId",
        "prompt_id",
    ] {
        if let Some(id) = opt_str(root, key) {
            return Some(id.to_owned());
        }
    }
    None
}

fn path_derived_session_id(path: &Path) -> Option<String> {
    if path.file_name().and_then(|name| name.to_str()) == Some("messages.jsonl")
        && let Some(parent_name) = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
    {
        return Some(parent_name.to_owned());
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .map(str::to_owned)
}

fn nonnegative_f64(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn is_credit_unit(unit: &str) -> bool {
    matches!(unit.trim().to_ascii_lowercase().as_str(), "credit" | "credits")
}

fn parse_portion_name(raw: &str) -> Option<ProviderCreditPortion> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "main" => Some(ProviderCreditPortion::Main),
        "auxiliary" => Some(ProviderCreditPortion::Auxiliary),
        "delegated" => Some(ProviderCreditPortion::Delegated),
        _ => None,
    }
}

fn extract_split_portions(obj: &Map<String, Value>) -> Vec<(ProviderCreditPortion, f64)> {
    let mut out = Vec::new();
    for (key, portion) in [
        ("main", ProviderCreditPortion::Main),
        ("auxiliary", ProviderCreditPortion::Auxiliary),
        ("delegated", ProviderCreditPortion::Delegated),
    ] {
        if let Some(amount) = obj.get(key).and_then(nonnegative_f64) {
            out.push((portion, amount));
        }
    }
    out
}

fn extract_usage_summary_credits(body: &Map<String, Value>) -> Option<f64> {
    let items = body.get("promptTurnSummaries").and_then(Value::as_array)?;
    let mut total = 0.0;
    let mut saw_credit = false;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if opt_str(obj, "unit").is_some_and(is_credit_unit)
            && let Some(amount) = obj.get("usage").and_then(nonnegative_f64)
        {
            total += amount;
            saw_credit = true;
        }
    }
    saw_credit.then_some(total)
}

fn extract_metering_usage(value: &Value) -> Vec<(ProviderCreditPortion, f64)> {
    let Value::Array(items) = value else {
        return Vec::new();
    };
    let mut totals: BTreeMap<ProviderCreditPortion, f64> = BTreeMap::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if !opt_str(obj, "unit").is_some_and(is_credit_unit) {
            continue;
        }
        let Some(amount) = obj.get("usage").and_then(nonnegative_f64) else {
            continue;
        };
        let portion = opt_str(obj, "portion")
            .and_then(parse_portion_name)
            .unwrap_or(ProviderCreditPortion::Main);
        *totals.entry(portion).or_insert(0.0) += amount;
    }
    totals.into_iter().collect()
}

fn extract_credit_amounts_from_object(body: &Map<String, Value>) -> Vec<(ProviderCreditPortion, f64)> {
    if let Some(split) = body.get("creditSplit").and_then(Value::as_object) {
        let portions = extract_split_portions(split);
        if !portions.is_empty() {
            return portions;
        }
    }
    if let Some(amount) = body.get("credits").and_then(nonnegative_f64) {
        return vec![(ProviderCreditPortion::Main, amount)];
    }
    if let Some(metering) = body.get("meteringUsage") {
        let amounts = extract_metering_usage(metering);
        if !amounts.is_empty() {
            return amounts;
        }
    }
    Vec::new()
}

fn grok_turn_scope(path: &Path, id: &str) -> PathBuf {
    if id.starts_with("grok:") && path.file_name().and_then(|name| name.to_str()) == Some("usage.json") {
        path.with_file_name("updates.jsonl")
    } else {
        path.to_owned()
    }
}

fn clean_model_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|model| !model.is_empty() && *model != SYNTHETIC_MODEL)
        .map(str::to_owned)
}

/// An Antigravity `PLANNER_RESPONSE` with an explicit non-`"DONE"` status
/// (`"CANCELED"`, `"CANCELLED"`, `"ERROR"`, `"PENDING"`) and zero usage fields
/// is an aborted/failed generation attempt, not a completed model response
/// with missing telemetry. Rows with status `"DONE"` (or no `status` field at
/// all) that omit token fields still mark the category unknown.
fn is_aborted_unmeasured_planner_step(
    value: &Value,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
) -> bool {
    let Some(status) = value.get("status").and_then(Value::as_str).map(str::trim) else {
        return false;
    };
    !status.is_empty()
        && !status.eq_ignore_ascii_case("DONE")
        && input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
}

fn count(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(nonnegative_i64)
}

/// The step index of a model-authored planner response, which is the only
/// Antigravity row that carries usage. A row some other source wrote is not a
/// model call.
fn planner_step_index(value: &Value) -> Option<i64> {
    if value
        .get("source")
        .and_then(Value::as_str)
        .is_some_and(|source| source != "MODEL")
    {
        return None;
    }
    value.get("step_index").and_then(nonnegative_i64)
}

/// One Antigravity model call: its step index and the usage it reported, `None`
/// when it reported none. Antigravity does not report cache writes.
pub(super) fn planner_round(value: &Value) -> Option<(i64, Option<RoundTokens>)> {
    if value.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
        return None;
    }
    let index = planner_step_index(value)?;
    let input_tokens = count(value, "input_tokens");
    let output_tokens = count(value, "output_tokens");
    let cache_read_tokens = count(value, "cache_read_tokens");
    if is_aborted_unmeasured_planner_step(value, input_tokens, output_tokens, cache_read_tokens) {
        return None;
    }
    let measured = input_tokens.or(output_tokens).or(cache_read_tokens).is_some();
    let usage = measured.then(|| RoundTokens {
        rounds: 1,
        input: input_tokens.unwrap_or(0),
        output: output_tokens.unwrap_or(0),
        cache_creation: 0,
        cache_read: cache_read_tokens.unwrap_or(0),
    });
    Some((index, usage))
}

/// The prompt of one Antigravity model call. `input_tokens` is fresh input, so
/// the prompt is that plus the cache reads; with either missing the call's
/// size is unknown. Antigravity does not report cache writes.
pub(super) fn planner_call_context(value: &Value) -> Option<(i64, CallContext)> {
    if value.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
        return None;
    }
    let index = planner_step_index(value)?;
    let input_tokens = count(value, "input_tokens");
    let output_tokens = count(value, "output_tokens");
    let cache_read_tokens = count(value, "cache_read_tokens");
    if is_aborted_unmeasured_planner_step(value, input_tokens, output_tokens, cache_read_tokens) {
        return None;
    }
    let context_tokens = input_tokens
        .zip(cache_read_tokens)
        .map(|(input, cached)| input.saturating_add(cached));
    Some((
        index,
        CallContext {
            context_tokens,
            cache_write_tokens: None,
        },
    ))
}

fn grok_update_id_and_usage(value: &Value) -> Option<(&str, &Value, bool)> {
    if !matches!(
        value.get("method").and_then(Value::as_str),
        Some("session/update" | "_x.ai/session/update")
    ) {
        return None;
    }
    let update = value.pointer("/params/update")?;
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    if !matches!(kind, "turn_completed" | "turn_usage") {
        return None;
    }
    let id = update
        .get("prompt_id")
        .or_else(|| update.get("turn_id"))
        .or_else(|| update.get("turnId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let usage = update.get("usage").unwrap_or(update);
    Some((id, usage, kind == "turn_usage"))
}

/// The prompt of one Grok turn, keyed by prompt id.
///
/// A `turn_completed` row sums every model call the turn made, so it gives one
/// call's prompt size only when the turn made exactly one call (ACP
/// `inputTokens` already contains the cache reads). A turn with several calls
/// is a call whose size is unknown rather than an average, and a turn that made
/// none is not a call at all. Grok does not report cache writes.
pub(super) fn grok_call_context(value: &Value) -> Option<(String, CallContext)> {
    let (id, usage, _) = grok_update_id_and_usage(value)?;
    let call = match count(usage, "modelCalls") {
        Some(0) => return None,
        Some(1) => CallContext {
            context_tokens: count(usage, "inputTokens"),
            cache_write_tokens: count(usage, "cacheCreationTokens").filter(|&n| n > 0),
        },
        _ => CallContext::UNKNOWN,
    };
    Some((id.to_owned(), call))
}

fn decode_grok_usage_object(usage: &Value, fallback_model: Option<&Value>) -> Option<RunCostSnapshot> {
    let model_calls = count(usage, "modelCalls");
    let raw_input = count(usage, "inputTokens");
    let output_tokens = count(usage, "outputTokens");
    let cache_read_tokens = count(usage, "cachedReadTokens").or_else(|| {
        // `SessionUsageFile` (`usage.json`) carries per-model `cacheReadInputTokens`
        // inside `modelUsage` when top-level `cachedReadTokens` is omitted.
        usage.get("modelUsage").and_then(Value::as_object).and_then(|models| {
            if models.is_empty() {
                return None;
            }
            models.values().try_fold(0_i64, |acc, m| {
                count(m, "cacheReadInputTokens")
                    .or_else(|| count(m, "cachedReadTokens"))
                    .map(|n| acc.saturating_add(n))
            })
        })
    });
    // A cancelled or rejected prompt that made 0 model calls and omitted spend
    // fields is not a model call and must not wipe out earlier measured turns.
    if model_calls == Some(0) && raw_input.is_none() && output_tokens.is_none() && cache_read_tokens.is_none() {
        return None;
    }
    if model_calls == Some(0) && raw_input == Some(0) && output_tokens == Some(0) {
        return None;
    }
    let cache_creation_tokens = count(usage, "cacheCreationTokens").filter(|&n| n > 0);
    // ACP inputTokens includes cached reads. The headless JSON capture's
    // input_tokens excludes them; never apply that mapping to this dialect.
    let input_tokens = raw_input
        .zip(cache_read_tokens)
        .and_then(|(input, cached)| input.checked_sub(cached))
        .filter(|n| *n >= 0);
    let cleaned_models: Vec<String> = usage
        .get("modelUsage")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .keys()
                .filter_map(|key| clean_model_name(Some(key.as_str())))
                .collect()
        })
        .unwrap_or_default();
    let model_mixed = cleaned_models.len() > 1;
    let model = if cleaned_models.len() == 1 {
        cleaned_models.into_iter().next()
    } else if !model_mixed {
        clean_model_name(fallback_model.and_then(Value::as_str))
    } else {
        None
    };
    Some(RunCostSnapshot {
        model,
        model_mixed,
        input_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        // reasoningTokens is already included in outputTokens.
        output_tokens,
        rounds: model_calls,
        // `apiDurationMs` is model API latency, not turn wall time.
        // Claude/Codex `agent_active_ms` includes tool execution;
        // ACP turn_completed has no equivalent, and events.jsonl
        // turn_started/turn_ended is a different file the cost
        // tailer does not read. Leave unknown rather than
        // understate activity as API-only milliseconds.
        agent_active_ms: None,
        ..Default::default()
    })
}

fn grok(value: &Value) -> Option<(String, RunCostSnapshot, NativeRecordOrigin)> {
    let (id, usage, is_turn_usage) = grok_update_id_and_usage(value)?;
    let snapshot = decode_grok_usage_object(usage, None)?;
    let origin = if is_turn_usage {
        NativeRecordOrigin::GrokTurnUsage
    } else {
        NativeRecordOrigin::Transcript
    };
    Some((format!("grok:{id}"), snapshot, origin))
}

fn snapshot_known_tokens(snapshot: &RunCostSnapshot) -> i64 {
    snapshot
        .input_tokens
        .unwrap_or(0)
        .saturating_add(snapshot.output_tokens.unwrap_or(0))
        .saturating_add(snapshot.cache_read_tokens.unwrap_or(0))
}
