//! The service's durable files: acceptance records that outlive their jobs, a
//! bounded per-job event log with stable cursors, and size accounting.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use capture_protocol::v1::JobState;
use capture_runner::ownership::durable_write;
use serde::{Deserialize, Serialize};

use crate::artifacts::StoredArtifact;

const LOG_CHUNK_BYTES: u64 = 64 * 1024;
const MAX_LOG_CHUNKS: usize = 4096;

/// Written before a job has any effect, and kept as its tombstone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Acceptance {
    pub job_id: String,
    pub client: String,
    pub request_uuid: String,
    pub request_hash: String,
    pub repository: String,
    pub commit_sha: String,
    pub overlay_digest: String,
    pub plan_sha256: String,
    pub accepted_unix_ms: u64,
    pub finished: Option<Finished>,
}

/// The committed outcome. It never changes once written.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finished {
    pub state: i32,
    pub cursor: u64,
    pub original_failure: String,
    /// The phase the runner had reached when `original_failure` happened.
    #[serde(default)]
    pub failed_phase: String,
    pub cleanup_failure: String,
    pub cleanup_verified: bool,
    pub finished_unix_ms: u64,
    pub artifacts_expire_unix_ms: u64,
    pub artifacts: Vec<StoredArtifact>,
}

pub fn record_path(requests: &Path, job_id: &str) -> PathBuf {
    requests.join(format!("{job_id}.json"))
}

pub fn load_record(requests: &Path, job_id: &str) -> Result<Option<Acceptance>> {
    match fs::read(record_path(requests, job_id)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn save_record(requests: &Path, record: &Acceptance) -> Result<()> {
    durable_write(&record_path(requests, &record.job_id), &serde_json::to_vec(record)?)
}

pub fn records(requests: &Path) -> Result<Vec<Acceptance>> {
    let mut records = Vec::new();
    for entry in fs::read_dir(requests)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            let bytes = fs::read(&path)?;
            records.push(serde_json::from_slice(&bytes).with_context(|| path.display().to_string())?);
        }
    }
    Ok(records)
}

/// Bytes held beneath `path`, without following links.
pub fn disk_usage(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return metadata.len();
    }
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries.flatten().map(|entry| disk_usage(&entry.path())).sum()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    State(JobState),
    Log(Vec<u8>),
}

#[derive(Default, Serialize, Deserialize)]
struct Meta {
    next: u64,
    /// Every event at or after this cursor is still retained.
    complete_from: u64,
    /// Lifecycle marks already turned into events.
    marks: usize,
    last_state: i32,
    log_truncated: bool,
    /// Bytes already consumed from each command output file.
    offsets: BTreeMap<String, u64>,
}

/// One file per event, named by cursor. Old log output is dropped to stay in
/// bounds; state transitions are always kept.
pub struct EventLog {
    directory: PathBuf,
    meta: Meta,
    /// Cursor to size for every retained log chunk.
    logs: BTreeMap<u64, u64>,
    /// The metadata on disk, so an unchanged log is not rewritten.
    saved: Option<Vec<u8>>,
}

impl EventLog {
    pub fn open(job_root: &Path) -> Result<Self> {
        let directory = job_root.join("events");
        fs::create_dir_all(&directory)?;
        let saved = match fs::read(directory.join("meta.json")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let mut meta: Meta = match &saved {
            Some(bytes) => serde_json::from_slice(bytes)?,
            None => Meta::default(),
        };
        meta.next = meta.next.max(1);
        meta.complete_from = meta.complete_from.max(1);
        let saved_next = meta.next;
        let mut logs = BTreeMap::new();
        let mut latest_state: Option<(u64, PathBuf)> = None;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            let Some((cursor, kind)) = parse_name(&path) else {
                continue;
            };
            meta.next = meta.next.max(cursor + 1);
            if kind == "log" {
                logs.insert(cursor, entry.metadata()?.len());
            } else if kind == "state" && latest_state.as_ref().is_none_or(|(prev, _)| cursor > *prev) {
                latest_state = Some((cursor, path));
            }
        }
        // Recover last_state if a crash occurred between writing a state event
        // file and persisting meta.json.
        if let Some((cursor, path)) = latest_state
            && cursor >= saved_next
        {
            let state = String::from_utf8(fs::read(path)?)?.parse::<i32>()?;
            meta.last_state = state;
        }
        Ok(Self {
            directory,
            meta,
            logs,
            saved,
        })
    }

