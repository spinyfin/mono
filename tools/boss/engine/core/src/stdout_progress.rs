//! Engine attachment point for the stdout-JSONL progress ingress.
//!
//! [`crate::events_socket`] is the ingress for a
//! [`crate::driver::ProgressIngress::HookCallback`] driver: its worker's hooks
//! fire the `boss-event` shim, which forwards each payload over the unix
//! events socket. Byte-stream drivers have no progress shim or progress hooks:
//! pane-hosted drivers use
//! [`crate::driver::ProgressIngress::AgentJsonlFile`] because Ghostty owns the
//! pty master. Without something reading the selected stream such a worker
//! emits no progress at all: it never leaves `Spawning`, the staleness sweep
//! sees no cadence, and no `Stop` ever reaches the completion handler.
//!
//! This module is the engine side of that reader. The framing, parsing, and
//! tolerance machinery lives in [`boss_engine_stdout_progress`]; here we
//! resolve the run's driver through [`crate::driver::DriverRegistry`], adapt
//! each decoded envelope into the same [`IncomingHookEvent`] the socket path
//! produces, and hand it to a [`WorkerEventSink`]. The engine's sink is
//! `ServerState`, whose implementation calls the identical dispatch fan-out
//! the socket accept loop calls — so both transports drive one activity
//! machine over one code path, and each byte-stream arm is an additional ingress
//! rather than a parallel implementation.
//!
//! **Claude is unaffected.** `ClaudeDriver` is a `HookCallback` driver; its
//! progress keeps arriving over the events socket exactly as before and never
//! touches this module.
//!
//! # What is not here
//!
//! [`run_stdout_progress_ingress`] remains generic over [`AsyncRead`] for
//! engine-owned child stdout, SSH channels, and tests. Production pane-hosted
//! Codex uses [`crate::agent_jsonl_progress`] to expose the growing rollout
//! file as that same `AsyncRead`; it does not redirect or scrape pane output.

use std::sync::Arc;

use boss_engine_stdout_progress::{ReaderStats, StdoutJsonlProgressReader};
use tokio::io::AsyncRead;

use crate::events_socket::IncomingHookEvent;

/// Where decoded progress events go.
///
/// A seam rather than a direct `ServerState` call so the ingress loop below
/// depends on nothing but the event shape: the engine implements this to run
/// its dispatch fan-out, and tests implement it to record what arrived.
#[async_trait::async_trait]
pub trait WorkerEventSink: Send + Sync {
    /// Engine-owned persistence for provider session identity.
    ///
    /// Lightweight test sinks may return `None`; production `ServerState`
    /// supplies WorkDb so a Codex resume marker never lives in CODEX_HOME.
    fn progress_identity_store(&self) -> Option<Arc<dyn crate::driver::ProgressIdentityStore>> {
        None
    }

    /// Record that a driver-originated **file** is being written for
    /// `run_id` — proof the driver process is alive, independent of whether
    /// the JSONL reader has parsed a single complete record from it yet.
    ///
    /// Called from `agent_jsonl_progress` in two places, both before
    /// `dispatch_worker_event` has been reached for this run:
    ///
    /// - during discovery, the moment a matching rollout shows size or
    ///   mtime growth against the pre-spawn baseline — even if the first
    ///   `session_meta` line is still incomplete or oversized;
    /// - again when discovery (or readoption) attaches to the correlated
    ///   rollout. The production sink is idempotent (`record_driver_signal`
    ///   keeps the first timestamp), so a second call is a no-op.
    ///
    /// Only a [`crate::driver::ProgressIngress::AgentJsonlFile`] driver
    /// (Codex today) calls it; `HookCallback` drivers have no equivalent
    /// "file discovered but not yet parsed" gap to close, and never call this
    /// method at all. Default no-op so test doubles don't need to implement it.
    fn record_driver_attach(&self, _run_id: &str) {}

    /// Handle one decoded progress event. Called once per envelope, in stream
    /// order. [`run_stdout_progress_ingress`] queues decoded envelopes onto a
    /// bounded channel ahead of this call, so a slow dispatch (the engine's
    /// sink ends in `on_stop`, which does DB reads and PR/CI finalisation)
    /// does not stall the reader mid-stream — but the channel is bounded, not
    /// unlimited, so a dispatch that is *consistently* slower than the worker
    /// produces envelopes will still eventually apply backpressure to the
    /// reader once the queue fills.
    async fn dispatch_worker_event(&self, incoming: IncomingHookEvent);

    /// Called by [`crate::interrupt_recovery`] just before it dispatches the
    /// turn end it recovered. Returning `false` withholds that event, for a
    /// sink that can see the turn is in fact still running.
    ///
    /// `outcome` says whether the driver recorded the cancellation or the
    /// settle window merely ran out, so the sink can remember which it was.
    async fn admit_recovered_turn_end(
        &self,
        _run_id: &str,
        _outcome: crate::interrupt_recovery::InterruptRecoveryOutcome,
    ) -> bool {
        true
    }

