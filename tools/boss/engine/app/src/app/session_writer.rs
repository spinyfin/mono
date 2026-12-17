//! The task that writes one session's outbound queue to its socket.
//!
//! A frame is normally written whole, so everything queued behind it waits for
//! as long as the client takes to read it. The priority lane does not help:
//! it is consulted when the writer picks its *next* frame, and by then a 75 MB
//! board may have tens of seconds of writing left.
//!
//! The app's session can therefore interleave. Once the app has registered
//! [`boss_frame_lanes::CAPABILITY`] and while the `interleaved_app_frames` flag
//! is on, a bulk frame is written in fragments, and control pushes and small
//! replies go between them. The same frames also go out while a bulk frame is
//! being serialized, and while the app has asked for the bulk lane to be held.
//! Every other session, and the app's with the flag off, gets whole frames in
//! queue order.

use super::session_end::SessionEndReason;
use super::session_write::{EnvelopeSummary, log_write_started};
use super::*;
use boss_feature_flags::{FeatureFlagsStore, INTERLEAVED_APP_FRAMES_FLAG};
use boss_frame_lanes::{BulkFlow, Fragments, MAX_FRAGMENT_BYTES, encode_overtaking};
use boss_metrics::population_timing::{self, PopulationTrace, elapsed_ms, segment};
use std::io;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncWrite;

/// Overtaking bytes written between two fragments before the bulk frame gets
/// its next one, so a stream of small frames cannot stall a board.
const OVERTAKING_BURST_BYTES: usize = 4 * MAX_FRAGMENT_BYTES;

/// Longest the app can hold the bulk lane with one request. The app releases
/// it once it has decoded half its backlog, 64 MiB, which takes it about 5 to
/// 10 s. If the release never comes, writing resumes and the per-write timeout
/// deals with an app that has stopped reading.
const MAX_BULK_HOLD: Duration = Duration::from_secs(30);

/// Whether this session interleaves its frames.
#[derive(Default)]
pub(super) struct Interleave(OnceLock<Arc<FeatureFlagsStore>>);

impl Interleave {
    /// The client can read interleaved frames.
    pub(super) fn negotiate(&self, flags: Arc<FeatureFlagsStore>) {
        let _ = self.0.set(flags);
    }

    /// Read for every frame, so turning the flag off applies to a connection
    /// that is already open.
    pub(super) fn active(&self) -> bool {
        self.0
            .get()
            .is_some_and(|flags| flags.is_enabled(INTERLEAVED_APP_FRAMES_FLAG))
    }
}

/// The app's request to pause the bulk lane while it decodes a backlog.
#[derive(Default)]
pub(super) struct BulkHold {
    until: Option<tokio::time::Instant>,
    /// The request reader is waiting for queue room, so it cannot read the
    /// app's release. Holding the lane then would deadlock the session.
    pub(super) reader_blocked: bool,
}

impl BulkHold {
    /// How much longer the bulk lane must wait, or `None` if it may proceed.
    pub(super) fn remaining(&self, closed: bool) -> Option<Duration> {
        let remaining = self.until?.checked_duration_since(tokio::time::Instant::now())?;
        (!closed && !self.reader_blocked && !remaining.is_zero()).then_some(remaining)
    }
}

impl SessionSink {
    pub(super) fn set_bulk_flow(&self, flow: BulkFlow) {
        self.queue.lock().expect("session queue lock poisoned").bulk_hold.until = match flow {
            BulkFlow::Hold => Some(tokio::time::Instant::now() + MAX_BULK_HOLD),
            BulkFlow::Release => None,
        };
        self.wakers.writer.notify_one();
    }

    fn bulk_hold_remaining(&self) -> Option<Duration> {
        let queue = self.queue.lock().expect("session queue lock poisoned");
        queue.bulk_hold.remaining(queue.closed)
    }

    fn next_overtaking(&self) -> Option<FrontendEventEnvelope> {
        let envelope = self
            .queue
            .lock()
            .expect("session queue lock poisoned")
            .pop_overtaking()?;
        self.wakers.drained.notify_one();
        Some(envelope)
    }

    /// Resolves once an overtaking frame is queued.
    async fn overtaking_ready(&self) {
        self.writer_wakeup(SessionQueue::has_overtaking).await;
    }

    /// Wait until `ready` holds, checking again whenever the queue changes.
    async fn writer_wakeup(&self, ready: impl Fn(&SessionQueue) -> bool) {
        loop {
            let notified = self.wakers.writer.notified();
            if ready(&self.queue.lock().expect("session queue lock poisoned")) {
                return;
            }
            notified.await;
        }
    }
}

