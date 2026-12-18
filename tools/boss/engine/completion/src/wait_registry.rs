//! Worker-declared, time-bounded wait that holds auto-nudge asks.
//!
//! Companion to [`crate::hold_registry`]: that flag is an operator exemption
//! from idle-park *and* stale-worker reap. This registry is the worker's own
//! "I am deliberately waiting" signal, submitted through `boss propose wait`.
//! It suppresses the produce-a-PR nudge, run-done declaration asks and their
//! strikes, and the nudge circuit breaker.
//! An accepted declaration survives resumed turns until its bounded deadline.
//! Status replies and job checks do not prove the background job finished.
//! The 2-hour stale-worker reap, pane-death / dead-pid reconcile, hook-trust,
//! and every other safety check keep firing.
//!
//! Each declaration is capped at [`boss_protocol::WAIT_MAX_DURATION_SECS`];
//! the sum of granted durations per execution is capped at
//! [`boss_protocol::WAIT_MAX_TOTAL_SECS_PER_EXECUTION`]. Re-running the
//! command renews the active wait and charges the new duration against the
//! total, so overlapping renewals cannot run forever.
//!
//! In-memory nudge-hold state mirrors [`crate::hold_registry::HoldRegistry`]
//! and [`crate::nudge_breaker::NudgeBreaker`]: an engine restart clears every
//! live in-memory nudge hold. Completion separately consults durable active
//! waits when `completion_respects_declared_wait` is enabled, retaining the
//! finalization hold and bounded expiry observation across restarts. When a
//! [`boss_work_db::WorkDb`] is attached via [`WaitRegistry::with_work_db`],
//! each wait also receives a durable identity and monotonic per-execution
//! generation in `execution_declared_waits`, and actual expirations (without
//! earlier cancellation or superseding renewal) persist idempotent
//! `wait_expired` events in `execution_guardrail_events`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use boss_protocol::{WAIT_MAX_DURATION_SECS, WAIT_MAX_TOTAL_SECS_PER_EXECUTION};
use boss_work_db::{DeclareDurableWaitInput, WorkDb};

/// Parameters for [`WaitRegistry::declare_with`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct DeclareWaitInput {
    pub execution_id: String,
    pub reason: String,
    pub waiting_on: Option<String>,
    pub duration_secs: u64,
    pub now_epoch_secs: i64,
    pub declared_after_seq: Option<u64>,
    pub proposal_id: Option<String>,
    /// When true, [`WaitRegistry::release`] refunds unused remaining seconds
    /// against `total_granted_secs` so a wait that finishes early does not
    /// consume the whole requested duration.
    #[builder(default)]
    pub refund_unused: bool,
}

/// One execution's currently granted wait, plus the cumulative budget it
/// has already consumed.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct WaitRecord {
    pub reason: String,
    pub waiting_on: Option<String>,
    pub declared_at_epoch: i64,
    pub expires_at_epoch: i64,
    /// Duration charged against the per-execution total for this
    /// declaration, in seconds.
    pub granted_secs: u64,
    /// Newest accepted hook sequence when declared, used to project a stopped
    /// worker as waiting on its job while keeping mid-turn prompts visible.
    pub declared_after_seq: Option<u64>,
    /// Durable `execution_declared_waits.id` when backed by `WorkDb`.
    pub wait_id: Option<String>,
    /// Generation stored in SQLite, distinct from the live park/resume identity.
    pub durable_generation: Option<u64>,
    /// Monotonic per-execution wait generation.
    #[builder(default)]
    pub generation: u64,
    /// Live holders of this wait. `declare_with` starts at 1;
    /// [`WaitRegistry::share_or_declare_with`] increments; [`WaitRegistry::release`]
    /// decrements and only clears the wait at 0.
    #[builder(default = 1)]
    pub holders: u32,
    /// Identity of the individual holder returned to its caller.
    #[builder(default)]
    pub holder_id: u64,
    /// When true, [`WaitRegistry::release`] refunds unused remaining seconds.
    #[builder(default)]
    pub refund_unused: bool,
}

/// Why [`WaitRegistry::declare`] refused a wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitDeclareError {
    DurationZero,
    Persistence(String),
    DurationTooLong {
        requested: u64,
        max: u64,
    },
    CapExhausted {
        requested: u64,
        remaining: u64,
        used: u64,
        cap: u64,
    },
}

impl std::fmt::Display for WaitDeclareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitDeclareError::Persistence(error) => write!(f, "failed to persist wait: {error}"),
            WaitDeclareError::DurationZero => {
                write!(f, "duration must be at least 1 second")
            }
            WaitDeclareError::DurationTooLong { requested, max } => {
                write!(f, "duration {requested}s exceeds the per-declaration maximum of {max}s")
            }
            WaitDeclareError::CapExhausted {
                requested,
                remaining,
                used,
                cap,
            } => write!(
                f,
                "this execution has already used {used}s of wait-extension (cap {cap}s); \
                 remaining {remaining}s is less than the requested {requested}s"
            ),
        }
    }
}

#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into))]
struct WaitState {
    active: Option<WaitRecord>,
    total_granted_secs: u64,
    holders: HashMap<u64, (i64, bool)>,
    next_holder_id: u64,
    expiry_logged: bool,
    expiry_persisted: bool,
    /// Incremented on each accepted declaration so park/resume bookkeeping
    /// can tell a later wait from the one a slot already parked on.
    generation: u64,
}

/// In-memory `execution_id -> WaitState` registry with optional durable
/// guardrail persistence in [`WorkDb`]. Thread-safe; cheap to clone-share
/// behind an `Arc`.
#[derive(Default)]
pub struct WaitRegistry {
    inner: Mutex<HashMap<String, WaitState>>,
    submit_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    work_db: Option<Arc<WorkDb>>,
    declaration_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl std::fmt::Debug for WaitRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitRegistry")
            .field("durable", &self.work_db.is_some())
            .finish()
    }
}