    /// Whether [`crate::interrupt_recovery`] should keep watching after its
    /// first synthesized turn end was vetoed because the pane still looked
    /// busy.
    ///
    /// Defaults to `false`, which preserves the one-shot behaviour for sinks
    /// that have no notion of a later real event. The production engine sink
    /// returns `true` while the run is still live and no driver-originated
    /// event has superseded the synthesized idle state.
    async fn interrupt_recovery_should_continue(&self, _run_id: &str) -> bool {
        false
    }

    /// Record a file-ingress lifecycle milestone for `run_id` — the rollout
    /// was attached, or discovery is overdue / has failed. Telemetry only:
    /// nothing downstream may change behaviour on it. The production sink
    /// puts it on the run's dispatch timeline; a test sink may ignore it.
    async fn record_ingress_observation(
        &self,
        _run_id: &str,
        _observation: crate::agent_jsonl_progress::IngressObservation,
    ) {
    }
}

/// A driver slug that is not in the [`crate::driver::DriverRegistry`].
///
/// Slugs are validated at write time, but a version skew or a stale DB row can
/// still produce one this binary does not know. Surfaced as an error rather
/// than an unwrap so a bad slug fails the one run instead of the engine.
#[derive(Debug, thiserror::Error)]
#[error("unknown driver slug: {0}")]
pub struct UnknownDriverError(pub String);

/// Envelopes queued between the reader and the sink before the reader starts
/// applying backpressure. Sized to absorb one slow `dispatch_worker_event`
/// call (the engine's sink can end in `on_stop`'s DB reads and PR/CI
/// finalisation) without the worker's stdout pipe filling — 64 envelopes is
/// generous headroom over the handful of lifecycle events a single tool call
/// produces.
const DISPATCH_QUEUE_DEPTH: usize = 64;

/// One decoded event travelling from the reader to the dispatch consumer,
/// carrying the resume point that belongs to it.
///
/// `consumed_bytes` is `None` for every envelope but the last of a line. The
/// reader's byte position advances at the *line* boundary, so a line that
/// normalises to several envelopes has only one position that is true for all
/// of them — the one taken once the last has been handed out. Persisting the
/// end-of-line offset from an earlier envelope of the same line would name a
/// resume point past records still queued for dispatch.
struct DispatchItem {
    incoming: IncomingHookEvent,
    consumed_bytes: Option<u64>,
    session_state: Option<serde_json::Value>,
}

/// Read `stream` as `run_id`'s stdout-JSONL progress stream until it ends,
/// dispatching every envelope the run's driver recognises to `sink`.
///
/// Resolves `driver_slug` against the default [`crate::driver::DriverRegistry`].
/// See [`run_stdout_progress_ingress_in`] for a caller-supplied registry.
pub async fn run_stdout_progress_ingress<R, S>(
    run_id: &str,
    driver_slug: &str,
    stream: R,
    sink: &S,
) -> Result<ReaderStats, UnknownDriverError>
where
    R: AsyncRead + Unpin,
    S: WorkerEventSink + ?Sized,
{
    run_stdout_progress_ingress_in(
        &crate::driver::DriverRegistry::default(),
        run_id,
        driver_slug,
        stream,
        sink,
    )
    .await
}

/// [`run_stdout_progress_ingress`], resolved against a caller-supplied
/// registry instead of always constructing [`crate::driver::DriverRegistry::default`].
/// Follows the repo's `*_in` injection convention (see
/// `boss_engine_effort::resolve_spawn_config_in`) so a caller that already
/// has a registry can reuse it, and so tests can exercise a driver — such as
/// an `AgentJsonlFile` one — that isn't registered by default.
///
/// The normalisation applied to the stream is a property of the run's
/// driver, not of this call site, which is what lets another file-tail
/// backend land without touching this function.
///
/// Decoded envelopes are queued onto a bounded channel and dispatched by a
/// single concurrent consumer rather than awaited inline after each
/// `next_event()`: the engine's sink can end in `on_stop`, which does DB
/// reads and PR/CI finalisation, and awaiting that inline between reads would
/// leave the worker's stdout pipe undrained for the call's whole duration —
/// with the ~64 KiB kernel pipe buffer full, the worker then blocks in
/// `write()`, wedging the very process this transport exists to observe. The
/// channel has one consumer, so stream order is preserved exactly as the
/// inline-await version delivered it; it is bounded
/// ([`DISPATCH_QUEUE_DEPTH`]), so a dispatch that is persistently slower than
/// the worker produces envelopes still applies backpressure once it fills,
/// rather than growing without limit.
///
/// Returns the reader's [`ReaderStats`] so the caller can log what the stream
/// actually produced. A worker that ends its stream having emitted zero events
/// is the diagnostic case those counters exist for: `lines_read` tells "silent
/// worker" apart from "driver could not decode anything it said".
///
/// Never panics on stream content and never returns early on a bad line — see
/// the [`boss_engine_stdout_progress`] crate docs for the tolerated-anomaly
/// list. The loop ends only at end of stream.
pub async fn run_stdout_progress_ingress_in<R, S>(
    registry: &crate::driver::DriverRegistry,
    run_id: &str,
    driver_slug: &str,
    stream: R,
    sink: &S,
) -> Result<ReaderStats, UnknownDriverError>
where
    R: AsyncRead + Unpin,
    S: WorkerEventSink + ?Sized,
{
    run_jsonl_progress_ingress_in(
        registry,
        run_id,
        driver_slug,
        stream,
        sink,
        crate::driver::ProgressSessionConfig {
            run_id: Some(run_id.to_owned()),
            identity_store: sink.progress_identity_store(),
            ..crate::driver::ProgressSessionConfig::default()
        },
    )
    .await
}

