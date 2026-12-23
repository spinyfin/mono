//! Append-only engine intent log for coordinator chat prompts.
//!
//! The agent host's wire journal records every JSON-RPC line that crossed the
//! adapter, but cannot distinguish an operator prompt from an engine prompt
//! (both are `session/prompt` lines) and does not know about prompts that are
//! still queued or were withdrawn before being sent.
//!
//! Each coordinator generation therefore keeps an append-only `intent.jsonl`
//! file (mode `0600`) recording every prompt when it is queued (with origin,
//! client message id, text, and stored image references), when it is sent
//! (with the JSON-RPC `request_id` that carried it), and when it is withdrawn.
//! A message is appended here before the app is told it was accepted, so a
//! restart recovers the queue and every prompt's origin.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use boss_acp_client::schema::RequestId;
use boss_agent_host::journal::now_ms;
use serde::{Deserialize, Serialize};

use crate::queue::{PromptImageRef, PromptOrigin};
use crate::turns::ActiveThreadFilter;
use boss_agent_host::journal::scan_jsonl;

/// Read buffer capacity for replaying intent logs and wire journals.
///
/// Sized from the coordinator ACP spike measurement (mono#3922): the largest
/// recorded wire line was 27,587 bytes (`available_commands_update`). 64 KiB
/// keeps single lines from spilling across multiple `BufReader` refills.
pub const REPLAY_READ_BUFFER_BYTES: usize = 64 * 1024;

/// Why a queued prompt was withdrawn from the queue without being sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WithdrawReason {
    /// Returned to the app composer as a draft when Stop was pressed.
    StopReturnedToComposer,
    /// Timed out waiting in the queue (for example a reset handoff delivery).
    Timeout,
    /// Withdrawn on engine restart because its in-memory correlation id no
    /// longer exists (for example a pending reset or authorization id).
    StaleOnRestart,
    /// Explicitly withdrawn by the caller before dispatch.
    CallerWithdrawn,
    /// An operator withdrew this exact message; its client id stays consumed.
    OperatorCancelled,
    /// Stored image data could not be read or validated at dispatch.
    ImageUnavailable,
    #[serde(other)]
    Other,
}

/// One append-only record in the coordinator generation's intent log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentRecord {
    /// 1-based monotonic sequence number within this generation's intent log.
    pub seq: u64,
    /// Wall-clock milliseconds when the record was appended (display/forensics
    /// only; never used for ordering).
    pub ts_ms: u64,
    /// Event payload.
    #[serde(flatten)]
    pub kind: IntentRecordKind,
}

/// Discriminated payload for an [`IntentRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IntentRecordKind {
    /// A prompt entered the engine's turn queue.
    Queued {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        intent_id: u64,
        origin: PromptOrigin,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<PromptImageRef>,
        /// UI thread filter active at send time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_filter: Option<ActiveThreadFilter>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queue_only: bool,
    },
    /// A previously queued prompt was dispatched as `session/prompt` carrying
    /// `request_id`.
    Sent { intent_id: u64, request_id: RequestId },
    /// Reserve ordinary input for acknowledged insertion into this exact turn.
    Steering {
        intent_id: u64,
        request_id: RequestId,
        turn_id: String,
    },
    /// A previously `Sent` prompt that never reached the wire journal before a
    /// crash was returned to the queue on recovery, abandoning the earlier
    /// dispatch attempt so it can no longer bind a wire prompt during replay.
    Requeued { intent_id: u64 },
    /// A queued prompt was removed without being sent to the agent.
    Withdrawn { intent_id: u64, reason: WithdrawReason },
    /// A durable engine-authored system notice stored in `intent.jsonl` and
    /// projected deterministically at `wire_seq` across live traffic, replay,
    /// and snapshots.
    Notice {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
        #[serde(default)]
        wire_seq: u64,
    },
}

impl IntentRecord {
    /// Returns the prompt `intent_id` referenced by this record, or `0` for
    /// non-prompt records such as durable notices.
    pub fn intent_id(&self) -> u64 {
        match &self.kind {
            IntentRecordKind::Queued { intent_id, .. }
            | IntentRecordKind::Sent { intent_id, .. }
            | IntentRecordKind::Steering { intent_id, .. }
            | IntentRecordKind::Requeued { intent_id }
            | IntentRecordKind::Withdrawn { intent_id, .. } => *intent_id,
            IntentRecordKind::Notice { .. } => 0,
        }
    }
}

/// Single-writer append-only handle to a generation's intent log (`0600`).
///
/// Unlike the host's wire journal (which starts fresh per host process), the
/// engine reopens the same generation's intent log across restarts and keeps
/// appending to it.
#[derive(Debug)]
pub struct IntentLog {
    path: PathBuf,
    file: File,
    next_seq: u64,
    next_intent_id: u64,
    failed: bool,
}

#[derive(Default)]
struct QueueOptions {
    thread_filter: Option<ActiveThreadFilter>,
    queue_only: bool,
}