    pub fn latest(&self) -> u64 {
        self.meta.next - 1
    }

    pub fn complete_from(&self) -> u64 {
        self.meta.complete_from
    }

    pub fn truncated(&self) -> bool {
        self.meta.log_truncated
    }

    /// The state of the last recorded transition.
    pub fn state(&self) -> Option<JobState> {
        JobState::try_from(self.meta.last_state)
            .ok()
            .filter(|state| *state != JobState::Unspecified)
    }

    pub fn marks(&self) -> usize {
        self.meta.marks
    }

    pub fn set_marks(&mut self, marks: usize) {
        self.meta.marks = marks;
    }

    fn path(&self, cursor: u64, kind: &str) -> PathBuf {
        self.directory.join(format!("{cursor:020}.{kind}"))
    }

    fn append(&mut self, kind: &str, bytes: &[u8]) -> Result<u64> {
        let cursor = self.meta.next;
        durable_write(&self.path(cursor, kind), bytes)?;
        self.meta.next += 1;
        Ok(cursor)
    }

    /// Append a transition; repeating the current state adds nothing.
    pub fn push_state(&mut self, state: JobState) -> Result<bool> {
        if self.meta.last_state == state as i32 {
            return Ok(false);
        }
        self.append("state", (state as i32).to_string().as_bytes())?;
        self.meta.last_state = state as i32;
        self.save()?;
        Ok(true)
    }

    fn push_log(&mut self, bytes: &[u8]) -> Result<()> {
        let cursor = self.append("log", bytes)?;
        self.logs.insert(cursor, bytes.len() as u64);
        Ok(())
    }

    fn lose_log_before(&mut self, cursor: u64) {
        self.meta.log_truncated = true;
        self.meta.complete_from = self.meta.complete_from.max(cursor);
    }

    /// Consume new command output, retaining at most `max_bytes` of it.
    pub fn follow(&mut self, control: &Path, max_bytes: u64) -> Result<()> {
        let mut outputs = Vec::new();
        match fs::read_dir(control) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    let sequence = path.file_stem().and_then(|s| s.to_str()?.parse::<u64>().ok());
                    let stream = path.extension().and_then(|e| e.to_str());
                    if let (Some(sequence), Some("stdout" | "stderr")) = (sequence, stream) {
                        outputs.push((sequence, path));
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        outputs.sort();
        for (_, path) in outputs {
            let name = path.file_name().context("output name")?.to_string_lossy().into_owned();
            let mut file = File::open(&path)?;
            let length = file.metadata()?.len();
            let mut offset = self.meta.offsets.get(&name).copied().unwrap_or(0).min(length);
            if length - offset > max_bytes {
                offset = length - max_bytes;
                // The skipped output takes a cursor that no event will have,
                // so that a watcher sees the gap.
                self.meta.next += 1;
                self.lose_log_before(self.meta.next);
                self.meta.offsets.insert(name.clone(), offset);
                self.save()?;
            }
            file.seek(SeekFrom::Start(offset))?;
            while offset < length {
                let mut chunk = Vec::new();
                (&mut file)
                    .take(LOG_CHUNK_BYTES.min(max_bytes).min(length - offset))
                    .read_to_end(&mut chunk)?;
                if chunk.is_empty() {
                    break;
                }
                offset += chunk.len() as u64;
                self.push_log(&chunk)?;
                self.meta.offsets.insert(name.clone(), offset);
                self.save()?;
            }
        }
        let mut total: u64 = self.logs.values().sum();
        let mut pruned = false;
        while total > max_bytes || self.logs.len() > MAX_LOG_CHUNKS {
            let Some((cursor, size)) = self.logs.pop_first() else {
                break;
            };
            fs::remove_file(self.path(cursor, "log"))?;
            total -= size;
            self.lose_log_before(cursor + 1);
            pruned = true;
        }
        if pruned {
            self.save()?;
        }
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        let bytes = serde_json::to_vec(&self.meta)?;
        if self.saved.as_ref() != Some(&bytes) {
            durable_write(&self.directory.join("meta.json"), &bytes)?;
            self.saved = Some(bytes);
        }
        Ok(())
    }

    pub fn retained_log(&self) -> Result<Vec<u8>> {
        let mut log = Vec::new();
        for cursor in self.logs.keys() {
            log.extend(fs::read(self.path(*cursor, "log"))?);
        }
        Ok(log)
    }

    /// Up to `limit` retained events after `cursor`, oldest first.
    pub fn read(&self, cursor: u64, limit: usize) -> Result<Vec<(u64, Event)>> {
        let mut found = BTreeMap::new();
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if let Some((at, kind)) = parse_name(&path)
                && at > cursor
            {
                found.insert(at, (kind == "log", path));
            }
        }
        found
            .into_iter()
            .take(limit)
            .map(|(at, (log, path))| {
                let bytes = fs::read(path)?;
                if log {
                    return Ok((at, Event::Log(bytes)));
                }
                let state = String::from_utf8(bytes)?.parse::<i32>()?;
                let state = JobState::try_from(state).ok().context("unknown stored state")?;
                ensure!(state != JobState::Unspecified, "unknown stored state");
                Ok((at, Event::State(state)))
            })
            .collect()
    }
}

