//! Driver-start verification: recording the first driver-originated signal
//! for a run, buffering hooks that race registration, and reporting spawns
//! that never produced one.

use boss_protocol::WorkerActivity;

use super::{LiveWorkerStateRegistry, PendingHooks};

/// Whether the engine created this slot's current registration.
///
/// Driver-start verification asks whether the current registration ever
/// produced a driver signal. A re-adoption registers a worker that was
/// already running before this engine process began tracking it, so
/// `spawned_at` is the moment the engine noticed, not the moment anything
/// exec'd — a fresh grace window, not an exemption from the timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverStartExpectation {
    /// The engine launched a driver for this registration and is owed
    /// proof it came up. The normal spawn path.
    EngineSpawned,
    /// The registration re-adopted an already-running worker. The
    /// driver-start timeout still applies after a fresh grace window from
    /// this registration; a shell-only re-adoption with no driver signal
    /// must time out. What this mark changes is the pid-less tmux-invariant
    /// diagnostic (a missing pane pid is legal for a worker this engine
    /// process did not launch) and that grace window's start. Driver-start
    /// verification still requires a driver-originated signal; a live login
    /// shell alone is not proof that the driver ever ran.
    Readopted,
}

/// What Boss knows about a re-adopted worker at the moment it re-registers
/// the slot. Passed to [`LiveWorkerStateRegistry::register_readoption`].
///
/// The two triggers differ in kind, and collapsing them would either
/// discard real proof or manufacture it:
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadoptionEvidence {
    /// A worker hook arrived for a run the engine had already
    /// terminalized. That is driver-originated proof of exactly the sort
    /// [`LiveWorkerStateRegistry::record_driver_signal`] exists to record,
    /// so re-adoption records it rather than throwing it away.
    DriverHook,
    /// Only a recorded shell pid was observed alive (`crate::durable_liveness`
    /// probing the tmux `#{pane_pid}` the engine recorded at session creation). That is evidence
    /// about the *shell*, never about the driver — the exact conflation
    /// `driver_signal_at` exists to prevent — so nothing is recorded as
    /// driver proof.
    LiveShellPid,
}

/// Which driver-originated signal proved the driver is running. Recorded
/// for the log line and the reap's dispatch event; both variants are
/// equally authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverSignalKind {
    /// A worker hook event arrived over the events socket.
    HookEvent,
    /// A `transcript_path` was resolved for the run. Proof the driver
    /// created its transcript, even if the hook's slot fan-out was
    /// dropped (a hook can race `register_run_slot`).
    TranscriptPath,
    /// A transcript for the run was found on disk by the reaper's own
    /// liveness probe ([`crate::transcript_liveness`]) — a rollout newer
    /// than the pre-spawn baseline under the run's progress-ingress root
    /// that discovery's own correlation rules would also attach, or the
    /// recorded transcript path itself. Only the driver writes either, so
    /// this is driver-start proof even when no ingress ever delivered an
    /// event for the run (2026-09-13: four live Codex workers reaped
    /// because discovery never attached rollouts that existed).
    CorrelatedTranscript,
    /// Same proof as [`Self::CorrelatedTranscript`] — a rollout the
    /// liveness probe found on disk — but one discovery's own correlation
    /// rules would NOT attach to the run (a `cwd` mismatch, an oversized
    /// `session_meta`, etc.). Still driver-originated evidence the driver
    /// ran, but distinguished from a clean attachment: an operator reading
    /// this signal kind knows discovery has an unrelated bug worth fixing,
    /// where `CorrelatedTranscript` implies discovery would have worked.
    CorrelatedTranscriptUnattachable,
}

impl DriverSignalKind {
    /// Stable, greppable label for logs and dispatch-event details.
    pub fn as_str(self) -> &'static str {
        match self {
            DriverSignalKind::HookEvent => "hook_event",
            DriverSignalKind::TranscriptPath => "transcript_path",
            DriverSignalKind::CorrelatedTranscript => "correlated_transcript",
            DriverSignalKind::CorrelatedTranscriptUnattachable => "correlated_transcript_unattachable",
        }
    }
}

/// A slot whose spawn has gone [`crate::DRIVER_START_GRACE_SECS`] without any
/// driver-originated signal — i.e. Boss has no evidence the driver
/// binary ever executed. Returned by
/// [`LiveWorkerStateRegistry::unverified_driver_starts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedDriverStart {
    pub slot_id: u8,
    pub run_id: String,
    /// The tmux `#{pane_pid}` the engine read at session creation, if any. Carried purely so the
    /// reap can name it in the log and the attention item — it is
    /// explicitly NOT part of the decision.
    pub shell_pid: i32,
    /// How long the slot has gone without a driver signal, in seconds.
    pub silent_secs: i64,
    /// Activity the slot is advertising. Recorded for diagnosis: the
    /// 2026-07-30 grok occurrence sat at `Spawning`, while a
    /// capability-declaring driver's identical failure would have been
    /// promoted to `WaitingForInput` by `mark_stalled_spawns` first.
    pub activity: WorkerActivity,
}