impl WaitRegistry {
    /// Restore a live execution's latest declaration after adoption. Ingress
    /// sequence numbers belong to the previous engine and must not be reused.
    /// Existing in-process declarations always win over this recovery read.
    pub fn restore_if_missing(&self, wait: &boss_work_db::DurableWaitRow) -> anyhow::Result<()> {
        if !matches!(
            wait.state,
            boss_work_db::DurableWaitState::Active | boss_work_db::DurableWaitState::Expired
        ) {
            return Ok(());
        }
        let mut guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
        if guard.contains_key(&wait.execution_id) {
            return Ok(());
        }
        let total_granted_secs = match &self.work_db {
            Some(db) => db
                .list_durable_waits_for_execution(&wait.execution_id)?
                .iter()
                .map(|wait| wait.granted_secs)
                .sum(),
            None => wait.granted_secs,
        };
        guard.entry(wait.execution_id.clone()).or_insert_with(|| WaitState {
            active: Some(
                WaitRecord::builder()
                    .reason(&wait.reason)
                    .maybe_waiting_on(wait.waiting_on.clone())
                    .declared_at_epoch(wait.declared_at)
                    .expires_at_epoch(wait.expires_at)
                    .granted_secs(wait.granted_secs)
                    .wait_id(&wait.id)
                    .durable_generation(wait.generation)
                    .generation(wait.generation)
                    .build(),
            ),
            generation: wait.generation,
            total_granted_secs,
            ..WaitState::default()
        });
        Ok(())
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a wait registry backed by `work_db` so wait declarations,
    /// renewals, cancellations and expirations persist durable guardrail
    /// evidence while keeping restart nudge-hold semantics unchanged.
    pub fn with_work_db(work_db: Arc<WorkDb>) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            submit_locks: Mutex::new(HashMap::new()),
            work_db: Some(work_db),
            declaration_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Per-execution async lock that serialises the whole wait submission
    /// (replay lookup, budget check, DB acceptance, grant commit). Without
    /// it two concurrent declarations can both pass [`check`](Self::check)
    /// against a budget that covers only one.
    pub fn submit_lock(&self, execution_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.submit_locks
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .entry(execution_id.to_owned())
            .or_default()
            .clone()
    }

    /// Read-only pre-check: would [`declare`](Self::declare) accept
    /// `duration_secs` right now? Charges nothing and changes no state, so a
    /// caller can validate before persisting its audit row and only commit
    /// the grant once the row is freshly accepted.
    pub fn check(&self, execution_id: &str, duration_secs: u64) -> Result<(), WaitDeclareError> {
        let guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
        let used = guard.get(execution_id).map(|s| s.total_granted_secs).unwrap_or(0);
        Self::validate(duration_secs, used)
    }

    fn validate(duration_secs: u64, used: u64) -> Result<(), WaitDeclareError> {
        if duration_secs == 0 {
            return Err(WaitDeclareError::DurationZero);
        }
        if duration_secs > WAIT_MAX_DURATION_SECS {
            return Err(WaitDeclareError::DurationTooLong {
                requested: duration_secs,
                max: WAIT_MAX_DURATION_SECS,
            });
        }
        let remaining = WAIT_MAX_TOTAL_SECS_PER_EXECUTION.saturating_sub(used);
        if duration_secs > remaining {
            return Err(WaitDeclareError::CapExhausted {
                requested: duration_secs,
                remaining,
                used,
                cap: WAIT_MAX_TOTAL_SECS_PER_EXECUTION,
            });
        }
        Ok(())
    }

    /// Grant (or renew) a wait on `execution_id`. Charges `duration_secs`
    /// against the per-execution total even when a previous wait has not
    /// yet expired, so renewals cannot stack unbounded time.
    pub fn declare(
        &self,
        execution_id: &str,
        reason: String,
        waiting_on: Option<String>,
        duration_secs: u64,
        now_epoch_secs: i64,
    ) -> Result<WaitRecord, WaitDeclareError> {
        self.declare_after(execution_id, reason, waiting_on, duration_secs, now_epoch_secs, None)
    }

    /// [`Self::declare`], recording the hook sequence the declaring worker
    /// had reached so a later turn boundary can be ordered against it.
    pub fn declare_after(
        &self,
        execution_id: &str,
        reason: String,
        waiting_on: Option<String>,
        duration_secs: u64,
        now_epoch_secs: i64,
        declared_after_seq: Option<u64>,
    ) -> Result<WaitRecord, WaitDeclareError> {
        self.declare_with(
            DeclareWaitInput::builder()
                .execution_id(execution_id)
                .reason(reason)
                .maybe_waiting_on(waiting_on)
                .duration_secs(duration_secs)
                .now_epoch_secs(now_epoch_secs)
                .maybe_declared_after_seq(declared_after_seq)
                .build(),
        )
    }

    fn declaration_lock(&self, execution_id: &str) -> Arc<Mutex<()>> {
        self.declaration_locks
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .entry(execution_id.to_owned())
            .or_default()
            .clone()
    }

    /// Grant (or renew) a wait using a structured [`DeclareWaitInput`],
    /// optionally linking its originating proposal id and persisting durable
    /// lifecycle state when backed by [`WorkDb`].
    pub fn declare_with(&self, input: DeclareWaitInput) -> Result<WaitRecord, WaitDeclareError> {
        let declaration_lock = self.declaration_lock(&input.execution_id);
        let _declaration_guard = declaration_lock
            .lock()
            .expect("WaitRegistry declaration mutex poisoned");
        self.declare_with_locked(input)
    }

    /// Protect a wait for `duration_secs` without replacing an existing hold
    /// that already covers the deadline. Concurrent callers share one record
    /// (reference counted); a shorter existing hold is extended by charging
    /// only the delta. Fails when the remaining budget cannot cover the
    /// needed protection.
    pub fn share_or_declare_with(&self, input: DeclareWaitInput) -> Result<WaitRecord, WaitDeclareError> {
        let declaration_lock = self.declaration_lock(&input.execution_id);
        let _declaration_guard = declaration_lock
            .lock()
            .expect("WaitRegistry declaration mutex poisoned");
        let needed_until = input.now_epoch_secs.saturating_add(input.duration_secs as i64);
        {
            let mut planned = self
                .inner
                .lock()
                .expect("WaitRegistry mutex poisoned")
                .get(&input.execution_id)
                .cloned();
            let previous = planned.clone();
            if let Some(state) = planned.as_mut()
                && let Some(record) = state.active.as_mut()
                && record.expires_at_epoch > input.now_epoch_secs
            {
                let extra = needed_until.saturating_sub(record.expires_at_epoch).max(0) as u64;
                if extra > 0 {
                    Self::validate(extra, state.total_granted_secs)?;
                    state.total_granted_secs += extra;
                    record.expires_at_epoch = needed_until;
                    record.granted_secs += extra;
                }
                state.next_holder_id += 1;
                let holder_id = state.next_holder_id;
                state.holders.insert(holder_id, (needed_until, input.refund_unused));
                record.holders = state.holders.len() as u32;
                let mut shared = record.clone();
                shared.holder_id = holder_id;
                self.inner
                    .lock()
                    .expect("WaitRegistry mutex poisoned")
                    .insert(input.execution_id.clone(), state.clone());
                if extra > 0
                    && let (Some(db), Some(id)) = (&self.work_db, &shared.wait_id)
                    && let Err(err) = db.update_declared_wait_deadline(id, needed_until, shared.granted_secs)
                {
                    self.inner
                        .lock()
                        .expect("WaitRegistry mutex poisoned")
                        .insert(input.execution_id.clone(), previous.expect("active state"));
                    return Err(WaitDeclareError::Persistence(err.to_string()));
                }
                return Ok(shared);
            }
        }
        self.declare_with_locked(input)
    }

    fn declare_with_locked(&self, input: DeclareWaitInput) -> Result<WaitRecord, WaitDeclareError> {
        let DeclareWaitInput {
            execution_id,
            reason,
            waiting_on,
            duration_secs,
            now_epoch_secs,
            declared_after_seq,
            proposal_id,
            refund_unused,
        } = input;
        self.check(&execution_id, duration_secs)?;

        let expires_at_epoch = now_epoch_secs.saturating_add(duration_secs as i64);
        let (wait_id, generation) = if let Some(work_db) = &self.work_db {
            let durable_input = DeclareDurableWaitInput::builder()
                .execution_id(&execution_id)
                .maybe_proposal_id(proposal_id.as_deref())
                .reason(&reason)
                .maybe_waiting_on(waiting_on.as_deref())
                .declared_at_epoch(now_epoch_secs)
                .expires_at_epoch(expires_at_epoch)
                .granted_secs(duration_secs)
                .maybe_declared_after_seq(declared_after_seq)
                .build();
            let recorded = work_db
                .record_declared_wait(durable_input)
                .map_err(|err| WaitDeclareError::Persistence(err.to_string()))?;
            (Some(recorded.wait_id), recorded.generation)
        } else {
            (None, 0)
        };
        let mut guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
        let state = guard.entry(execution_id.clone()).or_default();
        let durable_generation = wait_id.as_ref().map(|_| generation);
        let generation = generation.max(state.generation.saturating_add(1));

        state.next_holder_id += 1;
        state.holders.clear();
        state
            .holders
            .insert(state.next_holder_id, (expires_at_epoch, refund_unused));
        let record = WaitRecord::builder()
            .reason(reason)
            .maybe_waiting_on(waiting_on)
            .declared_at_epoch(now_epoch_secs)
            .expires_at_epoch(expires_at_epoch)
            .granted_secs(duration_secs)
            .maybe_declared_after_seq(declared_after_seq)
            .maybe_wait_id(wait_id)
            .maybe_durable_generation(durable_generation)
            .generation(generation)
            .holders(1)
            .holder_id(state.next_holder_id)
            .refund_unused(refund_unused)
            .build();
        state.total_granted_secs = state.total_granted_secs.saturating_add(duration_secs);
        state.generation = generation;
        state.active = Some(record.clone());
        state.expiry_logged = false;
        state.expiry_persisted = false;
        tracing::info!(
            execution_id = %execution_id,
            wait_id = record.wait_id.as_deref().unwrap_or("(in-memory)"),
            generation,
            durable_generation = record.durable_generation,
            reason = %record.reason,
            waiting_on = record.waiting_on.as_deref().unwrap_or("(none)"),
            duration_secs,
            expires_at_epoch,
            total_granted_secs = state.total_granted_secs,
            "worker wait declared — produce-a-PR nudge ladder held until expiry"
        );
        Ok(record)
    }

    /// The unexpired wait for `execution_id`, if any. Logs expiry and persists
    /// the idempotent `wait_expired` guardrail event once the first time a
    /// previously-active wait is observed past its deadline.
    pub fn active(&self, execution_id: &str, now_epoch_secs: i64) -> Option<WaitRecord> {
        let pending_expiry = {
            let mut guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
            let state = guard.get_mut(execution_id)?;
            let record = state.active.as_ref()?;
            if record.expires_at_epoch > now_epoch_secs {
                return Some(record.clone());
            }
            if !state.expiry_logged {
                tracing::info!(
                    execution_id,
                    wait_id = record.wait_id.as_deref().unwrap_or("(in-memory)"),
                    generation = state.generation,
                    reason = %record.reason,
                    expires_at_epoch = record.expires_at_epoch,
                    total_granted_secs = state.total_granted_secs,
                    "worker wait expired — produce-a-PR nudge ladder resumes"
                );
                state.expiry_logged = true;
            }
            if !state.expiry_persisted {
                record.wait_id.clone().map(|wait_id| (wait_id, state.generation))
            } else {
                None
            }
        };
        if let (Some(work_db), Some((wait_id, generation))) = (&self.work_db, pending_expiry) {
            match work_db.record_wait_expired_by_id(&wait_id, now_epoch_secs) {
                Ok(_) => {
                    let mut guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
                    if let Some(state) = guard.get_mut(execution_id)
                        && state.generation == generation
                    {
                        state.expiry_persisted = true;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        wait_id,
                        generation,
                        ?err,
                        "failed to persist wait expiry guardrail event; reconciliation will retry"
                    );
                }
            }
        }
        None
    }

    /// The expired wait still held for `execution_id`, if any. The record
    /// stays until [`forget`](Self::forget) or a new declaration so overdue
    /// UI can still name what expired. Read-only: unlike [`active`](Self::active)
    /// it logs nothing.
    pub fn lapsed_record(&self, execution_id: &str, now_epoch_secs: i64) -> Option<WaitRecord> {
        self.inner
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .get(execution_id)
            .and_then(|state| state.active.as_ref())
            .filter(|record| record.expires_at_epoch <= now_epoch_secs)
            .cloned()
    }

    /// True iff `execution_id` declared a wait whose deadline has passed and
    /// that has not been cleared. Read-only: unlike [`active`](Self::active)
    /// it logs nothing.
    pub fn lapsed(&self, execution_id: &str, now_epoch_secs: i64) -> bool {
        self.lapsed_record(execution_id, now_epoch_secs).is_some()
    }

    /// Cumulative seconds already granted to `execution_id`.
    pub fn total_granted_secs(&self, execution_id: &str) -> u64 {
        self.inner
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .get(execution_id)
            .map(|state| state.total_granted_secs)
            .unwrap_or(0)
    }

    /// Drop all wait state for `execution_id`. Called when the execution
    /// ends so a later occupant of the same map slot cannot inherit budget.
    /// When backed by [`WorkDb`], also settles any durable active wait at the
    /// current wall-clock time (cancelling unexpired waits or recording
    /// already-overdue expiry).
    pub fn forget(&self, execution_id: &str) {
        self.forget_at(
            execution_id,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            "wait_forgotten",
        );
    }

    /// [`Self::forget`] with an explicit timestamp and cancellation reason.
    pub fn forget_at(&self, execution_id: &str, now_epoch_secs: i64, reason: &str) {
        let declaration_lock = self.declaration_lock(execution_id);
        let _declaration_guard = declaration_lock
            .lock()
            .expect("WaitRegistry declaration mutex poisoned");
        self.inner
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .remove(execution_id);
        self.submit_locks
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .remove(execution_id);
        if let Some(work_db) = &self.work_db
            && let Err(err) = work_db.settle_active_waits_for_execution(execution_id, now_epoch_secs, reason)
        {
            tracing::warn!(execution_id, reason, ?err, "failed to settle durable wait on forget");
        }
    }

    /// Release one holder, restoring the maximum remaining holder deadline and
    /// refunding only unused protection supplied by a refundable holder.
    pub fn release(&self, execution_id: &str, holder_id: u64, now_epoch_secs: i64, reason: &str) -> bool {
        let declaration_lock = self.declaration_lock(execution_id);
        let _declaration_guard = declaration_lock
            .lock()
            .expect("WaitRegistry declaration mutex poisoned");
        // Serialize writers per execution. Release in memory even if persistence
        // fails: a dropped holder cannot retry and must not keep the wait alive.
        let Some(mut state) = self
            .inner
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .get(execution_id)
            .cloned()
        else {
            return false;
        };
        let Some(record) = state.active.as_mut() else {
            return false;
        };
        let Some((_, refundable)) = state.holders.get(&holder_id).copied() else {
            return false;
        };
        let remaining_deadline = state
            .holders
            .iter()
            .filter(|(id, _)| **id != holder_id)
            .map(|(_, (deadline, _))| *deadline)
            .max();
        let deadline = remaining_deadline.unwrap_or(now_epoch_secs);
        let refund = if refundable {
            record
                .expires_at_epoch
                .saturating_sub(deadline.max(now_epoch_secs))
                .max(0) as u64
        } else {
            0
        }
        .min(record.granted_secs);
        let granted = record.granted_secs - refund;
        let wait_id = record.wait_id.clone();
        let persist_deadline = remaining_deadline.unwrap_or(record.expires_at_epoch);
        let update_deadline = remaining_deadline.is_some() || granted != record.granted_secs;
        state.holders.remove(&holder_id);
        state.total_granted_secs = state.total_granted_secs.saturating_sub(refund);
        if remaining_deadline.is_some() {
            record.holders = state.holders.len() as u32;
            record.expires_at_epoch = deadline;
            record.granted_secs = granted;
        } else {
            state.active = None;
        }
        self.inner
            .lock()
            .expect("WaitRegistry mutex poisoned")
            .insert(execution_id.to_owned(), state);
        // Keep the last holder's original durable deadline so settling records
        // cancellation, not a false expiry. SQLite requires positive grants.
        let persisted = (|| -> anyhow::Result<()> {
            if let Some(db) = &self.work_db {
                if update_deadline && let Some(id) = &wait_id {
                    db.update_declared_wait_deadline(id, persist_deadline, granted.max(1))?;
                }
                if remaining_deadline.is_none() {
                    db.settle_active_waits_for_execution(execution_id, now_epoch_secs, reason)?;
                }
            }
            Ok(())
        })();
        if let Err(err) = persisted {
            tracing::warn!(execution_id, ?err, "failed to persist released wait");
        }
        true
    }

    /// Cancel any active (or retained lapsed) declared wait on `execution_id`
    /// when the engine-side event the worker was waiting on has resolved, while
    /// preserving `total_granted_secs` against the per-execution cap.
    ///
    /// Returns `true` iff a wait record was cleared. When backed by [`WorkDb`],
    /// settles any active durable wait rows for `execution_id` with `reason`,
    /// including rows this registry holds no record of (after a restart).
    pub fn cancel_active(&self, execution_id: &str, now_epoch_secs: i64, reason: &str) -> bool {
        let declaration_lock = self.declaration_lock(execution_id);
        let _declaration_guard = declaration_lock
            .lock()
            .expect("WaitRegistry declaration mutex poisoned");
        let cleared = {
            let mut guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
            guard.get_mut(execution_id).is_some_and(|state| {
                state.holders.clear();
                state.active.take().is_some()
            })
        };
        let Some(work_db) = &self.work_db else {
            return cleared;
        };
        match work_db.settle_active_waits_for_execution(execution_id, now_epoch_secs, reason) {
            Ok(settled) => cleared || settled.cancelled + settled.expired > 0,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    reason,
                    ?err,
                    "failed to settle durable wait on cancel_active"
                );
                cleared
            }
        }
    }
}

