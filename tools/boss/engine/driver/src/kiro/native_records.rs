//! Incremental parent-session control ledger; cache entries are bounded and disposable.

use super::{
    approval_watch::{ApprovalWatch, PermissionRelayFailure},
    native_admission::NativeAdmission,
    progress::KiroBinding,
    turn_boundary::{TurnLedger, is_parent_record, record_key, terminal_reason},
};
use anyhow::ensure;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    sync::{Mutex, OnceLock},
};

#[derive(Default, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct NativeRecords {
    pub ledger: TurnLedger,
    /// Any `user` record since the last new turn, including blank residue.
    pub pending_user: bool,
    pub admission: NativeAdmission,
    pub approvals: ApprovalWatch,
    /// Stop reason of the most recently settled parent turn.
    pub last_stop_reason: Option<String>,
    /// The trailing `user` record that has not yet started a turn.
    pending_prompt: Option<PendingPrompt>,
    identity: Option<(u64, u64)>,
    offset: u64,
    seen: VecDeque<String>,
}

/// A native `user` record awaiting its `turn_start`.
#[derive(Clone)]
pub(super) struct PendingPrompt {
    key: String,
    /// Kiro wrote it empty or hook-refused after a turn that ended in error.
    orphaned_by_error: bool,
}

/// Acknowledged empty or hook-refused prompts left after an error turn.
pub(super) const ORPHANED_PROMPTS: &str = "throttle-orphaned-prompts.json";

pub(super) fn orphaned_prompt_acks(run: &str) -> anyhow::Result<BTreeSet<String>> {
    let path = super::home::control_dir_for_run(run)?.join(ORPHANED_PROMPTS);
    if super::home::check_private_entry(&path).is_err() {
        return Ok(BTreeSet::new());
    }
    Ok(std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default())
}

/// Native user content with no text: an empty string, list or text parts.
fn is_blank_prompt(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::Null => true,
        serde_json::Value::String(text) => text.trim().is_empty(),
        serde_json::Value::Array(items) => items
            .iter()
            .all(|item| item["text"].as_str().is_some_and(|text| text.trim().is_empty())),
        _ => false,
    }
}

impl NativeRecords {
    /// Key of an unstarted empty or hook-refused prompt after an error turn_end.
    /// Such a record never acquires a turn_start and no hook admitted it.
    pub fn orphaned_prompt(&self) -> Option<&str> {
        self.pending_prompt
            .as_ref()
            .filter(|prompt| self.pending_user && prompt.orphaned_by_error)
            .map(|prompt| prompt.key.as_str())
    }

    fn apply_orphaned_prompt_acks(&mut self, acks: &BTreeSet<String>) {
        if self.orphaned_prompt().is_some_and(|key| acks.contains(key)) {
            self.pending_user = false;
            if self.admission.pending_refused_prompt {
                self.admission.pending_prompt = false;
                self.admission.pending_unstarted_prompt = false;
                self.admission.pending_refused_prompt = false;
            }
        }
    }

    fn refresh(&mut self, binding: &KiroBinding) -> anyhow::Result<bool> {
        let Some((bound, path)) = binding.bound()? else {
            return Ok(false);
        };
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let metadata = file.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if self.identity != Some(identity) || metadata.len() < self.offset {
            let prior_failure = self.approvals.failed().cloned();
            *self = Self {
                identity: Some(identity),
                ..Default::default()
            };
            if let Some(failure) = prior_failure {
                self.approvals.record_failure(failure);
            }
        }
        let refused = TurnLedger::credit_refusals(&binding.0)?;
        let acks = orphaned_prompt_acks(&binding.0)?;
        self.ledger.apply_refused_turns(&refused);
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if !line.ends_with(b"\n") {
                self.ledger.apply_refused_turns(&refused);
                self.apply_orphaned_prompt_acks(&acks);
                return Ok(false);
            }
            let count = line.len() as u64;
            let parsed = serde_json::from_slice::<serde_json::Value>(&line);
            line.clear();
            let raw = match parsed {
                Ok(raw) => raw,
                Err(error) => {
                    tracing::warn!(%error, offset = self.offset, "skipping malformed Kiro native record");
                    self.offset += count;
                    continue;
                }
            };
            if is_parent_record(&raw, &bound.session_id) {
                let key = record_key(&raw);
                if !self.seen.contains(&key) {
                    let payload = &raw["payload"];
                    self.ledger.apply_refused_turns(&refused);
                    let active_before = self.ledger.active.is_some();
                    self.approvals.observe(&raw, self.ledger.active.as_deref())?;
                    let boundary = self.ledger.observe(payload)?;
                    self.admission.observe_at(
                        payload,
                        boundary && payload["type"] == "turn_start",
                        active_before,
                        self.offset,
                    );
                    match payload["type"].as_str() {
                        Some("user") => {
                            let orphaned_by_error = self.ledger.active.is_none()
                                && self.last_stop_reason.as_deref() == Some("error")
                                && ((is_blank_prompt(&payload["content"]) && !self.admission.pending_unstarted_prompt)
                                    || self.admission.pending_refused_prompt);
                            self.pending_user = true;
                            self.pending_prompt = Some(PendingPrompt {
                                key: key.clone(),
                                orphaned_by_error,
                            });
                        }
                        Some("turn_start") if boundary => {
                            self.pending_user = false;
                            self.pending_prompt = None;
                            self.last_stop_reason = None;
                        }
                        _ if boundary => {
                            self.last_stop_reason = terminal_reason(payload).map(str::to_owned);
                        }
                        _ => {}
                    }
                    // Apply at the acknowledged row during replay, before later input
                    // is observed, so a fresh cache has the same admission state.
                    self.apply_orphaned_prompt_acks(&acks);
                    self.seen.push_back(key);
                    if self.seen.len() > 512 {
                        self.seen.pop_front();
                    }
                }
            }
            self.offset += count;
        }
        self.ledger.apply_refused_turns(&refused);
        self.apply_orphaned_prompt_acks(&acks);
        ensure!(
            reader.get_ref().metadata()?.ino() == identity.1,
            "Kiro native descriptor changed"
        );
        Ok(true)
    }
}

