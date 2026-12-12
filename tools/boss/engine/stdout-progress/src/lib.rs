//! Generic JSONL progress reader behind
//! [`boss_engine_driver::ProgressIngress::StdoutJsonl`] and
//! [`boss_engine_driver::ProgressIngress::AgentJsonlFile`].
//!
//! Boss has three progress transports (see
//! `tools/boss/docs/investigations/codex-progress-channel-decision-2026-07-24.md`):
//!
//! - **`HookCallback`** — Claude's settings-file hooks fan every lifecycle/tool
//!   event out to the `boss-event` shim, which forwards each payload to the
//!   engine's unix events socket. That path is `boss_engine::events_socket`
//!   and is untouched by this crate.
//! - **`StdoutJsonl`** — the worker process itself emits one JSON envelope per
//!   line on stdout. Nothing forwards it; the engine has to read the stream.
//! - **`AgentJsonlFile`** — a pane-hosted worker writes raw JSONL to a
//!   run-private file. The engine tails the file because it does not own the
//!   pane's pty master.
//!
//! Both byte-stream transports use this crate. Their provider dialect stays
//! in the driver-owned per-reader session normalizer.
//!
//! Without this reader a hookless driver has no progress signal at all: the
//! socket ingress is only ever fed by a Claude hook, so a Codex worker would
//! emit no events, never advance the activity machine, and never complete.
//!
//! # Shape
//!
//! [`StdoutJsonlProgressReader`] is a pull-style cursor over any
//! [`AsyncRead`] — a child process's `ChildStdout`, an SSH channel, or a pipe
//! in a test. Each [`StdoutJsonlProgressReader::next_event`] call yields the
//! next envelope that a **driver** (not this crate) recognised, or `None` at
//! end of stream. The driver is injected as a `dyn AgentDriver`, so which
//! envelopes are recognised — and how they map onto
//! [`WorkerEvent`] — stays entirely in
//! [`AgentDriver::normalize_progress_event`], whose signature this crate does
//! not touch.
//!
//! Pull-style rather than a channel or a callback on purpose: the consumer
//! paces the reader, so events reach the activity machine in stream order.
//! A tiny internal queue preserves the ordered batch when one provider
//! envelope maps to multiple worker events (for example, fatal diagnostic
//! then `Stop`); there is no independently paced background producer.
//!
//! # Robustness
//!
//! The stream this reads is unversioned and comes from a process Boss does not
//! control. Codex has added fields and event variants across minor releases
//! without announcement, workers interleave non-JSON chatter onto stdout, and a
//! killed worker closes the pipe mid-envelope. A reader that panicked or bailed
//! on any of those would be strictly worse than one that reports nothing, so
//! every anomaly below is counted in [`ReaderStats`] and skipped, never fatal:
//!
//! - **Unknown/unparseable envelopes** — a line the driver rejects (unknown
//!   variant, missing field, added shape) is skipped; the stream continues.
//! - **Interleaved non-JSON output** — log lines, progress bars, and shell
//!   noise are skipped the same way.
//! - **Partial lines** — envelopes split across read boundaries are reassembled;
//!   only a newline (or end of stream) ends a line.
//! - **Close mid-envelope** — an unterminated trailing fragment is parsed if it
//!   happens to be complete JSON and dropped if it isn't.
//! - **Unbounded lines** — a line longer than [`ReaderConfig::max_line_bytes`]
//!   is discarded up to its terminator instead of growing the buffer without
//!   limit, so a worker that emits a giant blob (or a stream carrying no
//!   newlines at all) cannot exhaust engine memory.
//! - **Invalid UTF-8** — decoded lossily, which turns into a JSON parse failure
//!   and is skipped like any other non-JSON line.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::Arc;

use boss_engine_driver::{AgentDriver, ProgressIdentityStore, ProgressSessionConfig, ProgressSessionNormalizer};
use boss_protocol::WorkerEvent;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

#[cfg(test)]
mod tests;

