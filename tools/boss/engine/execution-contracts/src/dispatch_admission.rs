//! Dispatch pause, admission, and hold contracts, plus persisted pause metadata keys.

use boss_protocol::DispatchPauseScope;

/// Who paused dispatch. Governs how the pause ends (the breaker auto-recovers;
/// an operator pause is manual-resume-only) and which overrides apply. What the
/// pause *holds* is the separate [`DispatchPauseScope`] — see
/// [`DispatchPause::reviews_held`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchPauseOrigin {
    /// An operator toggled `bossctl dispatch pause` / the app's pause
    /// switch. By default ([`DispatchPauseScope::NewWork`]) a review is the
    /// lifecycle of a change already in flight, not new work, so reviews keep
    /// dispatching through an operator pause; the operator may instead choose
    /// [`DispatchPauseScope::AllSpawns`]. Manual-resume-only either way.
    Operator,
    /// The spawn-capability circuit breaker tripped (see
    /// `boss_engine::spawn_health`) because the app's worker-pane spawn path
    /// itself is broken. Exempting reviews here would just burn spawn
    /// attempts against the same dead path, so reviews are held like
    /// everything else.
    Breaker,
}

impl DispatchPauseOrigin {
    /// Stable string persisted to `state.db` under
    /// [`METADATA_KEY_DISPATCH_PAUSE_ORIGIN`].
    pub fn as_metadata_str(self) -> &'static str {
        match self {
            DispatchPauseOrigin::Operator => boss_engine_storage_values::dispatch_pause::PERSISTED_ORIGIN_OPERATOR,
            DispatchPauseOrigin::Breaker => "breaker",
        }
    }

    /// The scope an origin pauses with when nothing chose one: the long-standing
    /// behaviour — an operator pause exempts reviews, a breaker pause holds
    /// everything.
    pub fn default_scope(self) -> DispatchPauseScope {
        boss_engine_storage_values::dispatch_pause::default_scope_for_persisted_origin(Some(self.as_metadata_str()))
    }

    /// Parse the persisted metadata value. Anything unrecognized (including
    /// absent, e.g. a pause persisted before this field existed) defaults to
    /// `Breaker` — the conservative choice that does NOT exempt reviews,
    /// since restoring an unknown pause as review-exempt could resume
    /// burning spawn attempts against a still-broken spawn path.
    pub fn from_metadata_str(value: Option<&str>) -> Self {
        if boss_engine_storage_values::dispatch_pause::persisted_origin_is_operator(value) {
            DispatchPauseOrigin::Operator
        } else {
            DispatchPauseOrigin::Breaker
        }
    }
}

/// A live dispatch pause: the whole of it, as one value.
///
/// Held behind a single lock inside `ExecutionCoordinator` and read as a
/// unit, so "is dispatch paused" and "what does this pause hold" can never be
/// answered from different instants. Resuming clears the episode whole, so no
/// field can survive a resume and describe a pause that no longer exists.
///
/// *Who* paused ([`Self::origin`]) and *what is held* ([`Self::scope`]) are
/// separate fields on purpose: an operator can hold every spawn without
/// pretending to be the circuit breaker, and the breaker's pause stays
/// distinguishable from an operator's in every audit surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPause {
    /// Who paused. Governs auto-recovery and the per-request override, not
    /// the scope: see [`DispatchPauseOrigin`].
    pub origin: DispatchPauseOrigin,
    /// What is held, which determines [`Self::reviews_held`].
    pub scope: DispatchPauseScope,
    /// Epoch seconds at which this pause episode began.
    pub since_epoch_s: u64,
    /// Why. Non-empty by construction ([`boss_protocol::PauseReason`]):
    /// dispatch must never be found paused with no record of who paused it
    /// or why.
    pub reason: String,
}

impl DispatchPause {
    /// Whether this pause holds review-pool executions (`pr_review` and
    /// review guide) too.
    ///
    /// The default operator pause does not: a review is the lifecycle of a
    /// change already in flight, not new work, so reviews keep draining
    /// while the operator holds new work back. An [`DispatchPauseScope::AllSpawns`]
    /// pause does — whether the operator chose it or the breaker did, because
    /// what both mean is that the worker-spawn path is suspect and dispatching
    /// a review would just burn another attempt against it.
    pub fn reviews_held(&self) -> bool {
        self.scope.holds_reviews()
    }