impl boss_engine_live_worker_state::DeclaredWaitSource for WaitRegistry {
    fn declared_wait(&self, run_id: &str, now_epoch_secs: i64) -> boss_engine_live_worker_state::DeclaredWait {
        use boss_engine_live_worker_state::DeclaredWait;
        if self.active(run_id, now_epoch_secs).is_some() {
            DeclaredWait::Live
        } else if self.lapsed(run_id, now_epoch_secs) {
            DeclaredWait::Lapsed
        } else {
            DeclaredWait::None
        }
    }

    fn wait_identity(&self, run_id: &str) -> Option<boss_engine_live_worker_state::DeclaredWaitIdentity> {
        let guard = self.inner.lock().expect("WaitRegistry mutex poisoned");
        let state = guard.get(run_id)?;
        let record = state.active.as_ref()?;
        Some(boss_engine_live_worker_state::DeclaredWaitIdentity {
            generation: state.generation,
            declared_at_epoch: record.declared_at_epoch,
            expires_at_epoch: record.expires_at_epoch,
            declared_after_seq: record.declared_after_seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declare_then_active_until_expiry() {
        let registry = WaitRegistry::new();
        let record = registry
            .declare("exec_a", "bazel test".into(), None, 60, 1_000)
            .expect("declare");
        assert_eq!(record.expires_at_epoch, 1_060);
        assert!(registry.active("exec_a", 1_000).is_some());
        assert!(registry.active("exec_a", 1_059).is_some());
        assert!(
            registry.active("exec_a", 1_060).is_none(),
            "expiry is exclusive of the deadline"
        );
        assert!(registry.active("exec_a", 1_061).is_none());
    }

    #[test]
    fn renew_replaces_active_wait_and_charges_the_total() {
        let registry = WaitRegistry::new();
        registry.declare("exec_a", "first".into(), None, 60, 1_000).unwrap();
        let renewed = registry
            .declare("exec_a", "still compiling".into(), Some("pid:12".into()), 120, 1_030)
            .unwrap();
        assert_eq!(renewed.reason, "still compiling");
        assert_eq!(renewed.waiting_on.as_deref(), Some("pid:12"));
        assert_eq!(renewed.expires_at_epoch, 1_150);
        assert_eq!(registry.total_granted_secs("exec_a"), 180);
        assert_eq!(
            registry.active("exec_a", 1_030).map(|r| r.reason),
            Some("still compiling".into())
        );
    }

    #[test]
    fn per_declaration_cap_is_enforced() {
        let registry = WaitRegistry::new();
        let err = registry
            .declare("exec_a", "too long".into(), None, WAIT_MAX_DURATION_SECS + 1, 0)
            .unwrap_err();
        assert_eq!(
            err,
            WaitDeclareError::DurationTooLong {
                requested: WAIT_MAX_DURATION_SECS + 1,
                max: WAIT_MAX_DURATION_SECS,
            }
        );
        assert!(registry.active("exec_a", 0).is_none());
    }

    #[test]
    fn total_cap_is_enforced_across_renewals() {
        let registry = WaitRegistry::new();
        registry
            .declare("exec_a", "one".into(), None, WAIT_MAX_DURATION_SECS, 0)
            .unwrap();
        registry
            .declare("exec_a", "two".into(), None, WAIT_MAX_DURATION_SECS, 10)
            .unwrap();
        let err = registry.declare("exec_a", "three".into(), None, 1, 20).unwrap_err();
        assert_eq!(
            err,
            WaitDeclareError::CapExhausted {
                requested: 1,
                remaining: 0,
                used: WAIT_MAX_TOTAL_SECS_PER_EXECUTION,
                cap: WAIT_MAX_TOTAL_SECS_PER_EXECUTION,
            }
        );
        assert_eq!(
            registry.active("exec_a", 20).map(|r| r.reason),
            Some("two".into()),
            "a refused declaration must not clobber the active wait"
        );
    }

    #[test]
    fn zero_duration_is_rejected() {
        let registry = WaitRegistry::new();
        assert_eq!(
            registry.declare("exec_a", "n".into(), None, 0, 0).unwrap_err(),
            WaitDeclareError::DurationZero
        );
    }

    #[test]
    fn forget_clears_budget_and_active_wait() {
        let registry = WaitRegistry::new();
        registry.declare("exec_a", "bazel".into(), None, 60, 0).unwrap();
        registry.forget("exec_a");
        assert!(registry.active("exec_a", 0).is_none());
        assert_eq!(registry.total_granted_secs("exec_a"), 0);
        registry
            .declare("exec_a", "fresh".into(), None, WAIT_MAX_DURATION_SECS, 0)
            .expect("forgetting must restore the full budget");
    }

    #[test]
    fn cancel_active_clears_wait_and_preserves_consumed_budget() {
        use boss_engine_live_worker_state::{DeclaredWait, DeclaredWaitSource};
        let registry = WaitRegistry::new();
        registry
            .declare("exec_a", "plan review".into(), None, 120, 1_000)
            .unwrap();
        assert_eq!(registry.declared_wait("exec_a", 1_010), DeclaredWait::Live);
        assert!(registry.cancel_active("exec_a", 1_010, "project_plan_review_resolved"));
        assert!(registry.active("exec_a", 1_010).is_none());
        assert!(!registry.lapsed("exec_a", 2_000));
        assert_eq!(registry.declared_wait("exec_a", 1_010), DeclaredWait::None);
        assert_eq!(registry.total_granted_secs("exec_a"), 120);
        assert!(!registry.cancel_active("exec_a", 1_011, "project_plan_review_resolved"));
    }

    #[test]
    fn release_of_last_holder_clears_the_wait_without_wiping_budget() {
        let registry = WaitRegistry::new();
        let record = registry.declare("exec_a", "ci".into(), None, 60, 0).unwrap();
        assert!(registry.release("exec_a", record.holder_id, 10, "pr_checks_wait_ended"));
        assert!(registry.active("exec_a", 10).is_none());
        assert_eq!(registry.total_granted_secs("exec_a"), 60);
        assert!(
            !registry.release("exec_a", record.holder_id, 11, "pr_checks_wait_ended"),
            "releasing the same holder twice is a no-op"
        );
        registry
            .declare("exec_a", "again".into(), None, WAIT_MAX_DURATION_SECS, 20)
            .expect("cancel must leave remaining budget usable");
        assert_eq!(registry.total_granted_secs("exec_a"), 60 + WAIT_MAX_DURATION_SECS);
        let err = registry
            .declare("exec_a", "third".into(), None, WAIT_MAX_DURATION_SECS, 30)
            .unwrap_err();
        assert!(
            matches!(
                err,
                WaitDeclareError::CapExhausted {
                    used,
                    ..
                } if used == 60 + WAIT_MAX_DURATION_SECS
            ),
            "cancel must keep the charged budget: {err:?}"
        );
    }

    #[test]
    fn lapsed_is_true_only_while_an_expired_record_remains() {
        use boss_engine_live_worker_state::DeclaredWaitSource;
        let registry = WaitRegistry::new();
        assert!(!registry.lapsed("exec_a", 1_000));
        registry.declare("exec_a", "bazel".into(), None, 60, 1_000).unwrap();
        assert!(!registry.lapsed("exec_a", 1_000));
        assert!(registry.lapsed("exec_a", 1_060));
        assert_eq!(
            registry.declared_wait("exec_a", 1_060),
            boss_engine_live_worker_state::DeclaredWait::Lapsed
        );
        registry.forget("exec_a");
        assert!(!registry.lapsed("exec_a", 1_060));
        assert!(registry.lapsed_record("exec_a", 1_060).is_none());
    }

    #[test]
    fn lapsed_record_keeps_reason_and_deadline() {
        let registry = WaitRegistry::new();
        registry.declare("exec_a", "bazel".into(), None, 60, 1_000).unwrap();
        assert!(registry.lapsed_record("exec_a", 1_000).is_none());
        let record = registry.lapsed_record("exec_a", 1_060).expect("expired record remains");
        assert_eq!(record.reason, "bazel");
        assert_eq!(record.expires_at_epoch, 1_060);
        assert_eq!(record.granted_secs, 60);
    }

    #[test]
    fn wait_identity_tracks_generation_across_renewals() {
        use boss_engine_live_worker_state::DeclaredWaitSource;
        let registry = WaitRegistry::new();
        assert!(registry.wait_identity("exec_a").is_none());
        registry.declare("exec_a", "first".into(), None, 60, 1_000).unwrap();
        let first = registry.wait_identity("exec_a").expect("declared");
        assert_eq!(first.generation, 1);
        assert_eq!(first.declared_at_epoch, 1_000);
        registry.declare("exec_a", "second".into(), None, 60, 1_010).unwrap();
        let second = registry.wait_identity("exec_a").expect("renewed");
        assert_eq!(second.generation, 2);
        assert_eq!(second.declared_at_epoch, 1_010);
        assert_ne!(first.generation, second.generation);
    }

    #[test]
    fn reading_a_wait_preserves_its_deadline_and_charged_duration() {
        let registry = WaitRegistry::new();
        registry
            .declare_after("exec_a", "bazel".into(), None, 60, 0, Some(10))
            .unwrap();
        for now in [0, 10, 59] {
            assert_eq!(registry.active("exec_a", now).unwrap().expires_at_epoch, 60);
            assert_eq!(registry.total_granted_secs("exec_a"), 60);
        }
        assert!(registry.active("exec_a", 60).is_none());
        assert!(registry.lapsed("exec_a", 60));
        assert_eq!(registry.total_granted_secs("exec_a"), 60);
    }

    fn seed_db_execution() -> (tempfile::TempDir, Arc<WorkDb>, String) {
        let (dir, db) = boss_work_db::test_support::open_db();
        let product = boss_work_db::test_support::create_test_product(&db);
        let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id, "wait chore");
        let exec = crate::test_support::request_manual_execution(&db, &task.id);
        db.start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        (dir, Arc::new(db), exec.id)
    }

    #[test]
    fn durable_wait_repeated_polls_persist_single_expiry_with_deadline_and_observation() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let record = registry
            .declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&exec_id)
                    .reason("bazel build")
                    .waiting_on("task-1")
                    .duration_secs(60)
                    .now_epoch_secs(1_000)
                    .proposal_id("prop_wait_1")
                    .build(),
            )
            .unwrap();
        assert_eq!(record.generation, 1);
        let wait_id = record.wait_id.clone().expect("durable wait_id");