/// A bulk frame ready to be written.
struct SerializedFrame {
    line: String,
    summary: EnvelopeSummary,
}

#[derive(bon::Builder)]
pub(super) struct SessionWriter<W> {
    sink: Arc<SessionSink>,
    writer: W,
    session_id: String,
    peer_is_worker: bool,
    peer_is_progression: bool,
    feature_flags: Arc<FeatureFlagsStore>,
}

impl<W: AsyncWrite + Unpin> SessionWriter<W> {
    /// Write until the queue is closed and drained, or a write fails.
    pub(super) async fn run(mut self) {
        while let Some(event) = self.sink.next().await {
            let event = self.sanitize(event);
            let interleave = self.sink.interleave.active();
            let written = if interleave && overtakes(&event) {
                self.write_overtaking(&event).await.map(|_| ())
            } else {
                self.write_bulk(event, interleave).await
            };
            if written.is_err() {
                break;
            }
        }
        // Make sure the reader loop wakes if we exited from a write failure
        // rather than an explicit shutdown. A write failure already recorded
        // its own reason; this only names the exit when nothing else did.
        self.sink.shutdown_with_reason(SessionEndReason::WriterStopped);
    }

    /// The exposure boundary's single write choke point. Every frame leaving
    /// a worker-classified connection passes through here, request responses
    /// and topic pushes alike, so no handler has to remember to sanitize, and
    /// a verb added later cannot leak a `transcript_path` by forgetting to.
    /// The app pays nothing but a bool test per frame.
    ///
    /// The flag is read per event rather than snapshotted at connect, so
    /// flipping `worker_rpc_tier` takes effect on connections that are already
    /// open, the same evaluation point the verb gate uses.
    fn sanitize(&self, mut event: FrontendEventEnvelope) -> FrontendEventEnvelope {
        if self.peer_is_progression || (self.peer_is_worker && self.feature_flags.is_enabled("worker_rpc_tier")) {
            event.payload = sanitize_event_for_worker(event.payload);
        }
        event
    }

    /// Write one frame of the bulk lane.
    async fn write_bulk(&mut self, event: FrontendEventEnvelope, interleave: bool) -> io::Result<()> {
        let request_id = event.request_id.clone();
        let result = self.write_bulk_frame(event, interleave).await;
        let delivered = matches!(result, Ok(true));
        self.sink.complete_response_delivery(request_id.as_deref(), delivered);
        result.map(|_| ())
    }

    /// Returns whether the frame was written; `Ok(false)` is a frame that
    /// could not be serialized, which costs the client that frame only.
    async fn write_bulk_frame(&mut self, event: FrontendEventEnvelope, interleave: bool) -> io::Result<bool> {
        // If this response has a stashed population-timing trace, complete it
        // here: the serialize and socket-write costs live on this task, not
        // the handler's. `None` for every non-population event.
        let mut trace = event
            .request_id
            .as_deref()
            .and_then(|id| self.sink.take_population_trace(id));
        if let Some(trace) = trace.as_mut() {
            trace.record_queue_wait();
        }
        let merge_ack =
            matches!(event.payload, FrontendEvent::MergeWhenReadyAccepted { .. }).then(|| event.request_id.clone());

        self.write_stage(trace.as_ref(), segment::SERIALIZE).await?;
        let serialize_start = Instant::now();
        let serialized = if interleave {
            self.serialize_while_overtaking(event).await?
        } else {
            serialize(&event)
        };
        let frame = match serialized {
            Ok(frame) => frame,
            Err(err) => {
                tracing::error!(?err, "failed to serialize frontend event");
                return Ok(false);
            }
        };
        if let Some(trace) = trace.as_mut() {
            trace.record_serialize(elapsed_ms(serialize_start), frame.line.len());
        }

        self.write_stage(trace.as_ref(), segment::SOCKET_WRITE).await?;
        let write_start = Instant::now();
        let length_bytes = frame.line.len();
        self.sink.set_in_flight(Some(frame.summary));
        log_write_started(&self.session_id, &frame.line);
        let result = if interleave {
            self.write_fragments(&frame.line).await
        } else {
            self.sink
                .write_bytes(&mut self.writer, &[frame.line.as_bytes(), b"\n"])
                .await
        };
        self.sink.finish_write(&self.session_id, length_bytes, &result);
        self.sink.set_in_flight(None);
        if let Some(request_id) = merge_ack {
            tracing::info!(
                ?request_id,
                elapsed_ms = elapsed_ms(write_start),
                write_failed = result.is_err(),
                "merge acknowledgement socket write completed"
            );
        }
        if let Some(trace) = trace {
            finish_trace(trace, write_start);
        }
        result.map(|()| true)
    }