    /// Whether the per-request pause override
    /// ([`DispatchAdmission::PauseBypassOverride`], `bossctl work start
    /// --force`) may admit a row through this pause: only an operator pause
    /// that keeps the default scope. A breaker pause says the spawn path is
    /// unhealthy; an operator [`DispatchPauseScope::AllSpawns`] pause says
    /// the same in the operator's own words — neither is overridable per
    /// request. (`bossctl agents launch`, [`DispatchAdmission::OperatorForced`],
    /// remains the explicit manual escape hatch for both.)
    pub fn accepts_pause_bypass(&self) -> bool {
        self.origin == DispatchPauseOrigin::Operator && !self.reviews_held()
    }

    /// One-line scope description, phrased for an operator. Kept next to
    /// [`Self::reviews_held`] so the words and the behaviour cannot drift:
    /// anything that renders a pause's scope for a human renders this.
    pub fn scope_description(&self) -> &'static str {
        match (self.origin, self.scope) {
            (_, DispatchPauseScope::NewWork) => {
                "new work is held; PR reviews and review guides are exempt and keep dispatching (a \
                 review is the lifecycle of a change already in flight)"
            }
            (DispatchPauseOrigin::Operator, DispatchPauseScope::AllSpawns) => {
                "every spawn is held except explicit `bossctl agents launch` overrides, PR reviews and review guides included — the operator chose \
                 the all-spawns scope because the spawn path itself is suspect; no recovery probe \
                 is admitted"
            }
            (DispatchPauseOrigin::Breaker, DispatchPauseScope::AllSpawns) => {
                "every pool is held, PR reviews included — the breaker tripped on the worker-spawn \
                 path itself, which reviews depend on too"
            }
        }
    }
}