        // Repeated polls before expiry produce zero events.
        for t in [1_000, 1_030, 1_059] {
            assert!(registry.active(&exec_id, t).is_some());
        }
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

        // Repeated polls after expiry persist exactly one event at the first observation time.
        assert!(registry.active(&exec_id, 1_085).is_none());
        assert!(registry.active(&exec_id, 1_090).is_none());
        assert!(registry.active(&exec_id, 1_120).is_none());

        let events = db.list_execution_guardrail_events(&exec_id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_kind,
            boss_work_db::ExecutionGuardrailEventKind::WaitExpired
        );
        assert_eq!(events[0].wait_id.as_deref(), Some(wait_id.as_str()));
        assert_eq!(events[0].wait_generation, Some(1));
        assert_eq!(events[0].occurred_at, 1_060);
        assert_eq!(events[0].observed_at, 1_085);
    }

    #[test]
    fn durable_wait_renewal_before_deadline_prevents_expiry_while_forget_before_deadline_cancels() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let g1 = registry.declare(&exec_id, "step 1".into(), None, 60, 1_000).unwrap();
        assert_eq!(g1.generation, 1);

        // Renew before gen 1 expires.
        let g2 = registry.declare(&exec_id, "step 2".into(), None, 120, 1_040).unwrap();
        assert_eq!(g2.generation, 2);
        assert!(registry.active(&exec_id, 1_070).is_some());
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

        // Cancel before gen 2 expires.
        registry.forget_at(&exec_id, 1_100, "completed");
        assert!(registry.active(&exec_id, 1_200).is_none());
        assert_eq!(
            db.reconcile_durable_waits(2_000).unwrap(),
            boss_work_db::GuardrailWaitReconcileOutcome::default()
        );
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

        let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
        assert_eq!(waits.len(), 2);
        assert_eq!(waits[0].state, boss_work_db::DurableWaitState::Renewed);
        assert_eq!(waits[0].superseded_by_generation, Some(2));
        assert_eq!(waits[1].state, boss_work_db::DurableWaitState::Cancelled);
    }

    #[test]
    fn installing_a_durable_identity_keeps_the_live_generation_monotonic() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let input = DeclareWaitInput::builder()
            .execution_id(&exec_id)
            .reason("compile")
            .duration_secs(60)
            .now_epoch_secs(1_000)
            .proposal_id("same-proposal")
            .build();
        let first = registry.declare_with(input.clone()).unwrap();
        let second = registry.declare_with(input).unwrap();
        assert!(second.generation > first.generation);
        assert_eq!(second.durable_generation, first.durable_generation);
        assert_eq!(second.wait_id, first.wait_id);
        assert_eq!(db.list_durable_waits_for_execution(&exec_id).unwrap().len(), 1);
    }

    #[test]
    fn durable_wait_generations_remain_monotonic_across_restart() {
        let (_dir, db, exec_id) = seed_db_execution();
        let before_restart = WaitRegistry::with_work_db(db.clone());
        let g1 = before_restart
            .declare(&exec_id, "before restart".into(), None, 120, 1_000)
            .unwrap();
        assert_eq!(g1.generation, 1);
        drop(before_restart);

        // Fresh registry models an engine restart: in-memory hold is cleared,
        // while a new declaration continues monotonic generation numbering and
        // supersedes gen 1 cleanly.
        let after_restart = WaitRegistry::with_work_db(db.clone());
        assert!(after_restart.active(&exec_id, 1_050).is_none());
        let g2 = after_restart
            .declare(&exec_id, "after restart".into(), None, 60, 1_050)
            .unwrap();
        assert_eq!(g2.generation, 2);
        assert_ne!(g2.wait_id, g1.wait_id);

        assert!(after_restart.active(&exec_id, 1_120).is_none());
        let events = db.list_execution_guardrail_events(&exec_id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].wait_generation, Some(2));
        assert_eq!(events[0].occurred_at, 1_110);
        assert_eq!(events[0].observed_at, 1_120);
    }

    #[test]
    fn share_or_declare_reuses_a_covering_wait_without_charging_again() {
        let registry = WaitRegistry::new();
        let first = registry
            .declare("exec_a", "waiting on a long job".into(), Some("pid".into()), 120, 1_000)
            .unwrap();
        let shared = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .waiting_on("https://github.com/o/r/pull/1")
                    .duration_secs(5)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert_eq!(shared.generation, first.generation);
        assert_eq!(shared.reason, "waiting on a long job");
        assert_eq!(registry.total_granted_secs("exec_a"), 120);
        assert!(registry.release("exec_a", shared.holder_id, 1_001, "pr_checks_wait_ended"));
        assert!(registry.active("exec_a", 1_001).is_some());
        assert_eq!(registry.total_granted_secs("exec_a"), 120);
    }

    #[test]
    fn share_or_declare_extends_a_short_wait_by_the_delta() {
        let registry = WaitRegistry::new();
        registry.declare("exec_a", "short".into(), None, 10, 1_000).unwrap();
        let extended = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert_eq!(extended.expires_at_epoch, 1_060);
        assert_eq!(registry.total_granted_secs("exec_a"), 60);
        assert!(registry.release("exec_a", extended.holder_id, 1_005, "done"));
        assert_eq!(registry.active("exec_a", 1_005).unwrap().expires_at_epoch, 1_010);
        assert_eq!(registry.total_granted_secs("exec_a"), 10);
    }

    #[test]
    fn release_refunds_unused_time_for_refundable_waits() {
        let registry = WaitRegistry::new();
        let record = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert!(registry.release("exec_a", record.holder_id, 1_010, "pr_checks_wait_ended"));
        assert!(registry.active("exec_a", 1_010).is_none());
        assert_eq!(registry.total_granted_secs("exec_a"), 10);
    }

    #[test]
    fn concurrent_holders_keep_the_wait_until_the_last_release() {
        let registry = WaitRegistry::new();
        let first = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(0)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        let second = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(0)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert_eq!(first.generation, second.generation);
        assert!(registry.release("exec_a", first.holder_id, 1, "first"));
        assert!(registry.active("exec_a", 1).is_some());
        assert!(registry.release("exec_a", second.holder_id, 1, "second"));
        assert!(registry.active("exec_a", 1).is_none());
    }

    #[test]
    fn releasing_the_last_refundable_holder_cancels_the_durable_wait_without_expiring() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let record = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&exec_id)
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert!(registry.release(&exec_id, record.holder_id, 1_010, "pr_checks_wait_ended"));
        assert!(registry.active(&exec_id, 1_010).is_none());
        assert_eq!(registry.total_granted_secs(&exec_id), 10);

        let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].state, boss_work_db::DurableWaitState::Cancelled);
        assert_eq!(waits[0].end_reason.as_deref(), Some("pr_checks_wait_ended"));
        assert_eq!(waits[0].expires_at, 1_060);
        assert_eq!(waits[0].granted_secs, 10);
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());
    }

    #[test]
    fn releasing_the_last_holder_in_the_same_second_cancels_without_writing_zero_granted() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let record = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&exec_id)
                    .reason("waiting on shared CI results")
                    .duration_secs(60)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert!(registry.release(&exec_id, record.holder_id, 1_000, "pr_checks_wait_ended"));
        assert!(registry.active(&exec_id, 1_000).is_none());
        assert_eq!(registry.total_granted_secs(&exec_id), 0);

        let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].state, boss_work_db::DurableWaitState::Cancelled);
        assert_eq!(waits[0].end_reason.as_deref(), Some("pr_checks_wait_ended"));
        assert_eq!(waits[0].expires_at, 1_060);
        assert!(waits[0].granted_secs >= 1);
        assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());
    }

    #[test]
    fn share_or_declare_fails_when_the_budget_cannot_cover_the_deadline() {
        let registry = WaitRegistry::new();
        let first = registry
            .declare("exec_a", "a".into(), None, WAIT_MAX_DURATION_SECS, 0)
            .unwrap();
        assert!(registry.release("exec_a", first.holder_id, 1, "done"));
        let second = registry
            .declare("exec_a", "b".into(), None, WAIT_MAX_DURATION_SECS, 1)
            .unwrap();
        assert!(registry.release("exec_a", second.holder_id, 2, "done"));
        let err = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id("exec_a")
                    .reason("waiting on shared CI results")
                    .duration_secs(1)
                    .now_epoch_secs(2)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap_err();
        assert!(matches!(err, WaitDeclareError::CapExhausted { .. }));
    }
    #[test]
    fn failed_extension_preserves_state_but_failed_release_drops_holder() {
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = WaitRegistry::with_work_db(db.clone());
        let record = registry.declare(&exec_id, "job".into(), None, 60, 1_000).unwrap();
        db.connect().unwrap().execute_batch(
            "CREATE TRIGGER reject_wait_update BEFORE UPDATE ON execution_declared_waits BEGIN SELECT RAISE(ABORT, 'injected wait write failure'); END;"
        ).unwrap();
        let result = registry.share_or_declare_with(
            DeclareWaitInput::builder()
                .execution_id(&exec_id)
                .reason("longer job")
                .duration_secs(120)
                .now_epoch_secs(1_000)
                .refund_unused(true)
                .build(),
        );
        assert!(matches!(result, Err(WaitDeclareError::Persistence(_))));
        let active = registry.active(&exec_id, 1_010).unwrap();
        assert_eq!(active.expires_at_epoch, 1_060);
        assert_eq!(active.holders, 1);
        assert_eq!(registry.total_granted_secs(&exec_id), 60);
        assert!(registry.release(&exec_id, record.holder_id, 1_010, "done"));
        assert!(registry.active(&exec_id, 1_010).is_none());
        assert!(!registry.release(&exec_id, record.holder_id, 1_010, "done"));
    }
    #[test]
    fn failed_release_writes_still_refund_unused_time() {
        for update_columns in ["", " OF state"] {
            let (_dir, db, exec_id) = seed_db_execution();
            let registry = WaitRegistry::with_work_db(db.clone());
            let holder = registry
                .share_or_declare_with(
                    DeclareWaitInput::builder()
                        .execution_id(&exec_id)
                        .reason("CI")
                        .duration_secs(60)
                        .now_epoch_secs(1_000)
                        .refund_unused(true)
                        .build(),
                )
                .unwrap();
            // Fail either the initial deadline write or the subsequent settlement.
            db.connect().unwrap().execute_batch(&format!(
                "CREATE TRIGGER reject_release BEFORE UPDATE{update_columns} ON execution_declared_waits BEGIN SELECT RAISE(ABORT, 'injected release failure'); END;"
            )).unwrap();
            assert!(registry.release(&exec_id, holder.holder_id, 1_010, "done"));
            assert!(registry.active(&exec_id, 1_010).is_none());
            assert_eq!(registry.total_granted_secs(&exec_id), 10);
            assert!(!registry.release(&exec_id, holder.holder_id, 1_010, "done"));
        }
    }

    #[test]
    fn wait_writes_leave_the_global_registry_available_to_readers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (_dir, db, exec_id) = seed_db_execution();
        let registry = Arc::new(WaitRegistry::with_work_db(db.clone()));
        let first = registry.declare(&exec_id, "job".into(), None, 60, 1_000).unwrap();
        let unlocked = Arc::new(AtomicBool::new(true));
        let writes = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&registry);
        db.connect().unwrap().update_hook(Some({
            let unlocked = unlocked.clone();
            let writes = writes.clone();
            move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                if table == "execution_declared_waits" {
                    let registry = weak.upgrade().unwrap();
                    unlocked.fetch_and(registry.inner.try_lock().is_ok(), Ordering::SeqCst);
                    writes.fetch_add(1, Ordering::SeqCst);
                }
            }
        }));
        let shared = registry
            .share_or_declare_with(
                DeclareWaitInput::builder()
                    .execution_id(&exec_id)
                    .reason("longer job")
                    .duration_secs(120)
                    .now_epoch_secs(1_000)
                    .refund_unused(true)
                    .build(),
            )
            .unwrap();
        assert!(registry.release(&exec_id, shared.holder_id, 1_010, "shared done"));
        assert!(registry.release(&exec_id, first.holder_id, 1_010, "job done"));
        assert!(writes.load(Ordering::SeqCst) >= 3);
        assert!(
            unlocked.load(Ordering::SeqCst),
            "SQLite writes must not hold the registry lock"
        );
    }
}