impl IntentLog {
    pub(crate) fn append_steering(
        &mut self,
        intent_id: u64,
        request_id: RequestId,
        turn_id: String,
    ) -> io::Result<IntentRecord> {
        self.append_kind(
            now_ms(),
            IntentRecordKind::Steering {
                intent_id,
                request_id,
                turn_id,
            },
        )
    }

    /// Opens an existing intent log for appending or creates a new private
    /// (`0600`) file at `path`.
    ///
    /// If the existing file ends with a torn final line (cut off by a prior
    /// engine crash), the trailing incomplete bytes are truncated away before
    /// new records are appended so the next write lands cleanly on a line
    /// boundary. Any corrupt record before the end is returned as an error.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;

        let (records, valid_end_offset) = scan_existing_file(&mut file)?;
        let file_len = file.metadata()?.len();
        if valid_end_offset < file_len {
            file.set_len(valid_end_offset)?;
        }
        file.seek(SeekFrom::End(0))?;

        let next_seq = records.last().map_or(1, |rec| rec.seq + 1);
        let next_intent_id = records.iter().map(IntentRecord::intent_id).max().map_or(1, |id| id + 1);

        Ok(Self {
            path: path.to_path_buf(),
            file,
            next_seq,
            next_intent_id,
            failed: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sequence number the next appended record will carry.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Intent id the next [`Self::append_queued`] call will allocate.
    pub fn next_intent_id(&self) -> u64 {
        self.next_intent_id
    }

    /// Appends a `Queued` record with the current wall-clock timestamp.
    pub fn append_queued(
        &mut self,
        origin: PromptOrigin,
        text: impl Into<String>,
        client_message_id: Option<String>,
        images: Vec<PromptImageRef>,
    ) -> io::Result<IntentRecord> {
        self.append_queued_at(now_ms(), origin, text, client_message_id, images)
    }

    /// Appends a `Queued` record with an explicit `ts_ms` timestamp.
    pub fn append_queued_at(
        &mut self,
        ts_ms: u64,
        origin: PromptOrigin,
        text: impl Into<String>,
        client_message_id: Option<String>,
        images: Vec<PromptImageRef>,
    ) -> io::Result<IntentRecord> {
        self.append_queued_record(
            ts_ms,
            origin,
            text.into(),
            client_message_id,
            images,
            QueueOptions::default(),
        )
    }

    /// Appends an operator `Queued` record that carries the UI thread filter it
    /// was sent under.
    pub fn append_queued_operator(
        &mut self,
        text: impl Into<String>,
        client_message_id: String,
        images: Vec<PromptImageRef>,
        thread_filter: Option<ActiveThreadFilter>,
        queue_only: bool,
    ) -> io::Result<IntentRecord> {
        self.append_queued_record(
            now_ms(),
            PromptOrigin::Operator,
            text.into(),
            Some(client_message_id),
            images,
            QueueOptions {
                thread_filter,
                queue_only,
            },
        )
    }

    fn append_queued_record(
        &mut self,
        ts_ms: u64,
        origin: PromptOrigin,
        text: String,
        client_message_id: Option<String>,
        images: Vec<PromptImageRef>,
        options: QueueOptions,
    ) -> io::Result<IntentRecord> {
        let intent_id = self.next_intent_id;
        let record = self.append_kind(
            ts_ms,
            IntentRecordKind::Queued {
                message_id: (origin == PromptOrigin::Operator).then(|| {
                    format!(
                        "prompt-{}-{intent_id}",
                        self.path
                            .parent()
                            .and_then(|p| p.file_name())
                            .unwrap_or_default()
                            .to_string_lossy()
                    )
                }),
                intent_id,
                origin,
                text,
                client_message_id,
                images,
                thread_filter: options.thread_filter,
                queue_only: options.queue_only,
            },
        )?;
        self.next_intent_id = intent_id + 1;
        Ok(record)
    }

    /// Appends a `Sent` record linking `intent_id` to `request_id`.
    pub fn append_sent(&mut self, intent_id: u64, request_id: RequestId) -> io::Result<IntentRecord> {
        self.append_sent_at(now_ms(), intent_id, request_id)
    }

    /// Appends a `Sent` record with an explicit `ts_ms` timestamp.
    pub fn append_sent_at(&mut self, ts_ms: u64, intent_id: u64, request_id: RequestId) -> io::Result<IntentRecord> {
        self.append_kind(ts_ms, IntentRecordKind::Sent { intent_id, request_id })
    }

    /// Appends a `Requeued` record marking a previously `Sent` attempt as
    /// abandoned and returned to the queue on recovery.
    pub fn append_requeued(&mut self, intent_id: u64) -> io::Result<IntentRecord> {
        self.append_requeued_at(now_ms(), intent_id)
    }

    /// Appends a `Requeued` record with an explicit `ts_ms` timestamp.
    pub fn append_requeued_at(&mut self, ts_ms: u64, intent_id: u64) -> io::Result<IntentRecord> {
        self.append_kind(ts_ms, IntentRecordKind::Requeued { intent_id })
    }

    /// Appends a `Withdrawn` record for `intent_id`.
    pub fn append_withdrawn(&mut self, intent_id: u64, reason: WithdrawReason) -> io::Result<IntentRecord> {
        self.append_withdrawn_at(now_ms(), intent_id, reason)
    }

    /// Appends a `Withdrawn` record with an explicit `ts_ms` timestamp.
    pub fn append_withdrawn_at(
        &mut self,
        ts_ms: u64,
        intent_id: u64,
        reason: WithdrawReason,
    ) -> io::Result<IntentRecord> {
        self.append_kind(ts_ms, IntentRecordKind::Withdrawn { intent_id, reason })
    }

    /// Appends a durable system `Notice` record anchored at `wire_seq`.
    pub fn append_notice(
        &mut self,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: impl Into<String>,
        wire_seq: u64,
    ) -> io::Result<IntentRecord> {
        self.append_notice_at(now_ms(), notice_kind, text, wire_seq)
    }

    /// Appends a durable system `Notice` record with an explicit `ts_ms`.
    pub fn append_notice_at(
        &mut self,
        ts_ms: u64,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: impl Into<String>,
        wire_seq: u64,
    ) -> io::Result<IntentRecord> {
        self.append_kind(
            ts_ms,
            IntentRecordKind::Notice {
                key: None,
                notice_kind,
                text: text.into(),
                wire_seq,
            },
        )
    }

    /// Stable outbox key, replayed as part of the notice item id.
    pub fn append_keyed_notice(
        &mut self,
        key: String,
        notice_kind: boss_protocol::CoordinatorChatNoticeKind,
        text: String,
        wire_seq: u64,
    ) -> io::Result<IntentRecord> {
        self.append_kind(
            now_ms(),
            IntentRecordKind::Notice {
                key: Some(key),
                notice_kind,
                text,
                wire_seq,
            },
        )
    }

    fn append_kind(&mut self, ts_ms: u64, kind: IntentRecordKind) -> io::Result<IntentRecord> {
        if self.failed {
            return Err(io::Error::other(
                "intent log is unusable after an earlier write failure",
            ));
        }
        let record = IntentRecord {
            seq: self.next_seq,
            ts_ms,
            kind,
        };
        let mut encoded = serde_json::to_vec(&record).map_err(io::Error::other)?;
        encoded.push(b'\n');
        if let Err(err) = self.file.write_all(&encoded) {
            self.failed = true;
            return Err(err);
        }
        self.next_seq += 1;
        Ok(record)
    }
}

/// Reads an intent log back from `reader`.
///
/// Mirrors [`boss_agent_host::journal::read_records`] and [`IntentLog::open`]:
/// blank lines are skipped, a final line cut off mid-write (including mid-UTF-8
/// codepoint) is ignored, and any corrupt or invalid-UTF-8 line before the end
/// returns `io::ErrorKind::InvalidData`.
pub fn read_intent_records(reader: impl BufRead) -> io::Result<Vec<IntentRecord>> {
    Ok(scan_jsonl::<IntentRecord>(reader, "intent log")?.records)
}

/// Reads all intent records from `path` using a buffer sized from the spike's
/// measured line sizes ([`REPLAY_READ_BUFFER_BYTES`]).
pub fn read_intent_file(path: &Path) -> io::Result<Vec<IntentRecord>> {
    let file = File::open(path)?;
    read_intent_records(BufReader::with_capacity(REPLAY_READ_BUFFER_BYTES, file))
}

/// Reads all intent records from `path`, returning an empty vector if the file
/// does not exist yet.
pub fn read_intent_file_if_exists(path: &Path) -> io::Result<Vec<IntentRecord>> {
    match File::open(path) {
        Ok(file) => read_intent_records(BufReader::with_capacity(REPLAY_READ_BUFFER_BYTES, file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

/// Scans an open intent log file from byte 0, returning the parsed records and
/// the byte offset immediately after the last valid newline-terminated record
/// (so any torn final bytes can be truncated before appending).
fn scan_existing_file(file: &mut File) -> io::Result<(Vec<IntentRecord>, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let reader = BufReader::with_capacity(REPLAY_READ_BUFFER_BYTES, file.try_clone()?);
    let scan = scan_jsonl::<IntentRecord>(reader, "intent log")?;
    let mut valid_end = scan.valid_end;
    if scan.missing_final_newline {
        // The final line parsed as a complete record but lacks its trailing
        // newline (the crash came between the JSON bytes and the `\n`). Keep
        // the record and write the missing newline so the next append starts
        // on its own line.
        file.seek(SeekFrom::Start(valid_end))?;
        file.write_all(b"\n")?;
        valid_end += 1;
    }
    Ok((scan.records, valid_end))
}
