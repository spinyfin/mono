//! Incremental parent-session control ledger; cache entries are bounded and disposable.

use super::{
    approval_watch::{ApprovalWatch, PermissionRelayFailure},
    native_admission::NativeAdmission,
    progress::KiroBinding,
    turn_boundary::{TurnLedger, is_parent_record, record_key},
};
use anyhow::ensure;
use std::{
    collections::{BTreeMap, VecDeque},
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
    identity: Option<(u64, u64)>,
    offset: u64,
    seen: VecDeque<String>,
}

impl NativeRecords {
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
        self.ledger.apply_refused_turns(&refused);
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if !line.ends_with(b"\n") {
                self.ledger.apply_refused_turns(&refused);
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
                    self.approvals.observe(&raw, self.ledger.active.as_deref())?;
                    let boundary = self.ledger.observe(payload)?;
                    self.admission
                        .observe(payload, boundary && payload["type"] == "turn_start");
                    match payload["type"].as_str() {
                        Some("user") => self.pending_user = true,
                        Some("turn_start") if boundary => self.pending_user = false,
                        _ => {}
                    }
                    self.seen.push_back(key);
                    if self.seen.len() > 512 {
                        self.seen.pop_front();
                    }
                }
            }
            self.offset += count;
        }
        self.ledger.apply_refused_turns(&refused);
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
}