static CACHE: OnceLock<Mutex<BTreeMap<String, NativeRecords>>> = OnceLock::new();

pub(super) fn forget(run: &str) {
    if let Some(cache) = CACHE.get()
        && let Ok(mut cache) = cache.lock()
    {
        cache.remove(run);
    }
}

pub(super) fn read<T>(run: &str, inspect: impl FnOnce(&NativeRecords, bool) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| anyhow::anyhow!("Kiro ledger cache poisoned"))?;
    if cache.len() >= 128 && !cache.contains_key(run) {
        cache.pop_first();
    }
    let records = cache.entry(run.to_owned()).or_default();
    let complete = records.refresh(&KiroBinding(run.into()))?;
    inspect(records, complete)
}

pub(super) fn observe_hook(run: &str, payload: &serde_json::Value) -> anyhow::Result<Option<PermissionRelayFailure>> {
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| anyhow::anyhow!("Kiro ledger cache poisoned"))?;
    if cache.len() >= 128 && !cache.contains_key(run) {
        cache.pop_first();
    }
    let records = cache.entry(run.to_owned()).or_default();
    Ok(records.approvals.observe_hook(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::progress_tests::{NativeFixture, record};
    use std::io::Write;

    #[tokio::test]
    async fn cached_controls_consume_only_complete_appended_records_and_reset_on_replacement() {
        let fx = NativeFixture::new("incremental-controls").await;
        fx.append(&record("turn_start", "first"));
        let offset = read(&fx.run, |records, complete| {
            assert!(complete);
            assert_eq!(records.ledger.active.as_deref(), Some("first"));
            Ok(records.offset)
        })
        .unwrap();
        for _ in 0..10 {
            assert_eq!(read(&fx.run, |r, _| Ok(r.offset)).unwrap(), offset);
        }
        let mut file = std::fs::OpenOptions::new().append(true).open(&fx.messages).unwrap();
        let end = record("turn_end", "first").to_string();
        write!(file, "{end}").unwrap();
        read(&fx.run, |r, complete| {
            assert!(!complete);
            assert_eq!(r.offset, offset);
            Ok(())
        })
        .unwrap();
        writeln!(file).unwrap();
        read(&fx.run, |r, complete| {
            assert!(complete && r.ledger.settled());
            Ok(())
        })
        .unwrap();
        // Match the generic ingress's tolerance for malformed historical rows.
        writeln!(file, "malformed historical record").unwrap();
        fx.append(&record("turn_start", "next"));
        read(&fx.run, |r, complete| {
            assert!(complete);
            assert_eq!(r.ledger.turns.len(), 2);
            Ok(())
        })
        .unwrap();
        drop(file);
        std::fs::rename(&fx.messages, fx.messages.with_extension("old")).unwrap();
        std::fs::write(&fx.messages, format!("{}\n", record("turn_start", "replacement"))).unwrap();
        read(&fx.run, |r, _| {
            assert_eq!(r.ledger.turns.len(), 1);
            assert_eq!(r.ledger.active.as_deref(), Some("replacement"));
            Ok(())
        })
        .unwrap();
    }

    #[tokio::test]
    async fn turn_start_clears_the_previous_stop_reason() {
        let fx = NativeFixture::new("stop-reason-reset").await;
        for line in include_str!("testdata/throttle-turn-end-credits.jsonl").lines() {
            fx.append(&serde_json::from_str(line).unwrap());
        }
        read(&fx.run, |records, complete| {
            assert!(complete);
            assert_eq!(records.last_stop_reason.as_deref(), Some("error"));
            assert!(records.orphaned_prompt().is_some());
            Ok(())
        })
        .unwrap();
        fx.append(&serde_json::json!({"id":"continued","payload":{"type":"turn_start","turnId":"continued"}}));
        fx.append(&serde_json::json!({"id":"placeholder","payload":{"type":"user","content":[]}}));
        read(&fx.run, |records, complete| {
            assert!(complete);
            assert_eq!(records.last_stop_reason, None);
            assert!(records.orphaned_prompt().is_none());
            Ok(())
        })
        .unwrap();
    }
}