    async fn write_stage(&mut self, trace: Option<&PopulationTrace>, stage: &'static str) -> io::Result<()> {
        board_progress::write_stage(&self.sink, &mut self.writer, &self.session_id, trace, stage).await
    }

    /// Serialize on a blocking thread, writing overtaking frames meanwhile:
    /// a full board takes hundreds of milliseconds.
    async fn serialize_while_overtaking(
        &mut self,
        event: FrontendEventEnvelope,
    ) -> io::Result<serde_json::Result<SerializedFrame>> {
        let mut serialized = tokio::task::spawn_blocking(move || serialize(&event));
        loop {
            self.write_queued_overtaking().await?;
            tokio::select! {
                biased;
                result = &mut serialized => return result.map_err(io::Error::other),
                _ = self.sink.overtaking_ready() => {}
            }
        }
    }

    async fn write_fragments(&mut self, line: &str) -> io::Result<()> {
        let mut fragments = Fragments::new(line, MAX_FRAGMENT_BYTES);
        let mut unit = Vec::with_capacity(MAX_FRAGMENT_BYTES.min(line.len()) + 2);
        loop {
            self.wait_out_bulk_hold().await?;
            if !fragments.next_unit(&mut unit) {
                return Ok(());
            }
            self.sink.write_bytes(&mut self.writer, &[&unit]).await?;
            self.write_queued_overtaking().await?;
        }
    }

    async fn wait_out_bulk_hold(&mut self) -> io::Result<()> {
        while let Some(remaining) = self.sink.bulk_hold_remaining() {
            self.write_queued_overtaking().await?;
            let sink = self.sink.clone();
            let changed =
                sink.writer_wakeup(|queue| queue.has_overtaking() || queue.bulk_hold.remaining(queue.closed).is_none());
            if tokio::time::timeout(remaining, changed).await.is_err() {
                tracing::warn!(session_id = %self.session_id, held_ms = MAX_BULK_HOLD.as_millis(), "app did not release the bulk lane; writing again");
            }
        }
        Ok(())
    }

    /// Write the overtaking frames queued now, up to one burst.
    async fn write_queued_overtaking(&mut self) -> io::Result<()> {
        let mut written = 0;
        while written < OVERTAKING_BURST_BYTES {
            let Some(event) = self.sink.next_overtaking() else {
                break;
            };
            let event = self.sanitize(event);
            written += self.write_overtaking(&event).await?;
        }
        Ok(())
    }

    /// Write one small frame ahead of the bulk lane, possibly between two
    /// fragments. Returns its length.
    async fn write_overtaking(&mut self, event: &FrontendEventEnvelope) -> io::Result<usize> {
        let request_id = event.request_id.as_deref();
        let frame = match serialize(event) {
            Ok(frame) => frame,
            Err(err) => {
                tracing::error!(?err, "failed to serialize frontend event");
                self.sink.complete_response_delivery(request_id, false);
                return Ok(0);
            }
        };
        let mut unit = Vec::with_capacity(frame.line.len() + 2);
        encode_overtaking(&frame.line, &mut unit);
        let interrupted = self.sink.set_in_flight(Some(frame.summary));
        log_write_started(&self.session_id, &frame.line);
        let result = self.sink.write_bytes(&mut self.writer, &[&unit]).await;
        self.sink.finish_write(&self.session_id, frame.line.len(), &result);
        self.sink.set_in_flight(interrupted);
        self.sink.complete_response_delivery(request_id, result.is_ok());
        result.map(|()| frame.line.len())
    }
}

/// Whether the writer took this frame from a lane that overtakes.
fn overtakes(event: &FrontendEventEnvelope) -> bool {
    matches!(event.payload, FrontendEvent::EngineRequest { .. })
        || (event.request_id.is_some() && boss_frame_lanes::may_overtake(&event.payload))
}

fn serialize(event: &FrontendEventEnvelope) -> serde_json::Result<SerializedFrame> {
    let line = serde_json::to_string(event)?;
    let summary = EnvelopeSummary::from_line(&line);
    Ok(SerializedFrame { line, summary })
}

fn finish_trace(mut trace: PopulationTrace, write_start: Instant) {
    trace.record_plain(segment::SOCKET_WRITE, elapsed_ms(write_start));
    let total_ms = trace.elapsed_ms();
    trace.record_plain(segment::TOTAL, total_ms);
    trace.finish_progress();
    trace.log_if_slow();
    if let Some(log) = population_timing::global() {
        trace.flush(log);
    }
}