fn parse_name(path: &Path) -> Option<(u64, &str)> {
    let kind = path.extension()?.to_str()?;
    if !matches!(kind, "state" | "log") {
        return None;
    }
    Some((path.file_stem()?.to_str()?.parse().ok()?, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_log_keeps_states_and_reports_the_gap_across_reopening() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        fs::create_dir(&control).unwrap();
        fs::write(control.join("1.stdout"), b"0123456789").unwrap();

        let mut log = EventLog::open(root.path()).unwrap();
        log.push_state(JobState::Accepted).unwrap();
        log.follow(&control, 8).unwrap();
        log.save().unwrap();
        assert!(log.truncated());
        assert_eq!(log.retained_log().unwrap(), b"23456789");

        fs::write(control.join("2.stderr"), b"abcdef").unwrap();
        let mut log = EventLog::open(root.path()).unwrap();
        let latest = log.latest();
        log.follow(&control, 8).unwrap();
        assert!(log.latest() > latest, "cursors only move forward");
        assert_eq!(log.retained_log().unwrap(), b"abcdef");
        assert!(log.complete_from() > 2);
        let events = log.read(0, 100).unwrap();
        assert_eq!(events[0], (1, Event::State(JobState::Accepted)));
        assert!(events.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn interrupted_reconcile_without_final_save_does_not_replay_events_or_logs() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        fs::create_dir(&control).unwrap();
        fs::write(control.join("1.stdout"), b"hello\n").unwrap();

        // Append transitions and log output, then drop without calling save()
        // (simulating a crash or early error before the end of sync).
        {
            let mut log = EventLog::open(root.path()).unwrap();
            log.set_marks(1);
            assert!(log.push_state(JobState::Preparing).unwrap());
            log.set_marks(2);
            assert!(log.push_state(JobState::Building).unwrap());
            log.follow(&control, 1024).unwrap();
        }

        let mut reopened = EventLog::open(root.path()).unwrap();
        assert_eq!(reopened.state(), Some(JobState::Building));
        assert_eq!(reopened.marks(), 2);
        let latest = reopened.latest();
        assert!(!reopened.push_state(JobState::Building).unwrap());
        reopened.follow(&control, 1024).unwrap();
        assert_eq!(reopened.latest(), latest, "no duplicate events or log chunks");
        let events = reopened.read(0, 100).unwrap();
        assert_eq!(
            events,
            vec![
                (1, Event::State(JobState::Preparing)),
                (2, Event::State(JobState::Building)),
                (3, Event::Log(b"hello\n".to_vec())),
            ]
        );
    }
}
