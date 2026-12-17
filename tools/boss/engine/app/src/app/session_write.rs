//! Socket progress and stalled-session diagnostics shared with the queue.

use super::*;
use std::io;
use std::time::Duration;
use tokio::io::AsyncWrite;

/// Only routing metadata, never envelope contents, belongs in a kick log.
#[derive(Debug)]
pub(super) struct EnvelopeSummary {
    kind: String,
    topic: Option<String>,
    pub(super) size_bytes: usize,
}

impl EnvelopeSummary {
    pub(super) fn from_line(line: &str) -> Self {
        #[derive(serde::Deserialize)]
        struct Envelope {
            payload: Payload,
        }
        #[derive(serde::Deserialize)]
        struct Payload {
            #[serde(rename = "type")]
            kind: String,
            topic: Option<String>,
        }
        // Deserialize only metadata; large payload fields are skipped without
        // allocating another copy of the response tree.
        // Diagnostic parsing must not interrupt delivery of a valid serialized
        // frame (for example, one deeper than the deserializer's depth limit).
        let payload = serde_json::from_str::<Envelope>(line)
            .map(|envelope| envelope.payload)
            .unwrap_or(Payload {
                kind: "unknown".to_owned(),
                topic: None,
            });
        Self {
            kind: payload.kind,
            topic: payload.topic,
            size_bytes: line.len(),
        }
    }
}

impl SessionSink {
    pub(super) fn log_stuck(&self, session_id: &str, reason: &str, topic: Option<&str>) {
        let q = self.queue.lock().expect("session queue lock poisoned");
        let stats = q.stats();
        let overtaking_head = q.priority.front().or_else(|| q.interactive.front());
        let queued_head = overtaking_head.or_else(|| q.items.front()).and_then(|(_, env)| {
            serde_json::to_string(env)
                .ok()
                .map(|line| EnvelopeSummary::from_line(&line))
        });
        tracing::warn!(
            session_id,
            reason,
            topic,
            queue_depth = stats.depth,
            priority_depth = stats.priority_depth,
            oldest_age_ms = stats.oldest_age_ms,
            write_idle_ms = ?q.last_write_progress.map(|at| at.elapsed().as_millis()),
            head_kind = ?queued_head.as_ref().map(|head| head.kind.as_str()),
            head_topic = ?queued_head.as_ref().and_then(|head| head.topic.as_deref()),
            head_size_bytes = ?queued_head.as_ref().map(|head| head.size_bytes),
            in_flight_kind = ?q.in_flight.as_ref().map(|head| head.kind.as_str()),
            in_flight_topic = ?q.in_flight.as_ref().and_then(|head| head.topic.as_deref()),
            in_flight_size_bytes = ?q.in_flight.as_ref().map(|head| head.size_bytes),
            "slow subscriber: disconnecting"
        );
    }

    /// A timeout applies to each partial write, not the whole frame. A large
    /// response can take arbitrarily long provided the socket keeps accepting
    /// bytes. A non-reader times out even without further broker publishes.
    pub(super) async fn write_frame<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        line: &str,
        session_id: &str,
    ) -> io::Result<()> {
        self.set_in_flight(Some(EnvelopeSummary::from_line(line)));
        log_write_started(session_id, line);
        let result = self.write_bytes(writer, &[line.as_bytes(), b"\n"]).await;
        self.finish_write(session_id, line.len(), &result);
        self.set_in_flight(None);
        result
    }

    /// Record what the writer is sending, for the stalled-session log. Returns
    /// what it replaced, so a frame written between the fragments of another
    /// can restore it.
    pub(super) fn set_in_flight(&self, summary: Option<EnvelopeSummary>) -> Option<EnvelopeSummary> {
        let mut queue = self.queue.lock().expect("session queue lock poisoned");
        std::mem::replace(&mut queue.in_flight, summary)
    }

    /// Log the end of a frame. A failed write also ends the session.
    pub(super) fn finish_write(&self, session_id: &str, length_bytes: usize, result: &io::Result<()>) {
        tracing::info!(
            session_id,
            length_bytes,
            success = result.is_ok(),
            "frontend frame write finished"
        );
        if let Err(err) = result {
            if err.kind() == io::ErrorKind::TimedOut {
                self.log_stuck(session_id, "socket write made no progress", None);
            } else {
                tracing::error!(session_id, ?err, "failed to write event to frontend socket");
            }
            self.shutdown_with_reason(super::session_end::SessionEndReason::from_write_error(err));
        }
    }

    pub(super) async fn write_bytes<W: AsyncWrite + Unpin>(&self, writer: &mut W, parts: &[&[u8]]) -> io::Result<()> {
        let idle_timeout = Duration::from_millis(STUCK_CLIENT_AGE_MS);
        for mut bytes in parts.iter().copied() {
            while !bytes.is_empty() {
                let written = tokio::time::timeout(idle_timeout, writer.write(bytes)).await??;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                self.queue
                    .lock()
                    .expect("session queue lock poisoned")
                    .last_write_progress = Some(tokio::time::Instant::now());
                bytes = &bytes[written..];
            }
        }
        tokio::time::timeout(idle_timeout, writer.flush()).await??;
        Ok(())
    }
}

/// Log before awaiting the write: shutdown may cancel it in the middle of a
/// frame. Samples are bounded raw bytes, not UTF-8 slices, so a multibyte
/// character at either boundary is harmless.
pub(super) fn log_write_started(session_id: &str, line: &str) {
    let bytes = line.as_bytes();
    tracing::info!(
        session_id,
        length_bytes = bytes.len(),
        prefix_bytes = ?&bytes[..bytes.len().min(128)],
        suffix_bytes = ?&bytes[bytes.len().saturating_sub(128)..],
        "frontend frame write started"
    );
}