/// Shared JSONL ingress used by both process-owned stdout and agent rollout
/// files. `session_config.source` selects the driver's dialect normalizer;
/// framing and fan-out are identical.
pub async fn run_jsonl_progress_ingress_in<R, S>(
    registry: &crate::driver::DriverRegistry,
    run_id: &str,
    driver_slug: &str,
    stream: R,
    sink: &S,
    session_config: crate::driver::ProgressSessionConfig,
) -> Result<ReaderStats, UnknownDriverError>
where
    R: AsyncRead + Unpin,
    S: WorkerEventSink + ?Sized,
{
    let driver = registry
        .get(driver_slug)
        .ok_or_else(|| UnknownDriverError(driver_slug.to_owned()))?
        .clone();
    Ok(run_jsonl_progress_ingress_with_driver(run_id, driver_slug, driver, stream, sink, session_config).await)
}

/// Shared JSONL ingress with an already resolved run driver.
///
/// File-ingress preparation carries the exact `Arc<dyn AgentDriver>` used by
/// provision/spawn, so it uses this path rather than resolving a second
/// registry instance after the pane is live.
pub async fn run_jsonl_progress_ingress_with_driver<R, S>(
    run_id: &str,
    driver_slug: &str,
    driver: std::sync::Arc<dyn crate::driver::AgentDriver>,
    stream: R,
    sink: &S,
    session_config: crate::driver::ProgressSessionConfig,
) -> ReaderStats
where
    R: AsyncRead + Unpin,
    S: WorkerEventSink + ?Sized,
{
    run_jsonl_progress_ingress_checkpointed(run_id, driver_slug, driver, stream, sink, session_config, None).await
}

/// Where a resumable ingress records how far it has got.
///
/// Called once per dispatched event, *after* the engine's fan-out for that
/// event has returned, with the reader's own consumed-byte position and the
/// driver session state that belongs to it. Both come from the same
/// observation, so a restored ingress can never pair one record's offset with
/// another record's session.
///
/// Deliberately synchronous and infallible from the ingress's point of view:
/// it runs between dispatches, so it must not be able to stall or abort the
/// stream. Implementations that persist do their own error reporting.
pub trait ProgressCheckpointSink: Send + Sync {
    fn record_progress_checkpoint(&self, consumed_bytes: u64, session_state: Option<serde_json::Value>);
}