impl LiveWorkerStateRegistry {
    /// Record that a **driver-originated** signal arrived for `run_id` —
    /// positive proof the driver binary is running.
    ///
    /// This is the writer of `driver_signal_at` for a live-observed
    /// signal — [`LiveWorkerStateRegistry::seed_semantic_progress`] is the
    /// only other writer, and it only restores a value this method (or a
    /// prior engine process's call to it) already established, so this
    /// remains the sole source of a *new* "has this driver started?"
    /// answer. It is deliberately keyed by `run_id` rather than slot: the hook ingress
    /// resolves `transcript_path` *before* it looks up the slot mapping
    /// (`worker_events.rs`), and that lookup can legitimately miss for a
    /// hook racing `register_run_slot`. Keying on the run means the
    /// proof lands whenever the live-state registry knows the run, not
    /// only when the slot fan-out survives.
    ///
    /// Idempotent and monotonic: the FIRST signal wins and later ones do
    /// not move the timestamp. The question this answers is "did the
    /// driver ever start?", not "when was it last alive" — that is
    /// `last_event_at`'s job, and conflating the two is what let a
    /// synthesized timestamp masquerade as driver evidence.
    ///
    /// Returns the slot id when a live entry matched, `None` otherwise
    /// (a hook for a released or unknown run — a benign no-op).
    pub fn record_driver_signal(&self, run_id: &str, kind: DriverSignalKind) -> Option<u8> {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(entry) = guard.values_mut().find(|entry| entry.state.run_id == run_id) else {
            // No entry yet: buffer the proof if registration is pending for
            // this run (see `arm_pending_hooks`), else a benign no-op.
            // `guard` stays held so registration cannot interleave.
            if let Some(pending) = self
                .pending_hooks
                .lock()
                .expect("pending hooks mutex poisoned")
                .get_mut(run_id)
            {
                pending
                    .driver_signal_at
                    .get_or_insert_with(boss_engine_utils::epoch_time::now_epoch_secs);
            }
            return None;
        };
        let slot_id = entry.state.slot_id;
        if entry.meta.reap_committed {
            // The never-started reap already committed under this same
            // mutex; accepting the signal now would record proof for a
            // worker the sweep is about to orphan.
            return None;
        }
        if entry.meta.driver_signal_at.is_some() {
            // Already proven; keep the first timestamp.
            return Some(slot_id);
        }
        entry.meta.driver_signal_at = Some(boss_engine_utils::epoch_time::now_epoch_secs());
        drop(guard);
        tracing::info!(
            slot_id,
            run_id,
            signal = kind.as_str(),
            "driver-start verified: first driver-originated signal received for this run",
        );
        Some(slot_id)
    }

    /// Arm hook buffering for `run_id` before its CLI is launched, discarding
    /// any evidence buffered for an earlier attempt of the same run so a
    /// retry cannot inherit it. Hooks that arrive before the slot is
    /// registered are held and moved into the slot by registration; see
    /// [`Self::disarm_pending_hooks`] for the failure path.
    pub fn arm_pending_hooks(&self, run_id: &str) {
        self.pending_hooks
            .lock()
            .expect("pending hooks mutex poisoned")
            .insert(run_id.to_owned(), PendingHooks::default());
    }

    /// Drop buffered pre-registration evidence for `run_id` (the launch
    /// failed before registration, so nothing will ever drain it).
    pub fn disarm_pending_hooks(&self, run_id: &str) {
        self.pending_hooks
            .lock()
            .expect("pending hooks mutex poisoned")
            .remove(run_id);
    }