/// Default per-line ceiling: 1 MiB.
///
/// Two orders of magnitude above any real envelope (Codex's largest observed
/// item — a `command_execution` carrying `aggregated_output` — is kilobytes),
/// while still bounding what a runaway writer can make the engine buffer.
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Tunables for [`StdoutJsonlProgressReader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderConfig {
    /// Longest line the reader will buffer before discarding it. A line that
    /// exceeds this is dropped up to and including its newline; the reader
    /// resynchronises on the next line rather than truncating mid-envelope and
    /// handing the driver a corrupt prefix.
    pub max_line_bytes: usize,
}

impl Default for ReaderConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        }
    }
}

/// One progress event decoded off the stdout stream.
///
/// Deliberately the same two pieces of information the hook/socket ingress
/// extracts per payload (`boss_engine::events_socket::IncomingHookEvent`'s
/// `event` + `transcript_path`), so the engine-side adapter is a struct
/// re-shuffle and both transports reach the activity machine carrying the same
/// shapes. `run_id` is not on here: the stdout stream has no run correlation
/// field to read — the caller owns the process it is reading and therefore
/// already knows which run it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressEnvelope {
    /// The driver-normalised event that drives the activity machine.
    pub event: WorkerEvent,
    pub tool_call_id: Option<String>,
    /// Where this driver's transcript for the session lives, if the envelope
    /// carried it. Resolved through
    /// [`AgentDriver::transcript_path_for_session`], exactly as the socket
    /// ingress does, so live-status transcript discovery works identically on
    /// both transports. `None` on envelopes that don't carry it; the engine
    /// retries on a later one.
    pub transcript_path: Option<String>,
}

/// What the reader saw on the stream, for logging and assertions.
///
/// Every counter except `events_emitted` records something the reader
/// *tolerated*. They exist so a hookless worker that goes quiet can be
/// diagnosed — "3000 lines read, 0 events emitted, 3000 unrecognised" is a
/// driver/normaliser mismatch, whereas "0 lines read" is a stream that never
/// produced anything.
///
/// The reader builds this by starting from [`Default`] and incrementing as it
/// goes; the derived builder exists to satisfy the repo's giant-struct
/// convention, so adding a counter here stays additive for anyone who does
/// construct one explicitly.
#[derive(bon::Builder, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReaderStats {
    /// Lines framed off the stream, including ones that were skipped.
    /// Excludes lines dropped for exceeding `max_line_bytes` (counted by
    /// `oversized_lines` instead — nothing was ever framed).
    pub lines_read: u64,
    /// Envelopes the driver recognised and the reader yielded.
    pub events_emitted: u64,
    /// Empty or whitespace-only lines.
    pub blank_lines: u64,
    /// Lines that were not valid JSON — interleaved worker chatter, a
    /// truncated final fragment, or invalid UTF-8.
    pub non_json_lines: u64,
    /// Valid JSON the driver declined to normalise: an unknown variant, a
    /// missing field, or a shape added by a newer CLI release.
    pub unrecognised_envelopes: u64,
    /// Lines discarded for exceeding [`ReaderConfig::max_line_bytes`].
    pub oversized_lines: u64,
    /// Trailing fragments seen at end of stream with no terminating newline —
    /// i.e. the stream closed mid-envelope. At most 1 per stream.
    pub unterminated_tails: u64,
    /// Set when the read failed with an I/O error and the reader stopped early
    /// rather than at a clean end of stream.
    pub ended_with_io_error: bool,
    /// Set when the caller supplied a
    /// [`ProgressSessionConfig::resume_state`] the driver's session refused.
    ///
    /// The reader then yields nothing at all rather than reading a resumed
    /// stream with an un-resumed session: mid-stream bytes decoded against a
    /// zeroed session are worse than no events, because they look like a
    /// healthy run while re-announcing state the run already reported. The
    /// caller is expected to surface this to an operator.
    pub resume_state_rejected: bool,
}

/// One framed line, or the reason there wasn't one.
pub enum RawLine {
    /// A newline-terminated line, terminator stripped.
    Complete(Vec<u8>),
    /// End of stream with unterminated bytes buffered — the writer closed
    /// mid-envelope (or simply omitted a trailing newline).
    Trailing(Vec<u8>),
    /// A line over the byte ceiling. Discarded rather than truncated: half an
    /// envelope is not a smaller envelope, it is a corrupt one.
    Oversized,
    /// Clean end of stream with nothing buffered.
    Eof,
}

/// Reads newline-delimited JSON progress envelopes off a worker's stdout and
/// normalises each through the driver that produced it.
///
/// See the crate docs for the transport split and the tolerated-anomaly list.
#[derive(bon::Builder)]
pub struct StdoutJsonlProgressReader<R> {
    reader: BufReader<R>,
    driver: Arc<dyn AgentDriver>,
    progress_session: Option<Box<dyn ProgressSessionNormalizer>>,
    pending_events: VecDeque<ProgressEnvelope>,
    config: ReaderConfig,
    stats: ReaderStats,
    /// Bytes taken off the stream so far, counted at the framing boundary.
    ///
    /// This is the reader's own position, not the writer's: it advances only
    /// as [`Self::next_raw_line`] consumes from the buffer, so immediately
    /// after [`Self::next_event`] returns it names the end of the line that
    /// produced the returned envelope. That is precisely the position a
    /// durable resume point has to record — anything derived from the
    /// *writer* would be ahead of what the engine has actually acted on.
    consumed_bytes: u64,
}

impl<R: AsyncRead + Unpin> StdoutJsonlProgressReader<R> {
    /// Wrap `stream` with the default [`ReaderConfig`], decoding through
    /// `driver`.
    ///
    /// `driver` is whatever the caller resolved out of the registry for this
    /// run — this crate never names a concrete driver, so the same reader
    /// serves every `StdoutJsonl` backend.
    pub fn new(stream: R, driver: Arc<dyn AgentDriver>) -> Self {
        Self::with_config_and_session(
            stream,
            driver,
            ReaderConfig::default(),
            ProgressSessionConfig::default(),
        )
    }

    /// Wrap a stream whose owning execution is `run_id`.
    ///
    /// The run context is passed only to the driver's per-ingress normalizer;
    /// the generic reader remains unaware of driver-specific workspace or
    /// transcript layouts.
    pub fn for_run(
        stream: R,
        driver: Arc<dyn AgentDriver>,
        run_id: impl Into<String>,
        identity_store: Option<Arc<dyn ProgressIdentityStore>>,
    ) -> Self {
        Self::with_config_and_session(
            stream,
            driver,
            ReaderConfig::default(),
            ProgressSessionConfig {
                run_id: Some(run_id.into()),
                identity_store,
                ..ProgressSessionConfig::default()
            },
        )
    }

    /// Wrap a run-correlated JSONL stream with an explicit provider source
    /// and transcript path.
    ///
    /// File-backed rollout ingress uses this entry point so the driver creates
    /// its rollout-dialect session normalizer. Framing, anomaly handling, line
    /// bounds, and ordered batch delivery remain this same reader.
    pub fn for_session(stream: R, driver: Arc<dyn AgentDriver>, session_config: ProgressSessionConfig) -> Self {
        Self::with_config_and_session(stream, driver, ReaderConfig::default(), session_config)
    }

    /// [`Self::new`] with an explicit config.
    pub fn with_config(stream: R, driver: Arc<dyn AgentDriver>, config: ReaderConfig) -> Self {
        Self::with_config_and_session(stream, driver, config, ProgressSessionConfig::default())
    }

    fn with_config_and_session(
        stream: R,
        driver: Arc<dyn AgentDriver>,
        config: ReaderConfig,
        session_config: ProgressSessionConfig,
    ) -> Self {
        let mut progress_session = driver.progress_session(&session_config);
        let mut stats = ReaderStats::default();
        if let Some(state) = session_config.resume_state.as_ref() {
            let restored = match progress_session.as_mut() {
                Some(session) => session.restore_resume_state(state),
                None => Err("driver produced no progress session to resume".to_owned()),
            };
            if let Err(err) = restored {
                tracing::error!(
                    %err,
                    "jsonl progress: refusing to read a resumed stream with an un-resumed session",
                );
                stats.resume_state_rejected = true;
                progress_session = None;
            }
        }
        Self {
            reader: BufReader::new(stream),
            driver,
            progress_session,
            pending_events: VecDeque::new(),
            config,
            stats,
            consumed_bytes: 0,
        }
    }

    /// What the reader has seen so far.
    pub fn stats(&self) -> ReaderStats {
        self.stats
    }

    /// Bytes consumed off the stream through the end of the last framed line.
    ///
    /// Read this immediately after [`Self::next_event`] returns `Some` and it
    /// names the end of the line that produced that envelope — including any
    /// blank, non-JSON or driver-declined lines skipped on the way to it,
    /// which is correct, because a skipped line produced nothing to replay.
    ///
    /// It advances a whole *line* at a time, while [`Self::next_event`] yields
    /// one *envelope* at a time, so it is only a truthful resume point when
    /// [`Self::at_record_boundary`] agrees — see that method.
    pub fn consumed_bytes(&self) -> u64 {
        self.consumed_bytes
    }

    /// Whether the reader holds no further envelopes from the line it last
    /// framed.
    ///
    /// One record can normalise to several [`WorkerEvent`]s — a Codex
    /// `task_complete` that also drains queued notifications yields
    /// `[Notification.., Stop]` — and they are handed out one call at a time
    /// from a buffer this drains. [`Self::consumed_bytes`] is already at the
    /// end of that whole line from the *first* of them, so a caller that
    /// persisted it there would name a position past envelopes it has not
    /// dispatched yet: a crash in that window skips the rest of the line,
    /// including a `Stop`.
    ///
    /// Read immediately after [`Self::next_event`] returns `Some`, this is
    /// `true` exactly when that envelope was the line's last, which is the
    /// only moment `consumed_bytes` is safe to make durable.
    pub fn at_record_boundary(&self) -> bool {
        self.pending_events.is_empty()
    }

    /// The driver session's resumable state as of the last line consumed.
    ///
    /// Snapshotted alongside [`Self::consumed_bytes`] so a persisted resume
    /// point carries the session state that belongs to exactly that offset.
    pub fn resume_state(&self) -> Option<serde_json::Value> {
        self.progress_session.as_ref()?.resume_state()
    }

    /// Yield the next envelope the driver recognised.
    ///
    /// Skips — and counts — blank lines, non-JSON output, and envelopes the
    /// driver declines, so a single unparseable line never ends the stream.
    /// Returns `None` at end of stream, and also on an I/O error (recorded in
    /// [`ReaderStats::ended_with_io_error`]): once the pipe is broken there is
    /// nothing left to read, and returning `None` lets the caller finish its
    /// loop normally instead of unwinding.
    pub async fn next_event(&mut self) -> Option<ProgressEnvelope> {
        if self.stats.resume_state_rejected {
            return None;
        }
        loop {
            if let Some(envelope) = self.pending_events.pop_front() {
                self.stats.events_emitted += 1;
                return Some(envelope);
            }

            let line = self.next_raw_line().await;
            if matches!(line, RawLine::Eof) {
                return None;
            }
            self.pending_events.extend(normalize_line(
                line,
                self.driver.as_ref(),
                &mut self.progress_session,
                self.config,
                &mut self.stats,
            ));
        }
    }

    /// Frame one line off the stream, enforcing the byte ceiling.
    ///
    /// Reassembles across read boundaries (a `fill_buf` may hand back any
    /// fraction of a line), so a partial envelope is never handed on as if it
    /// were whole.
    async fn next_raw_line(&mut self) -> RawLine {
        let mut partial = Vec::new();
        let mut skipping = false;
        loop {
            let chunk = match self.reader.fill_buf().await {
                Ok([]) => {
                    return frame_chunk(&mut partial, &mut skipping, &[], true, self.config)
                        .pop()
                        .unwrap_or(RawLine::Eof);
                }
                Ok(available) => {
                    let count = available
                        .iter()
                        .position(|b| *b == b'\n')
                        .map_or(available.len(), |index| index + 1);
                    available[..count].to_vec()
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.stats.ended_with_io_error = true;
                    tracing::warn!(%error, "stdout progress: read failed");
                    return RawLine::Eof;
                }
            };
            self.reader.consume(chunk.len());
            self.consumed_bytes += chunk.len() as u64;
            if let Some(line) = frame_chunk(&mut partial, &mut skipping, &chunk, false, self.config).pop() {
                return line;
            }
        }
    }
}

/// Synchronous framing with caller-owned checkpoint state. Oversized lines are
/// discarded through their terminator, including when chunks straddle it.
pub fn frame_chunk(
    partial: &mut Vec<u8>,
    skipping: &mut bool,
    bytes: &[u8],
    eof: bool,
    config: ReaderConfig,
) -> Vec<RawLine> {
    let mut lines = Vec::new();
    for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
        let terminated = piece.last() == Some(&b'\n');
        let payload = if terminated { &piece[..piece.len() - 1] } else { piece };
        if !*skipping {
            if partial.len().saturating_add(payload.len()) > config.max_line_bytes {
                partial.clear();
                *skipping = true;
            } else {
                partial.extend_from_slice(payload);
            }
        }
        if terminated {
            lines.push(if *skipping {
                RawLine::Oversized
            } else {
                RawLine::Complete(std::mem::take(partial))
            });
            *skipping = false;
        }
    }
    if eof {
        if *skipping {
            lines.push(RawLine::Oversized);
        } else if !partial.is_empty() {
            lines.push(RawLine::Trailing(std::mem::take(partial)));
        }
        *skipping = false;
    }
    lines
}

/// Shared normalization and anomaly accounting for stream and durable file ingress.
pub fn normalize_line(
    line: RawLine,
    driver: &dyn AgentDriver,
    progress_session: &mut Option<Box<dyn ProgressSessionNormalizer>>,
    config: ReaderConfig,
    stats: &mut ReaderStats,
) -> Vec<ProgressEnvelope> {
    let bytes = match line {
        RawLine::Complete(bytes) => {
            stats.lines_read += 1;
            bytes
        }
        RawLine::Trailing(bytes) => {
            stats.lines_read += 1;
            stats.unterminated_tails += 1;
            tracing::debug!(
                bytes = bytes.len(),
                "stdout progress: stream ended without a trailing newline; \
                         parsing the residual fragment",
            );
            bytes
        }
        RawLine::Oversized => {
            stats.oversized_lines += 1;
            tracing::warn!(
                max_line_bytes = config.max_line_bytes,
                "stdout progress: discarded an over-long line; resynchronising at the next newline",
            );
            return Vec::new();
        }
        RawLine::Eof => return Vec::new(),
    };

    // Lossy on purpose: invalid UTF-8 becomes replacement characters,
    // which fail the JSON parse below and are skipped like any other
    // non-JSON line. Erroring here would let one bad byte end a
    // worker's entire progress stream.
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        stats.blank_lines += 1;
        return Vec::new();
    }

    let raw: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            stats.non_json_lines += 1;
            tracing::debug!(
                %err,
                "stdout progress: skipping a non-JSON line (interleaved worker output or a truncated fragment)",
            );
            return Vec::new();
        }
    };

    let normalized = match progress_session.as_mut() {
        Some(session) => session.normalize_progress_events(&raw),
        None => driver.normalize_progress_event(&raw).map(|event| vec![event]),
    };
    match normalized {
        Ok(events) => {
            let tool_call_id = progress_session.as_ref().map_or_else(
                || boss_engine_driver::hook_tool_call_id(&raw),
                |session| session.tool_call_id(&raw),
            );
            let transcript_path = match progress_session.as_mut() {
                Some(session) => session.transcript_path_for_session(&raw),
                None => driver.transcript_path_for_session(&raw),
            };
            events
                .into_iter()
                .map(|event| ProgressEnvelope {
                    tool_call_id: tool_call_id.clone(),
                    event,
                    transcript_path: transcript_path.clone(),
                })
                .collect()
        }
        Err(err) => {
            // The expected steady state for a stream that mixes
            // progress envelopes with variants the driver has no
            // mapping for. Debug, not warn: an unrecognised variant is
            // this transport's normal case, not a fault.
            stats.unrecognised_envelopes += 1;
            tracing::debug!(
                %err,
                "stdout progress: driver declined an envelope; skipping",
            );
            Vec::new()
        }
    }
}