/// [`run_jsonl_progress_ingress_with_driver`] with a durable resume point.
///
/// The checkpoint is taken **after** `dispatch_worker_event` returns for the
/// event the offset belongs to, never before. That ordering is the whole
/// contract: a checkpoint written ahead of dispatch would let an engine crash
/// in the gap silently *skip* a record — and a skipped `Stop` is a turn
/// boundary that never happens, which is the exact failure a resumable
/// ingress exists to prevent. Writing it after instead bounds the crash
/// window to re-reading the single record whose dispatch had completed.
///
/// "After the event the offset belongs to" is per *record*, not per envelope.
/// The reader's byte position is a line-framing position, and one line can
/// normalise to several events; the offset belongs to the last of them and to
/// no earlier one. So the checkpoint is skipped for every envelope but the
/// line's last — see [`StdoutJsonlProgressReader::at_record_boundary`]. A
/// `task_complete` record that yields `[Notification, Stop]` therefore
/// records nothing until the `Stop` has been through the fan-out, and a crash
/// between the two replays the whole record rather than losing the boundary.
#[allow(clippy::too_many_arguments)]
pub async fn run_jsonl_progress_ingress_checkpointed<R, S>(
    run_id: &str,
    driver_slug: &str,
    driver: std::sync::Arc<dyn crate::driver::AgentDriver>,
    stream: R,
    sink: &S,
    session_config: crate::driver::ProgressSessionConfig,
    checkpoint: Option<&dyn ProgressCheckpointSink>,
) -> ReaderStats
where
    R: AsyncRead + Unpin,
    S: WorkerEventSink + ?Sized,
{
    tracing::info!(
        run_id,
        driver = driver_slug,
        source = ?session_config.source,
        resuming = session_config.resume_state.is_some(),
        "jsonl progress: ingress started"
    );

    let mut reader = StdoutJsonlProgressReader::for_session(stream, driver.clone(), session_config);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<DispatchItem>(DISPATCH_QUEUE_DEPTH);

    let produce = async {
        while let Some(envelope) = reader.next_event().await {
            // `peer_pid` is `None` by construction: it exists so the socket
            // ingress can attribute an anonymous connection to a process.
            // Here the caller owns the process being read, so `run_id` is
            // known outright and there is nothing to attribute.
            let incoming = IncomingHookEvent::resolve_call(
                driver.as_ref(),
                envelope.event,
                Some(run_id.to_owned()),
                envelope.transcript_path,
                None,
                envelope.tool_call_id,
            );
            // Snapshotted here, not in `consume`: by the time the dispatch
            // completes the reader may already be several lines further on,
            // and a checkpoint that named *that* position would skip
            // everything in between.
            //
            // And only at a record boundary: mid-line the position already
            // names the end of a line whose remaining envelopes are still
            // queued behind this one, so there is no honest offset to carry.
            let resume_point = (checkpoint.is_some() && reader.at_record_boundary())
                .then(|| (reader.consumed_bytes(), reader.resume_state()));
            let item = DispatchItem {
                incoming,
                consumed_bytes: resume_point.as_ref().map(|(bytes, _)| *bytes),
                session_state: resume_point.and_then(|(_, state)| state),
            };
            if tx.send(item).await.is_err() {
                // The consumer only ever exits when this end of the channel
                // (held by this same future) is dropped, so this arm is
                // unreachable in practice; break rather than panic if that
                // ever changes.
                break;
            }
        }
        // Dropping `tx` closes the channel so `consume` below sees `recv()`
        // return `None` once the queued envelopes are drained, and returns.
        drop(tx);
        reader.stats()
    };

    let consume = async {
        while let Some(item) = rx.recv().await {
            sink.dispatch_worker_event(item.incoming).await;
            if let (Some(checkpoint), Some(consumed_bytes)) = (checkpoint, item.consumed_bytes) {
                checkpoint.record_progress_checkpoint(consumed_bytes, item.session_state);
            }
        }
    };

    let (stats, ()) = tokio::join!(produce, consume);
    tracing::info!(
        run_id,
        driver = driver_slug,
        lines_read = stats.lines_read,
        events_emitted = stats.events_emitted,
        blank_lines = stats.blank_lines,
        non_json_lines = stats.non_json_lines,
        unrecognised_envelopes = stats.unrecognised_envelopes,
        oversized_lines = stats.oversized_lines,
        unterminated_tails = stats.unterminated_tails,
        ended_with_io_error = stats.ended_with_io_error,
        resume_state_rejected = stats.resume_state_rejected,
        "jsonl progress: ingress ended",
    );
    stats
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::live_worker_state::LiveWorkerStateRegistry;
    use crate::protocol::WorkerActivity;

    /// Claude-shaped payloads, because `ClaudeDriver` is the only registered
    /// driver today. What varies here is the *transport* — these arrive as
    /// stdout lines rather than over the socket — and the assertions are that
    /// the activity machine reaches the same states either way, with an
    /// unknown variant and a non-JSON line tolerated along the way.
    const CLAUDE_SHAPED_STDOUT: &str = concat!(
        r#"{"hook_event_name":"SessionStart","session_id":"s","source":"startup"}"#,
        "\n",
        "some interleaved non-JSON worker chatter\n",
        r#"{"hook_event_name":"PreToolUse","session_id":"s","tool_name":"Bash","tool_input":{"command":"ls"}}"#,
        "\n",
        r#"{"hook_event_name":"SomeFutureHook","session_id":"s"}"#,
        "\n",
        r#"{"hook_event_name":"Stop","session_id":"s","stop_hook_active":false}"#,
        "\n",
    );

    /// Sink that drives the real [`LiveWorkerStateRegistry`] — the same
    /// activity machine `dispatch_live_worker_state` drives from the hook
    /// path — and records the activity after each event.
    struct ActivitySink {
        registry: LiveWorkerStateRegistry,
        slot_id: u8,
        seen: Mutex<Vec<WorkerActivity>>,
        run_ids: Mutex<Vec<Option<String>>>,
    }

    impl ActivitySink {
        fn new() -> Self {
            let registry = LiveWorkerStateRegistry::new();
            let slot_id = 0;
            registry.register_spawn(slot_id, "exec-1", "model", 1_000, None);
            Self {
                registry,
                slot_id,
                seen: Mutex::new(Vec::new()),
                run_ids: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl WorkerEventSink for ActivitySink {
        async fn dispatch_worker_event(&self, incoming: IncomingHookEvent) {
            self.run_ids.lock().unwrap().push(incoming.run_id.clone());
            self.registry.apply_event(self.slot_id, &incoming.event);
            let activity = self.registry.get(self.slot_id).unwrap().activity;
            self.seen.lock().unwrap().push(activity);
        }
    }

    /// The load-bearing claim: envelopes read off stdout move the *existing*
    /// activity machine exactly as hook events do — spawning → working → idle.
    #[tokio::test]
    async fn stdout_envelopes_drive_the_activity_machine() {
        let sink = ActivitySink::new();
        assert_eq!(
            sink.registry.get(sink.slot_id).unwrap().activity,
            WorkerActivity::Spawning,
        );

        let stats = run_stdout_progress_ingress(
            "exec-1",
            crate::effort::ENGINE_DEFAULT_DRIVER,
            CLAUDE_SHAPED_STDOUT.as_bytes(),
            &sink,
        )
        .await
        .expect("the engine default driver is always registered");

        assert_eq!(
            *sink.seen.lock().unwrap(),
            vec![
                WorkerActivity::Idle,            // SessionStart(startup) leaves Spawning
                WorkerActivity::Working,         // PreToolUse
                WorkerActivity::WaitingForInput, // Stop without a declared job
            ],
        );
        assert_eq!(stats.events_emitted, 3);
        assert_eq!(stats.non_json_lines, 1);
        assert_eq!(stats.unrecognised_envelopes, 1);
    }

    /// The stdout stream carries no run-correlation field (the socket path's
    /// `_boss_run_id` has no analog), so the ingress stamps the run id it was
    /// opened for onto every event. Without it every event would be dropped by
    /// the dispatcher's missing-run_id guard.
    #[tokio::test]
    async fn every_event_carries_the_run_id_the_stream_was_opened_for() {
        let sink = ActivitySink::new();
        run_stdout_progress_ingress(
            "exec-42",
            crate::effort::ENGINE_DEFAULT_DRIVER,
            CLAUDE_SHAPED_STDOUT.as_bytes(),
            &sink,
        )
        .await
        .unwrap();

        let run_ids = sink.run_ids.lock().unwrap();
        assert_eq!(run_ids.len(), 3);
        assert!(run_ids.iter().all(|id| id.as_deref() == Some("exec-42")));
    }

    /// The transcript path is resolved through the driver's
    /// `TranscriptAccess` capability, exactly as the socket ingress does, so
    /// live-status transcript discovery works on either transport.
    #[tokio::test]
    async fn transcript_path_rides_through_from_the_payload() {
        struct Capture(Mutex<Vec<Option<String>>>);

        #[async_trait::async_trait]
        impl WorkerEventSink for Capture {
            async fn dispatch_worker_event(&self, incoming: IncomingHookEvent) {
                self.0.lock().unwrap().push(incoming.transcript_path);
            }
        }

        let stream = concat!(
            r#"{"hook_event_name":"Stop","session_id":"s","stop_hook_active":false,"transcript_path":"/t/s.jsonl"}"#,
            "\n",
            r#"{"hook_event_name":"Stop","session_id":"s","stop_hook_active":false}"#,
            "\n",
        );
        let sink = Capture(Mutex::new(Vec::new()));
        run_stdout_progress_ingress("exec-1", crate::effort::ENGINE_DEFAULT_DRIVER, stream.as_bytes(), &sink)
            .await
            .unwrap();

        assert_eq!(*sink.0.lock().unwrap(), vec![Some("/t/s.jsonl".to_owned()), None],);
    }

    /// An unrecognised slug must fail the run, not panic the engine — and must
    /// fail before any of the stream is consumed.
    #[tokio::test]
    async fn unknown_driver_slug_is_an_error_not_a_panic() {
        let sink = ActivitySink::new();
        // Use a slug that is not (and must not be) in the default registry.
        // `"codex"` is a real built-in driver; do not reuse it here.
        let err = run_stdout_progress_ingress("exec-1", "not-a-driver", CLAUDE_SHAPED_STDOUT.as_bytes(), &sink)
            .await
            .expect_err("unregistered slug must error");
        assert_eq!(err.0, "not-a-driver");
        assert!(sink.seen.lock().unwrap().is_empty());
    }

    /// A worker that dies before writing anything must end the ingress cleanly
    /// with an all-zero tally rather than hanging or erroring.
    #[tokio::test]
    async fn an_empty_stream_ends_cleanly() {
        let sink = ActivitySink::new();
        let stats = run_stdout_progress_ingress("exec-1", crate::effort::ENGINE_DEFAULT_DRIVER, &b""[..], &sink)
            .await
            .unwrap();

        assert_eq!(stats, ReaderStats::default());
        assert!(sink.seen.lock().unwrap().is_empty());
    }

    /// A stream of nothing but envelopes this driver cannot decode must still
    /// terminate cleanly, and must leave behind the counters that tell a
    /// driver/stream mismatch apart from a silent worker. This is the shape a
    /// real Codex stream has under `ClaudeDriver`: well-formed JSONL that the
    /// wrong normaliser rejects wholesale.
    #[tokio::test]
    async fn a_wholly_unrecognised_stream_is_visible_in_the_stats() {
        let stream = concat!(
            r#"{"type":"thread.started","thread_id":"019f974c-3d59-7533-b320-3963123c809b"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":25699}}"#,
            "\n",
        );
        let sink = ActivitySink::new();
        let stats =
            run_stdout_progress_ingress("exec-1", crate::effort::ENGINE_DEFAULT_DRIVER, stream.as_bytes(), &sink)
                .await
                .unwrap();

        assert_eq!(stats.lines_read, 3);
        assert_eq!(stats.events_emitted, 0);
        assert_eq!(stats.unrecognised_envelopes, 3);
        assert!(sink.seen.lock().unwrap().is_empty());
        assert_eq!(
            sink.registry.get(sink.slot_id).unwrap().activity,
            WorkerActivity::Spawning,
            "an undecodable stream must leave the activity machine untouched, not corrupt it",
        );
    }

    // ─── `_in` registry injection ───────────────────────────────────────────

    /// A minimal `AgentJsonlFile`-flavoured driver, registered only in this
    /// test, that decodes a Codex-shaped `{"type":"turn.completed"}` line
    /// into `WorkerEvent::Stop`. Every method beyond
    /// `normalize_progress_event`/`descriptor`/`capabilities` is
    /// unreachable from this ingress path and left `unimplemented!()`.
    struct MinimalStdoutDriver {
        descriptor: crate::driver::DriverDescriptor,
        /// When set, the driver hands out a [`FanOutSession`] so one line
        /// normalises to `[Notification, Stop]` — the multi-event record
        /// shape a real Codex `task_complete` has.
        fan_out: bool,
    }

    fn no_effort_value(_level: boss_protocol::EffortLevel) -> Option<&'static str> {
        None
    }
    fn only_model(_level: boss_protocol::EffortLevel) -> &'static str {
        "stub-model"
    }
    fn only_model_for_reasoning(_mode: boss_protocol::ReasoningMode) -> &'static str {
        "stub-model"
    }
    fn no_addendum(_level: boss_protocol::EffortLevel) -> Option<&'static str> {
        None
    }
    fn never_auto_permissions(_model: &str) -> bool {
        false
    }
    fn always_belongs(_model: &str) -> bool {
        true
    }

    /// One line in, `[Notification, Stop]` out — the shape
    /// `CodexRolloutProgressSession` produces for a `task_complete` record
    /// that also drains a queued notification.
    struct FanOutSession;

    impl crate::driver::ProgressSessionNormalizer for FanOutSession {
        fn normalize_progress_event(
            &mut self,
            _raw: &serde_json::Value,
        ) -> Result<boss_protocol::WorkerEvent, boss_protocol::NormalizeError> {
            unreachable!("the batch form below is what the reader calls for a session driver")
        }

        fn normalize_progress_events(
            &mut self,
            raw: &serde_json::Value,
        ) -> Result<Vec<boss_protocol::WorkerEvent>, boss_protocol::NormalizeError> {
            match raw.get("type").and_then(serde_json::Value::as_str) {
                Some("turn.completed") => Ok(vec![
                    boss_protocol::WorkerEvent::Notification {
                        session_id: "stub-session".to_owned(),
                        message: "drained".to_owned(),
                    },
                    boss_protocol::WorkerEvent::Stop {
                        session_id: "stub-session".to_owned(),
                        stop_hook_active: false,
                        stop_reason: boss_protocol::StopReason::Completed,
                    },
                ]),
                other => Err(boss_protocol::NormalizeError::UnknownEvent(format!("{other:?}"))),
            }
        }

        fn transcript_path_for_session(&mut self, _raw: &serde_json::Value) -> Option<String> {
            None
        }

        fn resume_state(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"stub": true}))
        }
    }

    impl MinimalStdoutDriver {
        fn arc() -> std::sync::Arc<dyn crate::driver::AgentDriver> {
            Self::arc_with_fan_out(false)
        }

        fn arc_with_fan_out(fan_out: bool) -> std::sync::Arc<dyn crate::driver::AgentDriver> {
            std::sync::Arc::new(Self {
                fan_out,
                descriptor: crate::driver::DriverDescriptor {
                    name: "stub-stdout-driver",
                    harness: "stub-stdout-driver",
                    label: "Stub stdout-JSONL driver",
                    binary: "stub",
                    config_dir: ".stub",
                    agent_rules_filename: "AGENTS.md",
                    initial_prompt_filename: "initial-prompt.txt",
                    model_menu: crate::driver::ModelMenu {
                        resolve_model_effort: None,
                        work_type_policy: None,
                        engine_default: "stub-model",
                        effort_value_for_level: no_effort_value,
                        default_model_for_level: only_model,
                        model_for_reasoning: only_model_for_reasoning,
                        review_model_for_tier: |_| "stub-model",
                        design_investigation_model: None,
                        investigation_routing: None,
                        prompt_addendum_for_level: no_addendum,
                        model_requires_auto_permissions: never_auto_permissions,
                        model_belongs_to_driver: always_belongs,
                    },
                },
            })
        }
    }

    #[async_trait::async_trait]
    impl crate::driver::AgentDriver for MinimalStdoutDriver {
        fn descriptor(&self) -> &crate::driver::DriverDescriptor {
            &self.descriptor
        }
        fn capabilities(&self) -> crate::driver::CapabilitySet {
            crate::driver::CapabilitySet::new([
                crate::driver::Capability::Spawn,
                crate::driver::Capability::TurnBoundary,
            ])
        }
        fn spawn_invocation(&self, _: crate::driver::SpawnRequest<'_>) -> crate::driver::SpawnPlan {
            unimplemented!()
        }
        async fn provision_workspace(
            &self,
            _: &std::path::Path,
            _: &str,
            _: &str,
        ) -> anyhow::Result<Option<crate::driver::DriverRuntimeState>> {
            unimplemented!()
        }
        async fn teardown_workspace(
            &self,
            _: Option<&std::path::Path>,
            _: &str,
            _: Option<&crate::driver::DriverRuntimeState>,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn write_permission_config(
            &self,
            _: &crate::driver::PermissionInput,
            _: &std::path::Path,
        ) -> anyhow::Result<crate::driver::PermissionArtifacts> {
            unimplemented!()
        }
        fn progress_fidelity(&self) -> crate::driver::ProgressFidelity {
            unimplemented!()
        }
        fn progress_ingress_kind(&self) -> boss_engine_driver::ProgressIngressKind {
            boss_engine_driver::ProgressIngressKind::AgentJsonlFile
        }
        fn progress_observation_wiring(
            &self,
            _: &crate::driver::ProgressObservationConfig,
        ) -> crate::driver::ProgressIngress {
            unimplemented!()
        }
        fn normalize_progress_event(
            &self,
            raw: &serde_json::Value,
        ) -> Result<boss_protocol::WorkerEvent, boss_protocol::NormalizeError> {
            match raw.get("type").and_then(serde_json::Value::as_str) {
                Some("turn.completed") => Ok(boss_protocol::WorkerEvent::Stop {
                    session_id: "stub-session".to_owned(),
                    stop_hook_active: false,
                    stop_reason: boss_protocol::StopReason::Completed,
                }),
                other => Err(boss_protocol::NormalizeError::UnknownEvent(format!("{other:?}"))),
            }
        }
        fn progress_session(
            &self,
            _: &crate::driver::ProgressSessionConfig,
        ) -> Option<Box<dyn crate::driver::ProgressSessionNormalizer>> {
            self.fan_out
                .then(|| Box::new(FanOutSession) as Box<dyn crate::driver::ProgressSessionNormalizer>)
        }
        fn turn_boundary(&self, event: &boss_protocol::WorkerEvent) -> Option<crate::driver::TurnEnd> {
            match event {
                boss_protocol::WorkerEvent::Stop {
                    session_id,
                    stop_hook_active,
                    stop_reason,
                    ..
                } => Some(crate::driver::TurnEnd {
                    session_id: session_id.clone(),
                    continuation: *stop_hook_active,
                    reason: *stop_reason,
                }),
                _ => None,
            }
        }
        fn tool_use_interception_wiring(
            &self,
            _: &crate::driver::ToolUseInterceptionConfig,
        ) -> crate::driver::ToolUseInterceptionWiring {
            unimplemented!()
        }
        fn agent_rules_preamble(&self, _checkleft_pinned: bool) -> String {
            unimplemented!()
        }
        fn transcript_path_for_session(&self, _: &serde_json::Value) -> Option<String> {
            None
        }
        fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
            raw
        }
        fn extract_error_from_transcript(&self, _: &[serde_json::Value]) -> Option<String> {
            None
        }
        fn classify_error(&self, _: &str) -> crate::driver::WorkerErrorClass {
            unimplemented!()
        }
        fn structured_output_fallback(
            &self,
            _: boss_engine_structured_output::StructuredOutputKind,
            _: &str,
        ) -> Vec<boss_engine_structured_output::fallback::FallbackCandidate> {
            Vec::new()
        }
    }

    /// The `_in` entry point can drive an `AgentJsonlFile`-shaped driver
    /// end to end through the fan-out — not just `ClaudeDriver`, the only
    /// driver the default registry has today. Proves the registry is
    /// actually a caller-supplied dependency rather than a fixed constant
    /// baked into the function body.
    #[tokio::test]
    async fn injected_registry_drives_a_non_default_driver() {
        let registry = crate::driver::DriverRegistry::default().with_driver("stub-stdout", MinimalStdoutDriver::arc());
        let sink = ActivitySink::new();

        let stream = concat!(r#"{"type":"turn.started"}"#, "\n", r#"{"type":"turn.completed"}"#, "\n",);
        let stats = run_stdout_progress_ingress_in(&registry, "exec-1", "stub-stdout", stream.as_bytes(), &sink)
            .await
            .expect("stub-stdout is registered on this caller-supplied registry");

        assert_eq!(stats.events_emitted, 1);
        assert_eq!(stats.unrecognised_envelopes, 1);
        assert_eq!(*sink.seen.lock().unwrap(), vec![WorkerActivity::WaitingForInput]);
    }

    // ─── checkpoint ordering ────────────────────────────────────────────────

    /// Interleaved log of dispatches and checkpoints, so a test can assert on
    /// their *order* rather than on each in isolation — the ordering is the
    /// whole guarantee here.
    #[derive(Default)]
    struct OrderLog(Mutex<Vec<String>>);

    struct LoggingSink(Arc<OrderLog>);

    #[async_trait::async_trait]
    impl WorkerEventSink for LoggingSink {
        async fn dispatch_worker_event(&self, incoming: IncomingHookEvent) {
            let label = match incoming.event {
                boss_protocol::WorkerEvent::Notification { .. } => "notification",
                boss_protocol::WorkerEvent::Stop { .. } => "stop",
                ref other => panic!("unexpected event {other:?}"),
            };
            self.0.0.lock().unwrap().push(format!("dispatch:{label}"));
        }
    }

    struct LoggingCheckpoint(Arc<OrderLog>);

    impl ProgressCheckpointSink for LoggingCheckpoint {
        fn record_progress_checkpoint(&self, consumed_bytes: u64, session_state: Option<serde_json::Value>) {
            assert!(
                session_state.is_some(),
                "the session state belongs to the same observation as the offset",
            );
            self.0.0.lock().unwrap().push(format!("checkpoint:{consumed_bytes}"));
        }
    }

    /// **The multi-event record invariant.** `consumed_bytes` advances a whole
    /// line at a time, but one record can normalise to several events — the
    /// `[Notification, Stop]` shape a Codex `task_complete` has when it also
    /// drains a queued notification. Checkpointing on the *first* of those
    /// would persist the end of the line while the `Stop` is still queued: an
    /// engine that died in that window would resume past the whole record and
    /// the turn boundary would never be emitted, which is precisely the
    /// failure a resumable ingress exists to prevent.
    #[tokio::test]
    async fn a_multi_event_record_checkpoints_only_after_its_last_envelope() {
        let line = concat!(r#"{"type":"turn.completed"}"#, "\n");
        let stream = format!("{line}{line}");
        let log = Arc::new(OrderLog::default());
        let sink = LoggingSink(log.clone());
        let checkpoint = LoggingCheckpoint(log.clone());

        run_jsonl_progress_ingress_checkpointed(
            "exec-1",
            "stub-multi",
            MinimalStdoutDriver::arc_with_fan_out(true),
            stream.as_bytes(),
            &sink,
            crate::driver::ProgressSessionConfig {
                run_id: Some("exec-1".to_owned()),
                ..crate::driver::ProgressSessionConfig::default()
            },
            Some(&checkpoint),
        )
        .await;

        let first_line = line.len() as u64;
        assert_eq!(
            *log.0.lock().unwrap(),
            vec![
                "dispatch:notification".to_owned(),
                "dispatch:stop".to_owned(),
                format!("checkpoint:{first_line}"),
                "dispatch:notification".to_owned(),
                "dispatch:stop".to_owned(),
                format!("checkpoint:{}", first_line * 2),
            ],
            "no checkpoint may be written between the two envelopes of one record",
        );
    }

    /// The default entry point must still refuse a slug that only exists on
    /// a caller-supplied registry — proves `run_stdout_progress_ingress`
    /// really does resolve against `DriverRegistry::default()` and not
    /// against whatever the last test happened to construct.
    #[tokio::test]
    async fn default_entry_point_does_not_see_a_registry_only_driver() {
        let sink = ActivitySink::new();
        let err = run_stdout_progress_ingress("exec-1", "stub-stdout", &b""[..], &sink)
            .await
            .expect_err("stub-stdout is not in DriverRegistry::default()");
        assert_eq!(err.0, "stub-stdout");
    }
}