    /// Record the event kind of the first driver hook seen for `run_id`.
    ///
    /// Diagnostic-only and first-write-wins; the value is reset when the slot
    /// is re-registered and is independent of `driver_signal_at` and reap
    /// fencing. Buffers into the pending slot when registration has not
    /// happened yet (see [`Self::arm_pending_hooks`]).
    pub fn record_hook_event_kind(&self, run_id: &str, kind: &str) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.values_mut().find(|entry| entry.state.run_id == run_id) {
            if entry.meta.first_hook_event.is_none() {
                entry.meta.first_hook_event = Some(kind.to_owned());
                tracing::info!(run_id, first_hook_event = kind, "first driver hook received");
            }
        } else if let Some(pending) = self
            .pending_hooks
            .lock()
            .expect("pending hooks mutex poisoned")
            .get_mut(run_id)
        {
            pending.first_hook_event.get_or_insert_with(|| kind.to_owned());
        }
    }

    /// The first hook event kind recorded for `run_id`'s live slot, if any.
    /// Diagnostic-only: see [`Self::record_hook_event_kind`].
    pub fn first_hook_event_for_run(&self, run_id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .values()
            .find(|entry| entry.state.run_id == run_id)
            .and_then(|entry| entry.meta.first_hook_event.clone())
    }

    /// Whether a driver-originated signal has been recorded for `slot_id`.
    pub fn driver_signal_at(&self, slot_id: u8) -> Option<i64> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id).and_then(|entry| entry.meta.driver_signal_at)
    }

    /// Whether any live slot for `run_id` has recorded a driver-originated
    /// signal. Spawn-time confirmation keys on the run rather than the slot
    /// so a hook that won the race against slot fan-out still counts.
    pub fn has_driver_signal_for_run(&self, run_id: &str) -> bool {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .any(|entry| entry.state.run_id == run_id && entry.meta.driver_signal_at.is_some())
    }

    /// Record one `LivenessUndeterminable` reap outcome for `run_id`'s live
    /// slot, so [`crate::spawn_ack_sweep::reap_never_started_spawn`] can
    /// escalate a permanently-unreadable liveness answer instead of holding
    /// it forever behind a log line.
    ///
    /// Returns `Some(true)` the first time the consecutive count reaches
    /// `threshold` — the caller should raise exactly one attention item —
    /// `Some(false)` on every other call (including after the item has
    /// already been raised, so it is never raised twice for the same
    /// registration), and `None` when no live slot matches `run_id` (already
    /// released — a benign no-op).
    pub fn record_liveness_undeterminable(&self, run_id: &str, threshold: u32) -> Option<bool> {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let entry = guard.values_mut().find(|entry| entry.state.run_id == run_id)?;
        entry.meta.undeterminable_liveness_passes = entry.meta.undeterminable_liveness_passes.saturating_add(1);
        let should_raise =
            entry.meta.undeterminable_liveness_passes == threshold && !entry.meta.undeterminable_attention_raised;
        if should_raise {
            entry.meta.undeterminable_attention_raised = true;
        }
        Some(should_raise)
    }

    /// Whether `slot_id`'s current registration is owed driver-start proof
    /// for a pane this engine spawned (`EngineSpawned`) or was re-adopted
    /// (`Readopted`) — see [`DriverStartExpectation`]. Driver-start
    /// verification itself applies to both cases; this only distinguishes
    /// which timeout question is in play. `None` for a slot with no live
    /// entry.
    pub fn driver_start_expectation(&self, slot_id: u8) -> Option<DriverStartExpectation> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id).map(|entry| entry.meta.driver_start_expectation)
    }

    /// Every live slot that has gone `threshold_secs` past its spawn
    /// **without any driver-originated signal** — Boss has no evidence
    /// the driver binary ever executed.
    ///
    /// ## What this deliberately does NOT look at
    ///
    /// - **`shell_pid`.** A positive pid is the login shell hosting the
    ///   pane, not the driver. `crate::spawn_ack_sweep`'s old
    ///   `shell_pid > 0` skip and `mark_stalled_spawns`'s inverse
    ///   `shell_pid <= 0` skip between them left a slot with a live
    ///   shell and no driver owned by neither.
    /// - **`activity`.** Restricting to `Spawning` would re-open the
    ///   same hole from the other side: `mark_stalled_spawns` promotes a
    ///   capability-declaring driver's identical failure to
    ///   `WaitingForInput`, which would then escape this check.
    /// - **`awaiting_input_capable`.** The capability gates whether Boss
    ///   may *interpret* a `Notification` as "awaiting a human". It has
    ///   nothing to say about whether a process exists, so it must not
    ///   gate driver-start verification — that exemption is exactly why
    ///   grok's occurrence went undetected.
    /// - **`last_event_at`.** Written by `mark_stalled_spawns` and
    ///   `mark_errored` from engine-side inference. Only
    ///   `driver_signal_at` is unforgeable.
    ///
    /// The result is that this check fires for every driver, with any
    /// capability set, in any activity, with or without a reported pid.
    ///
    /// ## Re-adoption preserves proof, not an exemption
    ///
    /// A re-adopted slot remains subject to this check. Its registration
    /// timestamp starts a fresh grace window, during which durable semantic
    /// progress is restored if the driver had signalled before an engine
    /// restart. That checkpoint restores `driver_signal_at`, so a genuine
    /// long-running worker remains protected. A re-adoption supported only
    /// by a live login shell has no such proof and must time out: shell
    /// liveness says nothing about whether the driver ever executed.
    ///
    /// A slot whose `spawned_at` is in the future is skipped as too
    /// recent, the same as any other in-window spawn.
    pub fn unverified_driver_starts(&self, now_epoch_secs: i64, threshold_secs: i64) -> Vec<UnverifiedDriverStart> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let cutoff = now_epoch_secs.saturating_sub(threshold_secs);
        let mut out = Vec::new();
        for (slot_id, entry) in guard.iter() {
            if entry.meta.driver_signal_at.is_some() {
                continue;
            }
            if entry.meta.spawned_at > cutoff {
                continue;
            }
            out.push(UnverifiedDriverStart {
                slot_id: *slot_id,
                run_id: entry.state.run_id.clone(),
                shell_pid: entry.state.shell_pid,
                silent_secs: now_epoch_secs.saturating_sub(entry.meta.spawned_at),
                activity: entry.state.activity,
            });
        }
        out.sort_by_key(|c| c.slot_id);
        out
    }
}