/// Why a dispatch is being admitted. Every path that can reach a worker
/// spawn names one, and `ExecutionCoordinator::dispatch_hold_for` decides
/// from it — so a pause check cannot be forgotten by the next dispatch entry
/// point somebody adds. The gate lives at
/// `ExecutionCoordinator::schedule_execution`, the single chokepoint every
/// spawn passes through, rather than at each caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchAdmission {
    /// The ordinary path: this row came off the ready queue via
    /// `drain_ready_queue`. Fully subject to the pause.
    Queued,
    /// A human explicitly skipped the queue: `bossctl agents launch`, i.e.
    /// `RequestExecutionInput.force`. An operator naming one specific
    /// execution by hand overrides their own pause — including a breaker
    /// pause, which they may well be probing deliberately. Long-standing
    /// behaviour, preserved deliberately, and declared in
    /// `bossctl dispatch state` rather than left implicit.
    ///
    /// Not to be confused with the narrower per-request pause override
    /// designed in
    /// `tools/boss/docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`
    /// (`bossctl work start --force`), which deliberately does NOT apply to
    /// a breaker pause and does not grow the pool. That override has its own
    /// variant — see [`Self::PauseBypassOverride`] — rather than reusing this
    /// one, so the two cannot be conflated on rebase.
    OperatorForced,
    /// The spawn-capability breaker's half-open recovery canary (see
    /// `boss_engine::spawn_health::maybe_admit_recovery_probe`). Admitted only
    /// under a Breaker-origin pause, one at a time, on an exponential
    /// backoff, and never for a `pr_review` row — see
    /// `ExecutionCoordinator::dispatch_hold_for`.
    BreakerRecoveryProbe,
    /// The narrower per-request pause override
    /// (`RequestExecutionInput::bypass_dispatch_pause`, driven by
    /// `bossctl work start --force`; see
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`).
    /// `ExecutionCoordinator::dispatch_with_pause_bypass` has already
    /// confirmed the pause is operator-originated and consumed this
    /// execution's marker in `dispatch_pause_bypass_execution_ids` before
    /// `drain_ready_queue` ever reaches `schedule_execution` with this
    /// admission — so, unlike [`Self::OperatorForced`], it is admitted only
    /// when [`DispatchPauseOrigin::Operator`] still holds; a breaker pause
    /// refuses it exactly as it would an ordinary [`Self::Queued`] row.
    PauseBypassOverride,
    /// A board launch confirmed for exactly this operator-pause episode.
    BoardPauseOverride { since_epoch_s: u64 },
    /// The row's work item is at the human-only `critical` priority
    /// (`work/critical_priority.rs`). `drain_ready_queue` keyed the row
    /// off `WorkDb::list_critical_ready_execution_ids` and skipped both
    /// the operator-pause gate and the interactive concurrency cap for
    /// it; at the chokepoint it is admitted under an operator pause and —
    /// like [`Self::PauseBypassOverride`] — still held by a breaker pause,
    /// since a broken spawn path cannot run urgent work either. Durable
    /// (it is a property of the row, not a one-shot marker), so a
    /// critical row that misses a slot this pass is admitted again next
    /// pass without any re-arming.
    Critical,
}

impl DispatchAdmission {
    /// Stable string for dispatch-event `details`.
    pub fn as_str(self) -> &'static str {
        match self {
            DispatchAdmission::Queued => "queued",
            DispatchAdmission::OperatorForced => "operator_forced",
            DispatchAdmission::BreakerRecoveryProbe => "breaker_recovery_probe",
            DispatchAdmission::BoardPauseOverride { .. } => "board_pause_override",
            DispatchAdmission::PauseBypassOverride => "pause_bypass_override",
            DispatchAdmission::Critical => "critical",
        }
    }
}

/// A refusal from `ExecutionCoordinator::dispatch_hold_for`: this
/// execution may not spawn right now, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchHold {
    /// The pause doing the holding.
    pub pause: DispatchPause,
    /// The admission that was refused.
    pub admission: DispatchAdmission,
    /// Whether the held row targets the review pool — the discriminator for
    /// both the operator review exemption and the canary's review
    /// ineligibility, so a reader never has to re-derive it.
    pub targets_review_pool: bool,
    /// Operator-facing explanation, already naming the pause reason.
    pub detail: String,
}

impl std::fmt::Display for DispatchHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// Metadata key for the global dispatch-pause flag. `"1"` = paused, `"0"` or
/// absent = running. Persisted at every toggle so the pause survives an engine
/// restart. `pub` so the spawn-capability circuit breaker
/// (`boss_engine::spawn_health`) can persist the auto-pause it applies through the
/// same key the human toggle (`handle_set_dispatch_paused`) uses.
pub use boss_engine_storage_values::dispatch_pause::METADATA_KEY_DISPATCH_PAUSED;
/// Metadata key storing the epoch-seconds timestamp at which dispatch was last
/// paused. Zero (or absent) means not paused.
pub const METADATA_KEY_DISPATCH_PAUSED_SINCE: &str = "dispatch_paused_since_epoch_s";
/// Metadata key storing the origin of the current pause — one of
/// [`DispatchPauseOrigin::as_metadata_str`]'s values.
/// Determines whether the pause exempts `pr_review` executions on restore;
/// absent (a pause persisted before this key existed) defaults to the
/// non-exempt `breaker` origin — see
/// [`DispatchPauseOrigin::from_metadata_str`].
pub use boss_engine_storage_values::dispatch_pause::METADATA_KEY_DISPATCH_PAUSE_ORIGIN;
/// Metadata key storing the scope of the current pause — one of
/// [`boss_protocol::DispatchPauseScope::as_str`]'s values — so a restart
/// restores what the pause *held*, not just who paused. Absent (a
/// pause persisted before this key existed) restores as the origin's default
/// scope; an unrecognised value restores as the stricter `all_spawns` — see
/// `load_dispatch_pause_scope`. `pub` for the same reason as the
/// origin key: the spawn-capability breaker persists its pause through it.
pub use boss_engine_storage_values::dispatch_pause::METADATA_KEY_DISPATCH_PAUSE_SCOPE;
/// Metadata key storing why dispatch is currently paused. Absent (or
/// empty) while running; always set alongside [`METADATA_KEY_DISPATCH_PAUSED`]
/// `"1"` and cleared alongside it going back to `"0"` — see
/// `boss_engine::coordinator::ExecutionCoordinator::pause_dispatch` /
/// `resume_dispatch`. `pub` for the same reason as
/// `METADATA_KEY_DISPATCH_PAUSED`: the spawn-capability breaker persists
/// its own reason through this key.
pub const METADATA_KEY_DISPATCH_PAUSE_REASON: &str = "dispatch_paused_reason";
