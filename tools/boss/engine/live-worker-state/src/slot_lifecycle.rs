//! Slot registration (fresh spawn and re-adoption), release, and the
//! durable persona lease that follows a slot's occupant.

use boss_protocol::{LiveWorkerState, WorkItemBinding};

use super::{
    DriverSignalKind, DriverStartExpectation, LiveSpawnRouting, LiveWorkerStateRegistry, ReadoptionEvidence, SlotEntry,
    SlotMeta, revive_slot_entry,
};

impl LiveWorkerStateRegistry {
    pub fn release_persona_for_run(&self, run_id: &str) {
        let _lifecycle = self.lock_lifecycle();
        let registered = self
            .inner
            .lock()
            .expect("registry mutex poisoned")
            .values()
            .any(|entry| entry.state.run_id == run_id);
        if !registered {
            self.release_persona_locked(run_id);
        }
    }

    fn release_persona_locked(&self, run_id: &str) {
        #[cfg(any(test, feature = "test-support"))]
        self.notify_persona_boundary();
        if let Some(db) = &self.collaborators.persona_store
            && let Err(error) = db.release_persona(run_id)
        {
            tracing::error!(run_id, %error, "could not release durable persona lease");
        }
    }
    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, ()> {
        #[cfg(any(test, feature = "test-support"))]
        if matches!(
            self.serial.lifecycle.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) && let Some(waiter) = self.test_hooks.lifecycle_waiter.lock().unwrap().take()
        {
            let _ = waiter.send(());
        }
        self.serial.lifecycle.lock().expect("lifecycle mutex poisoned")
    }

    #[cfg(any(test, feature = "test-support"))]
    fn notify_persona_boundary(&self) {
        let hook = self.test_hooks.persona_boundary.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Stamp the initial state for a freshly-allocated slot. Activity
    /// is `Spawning` until the first hook arrives. Any prior entry
    /// for this slot is replaced — the previous worker has been
    /// released, so its terminal state isn't useful.
    ///
    /// `binding` is the work-item linkage for the run. Production
    /// dispatch always passes `Some`; in-process tests and any
    /// future direct-launch path that bypasses the work tables may
    /// pass `None`.
    ///
    /// Seeds `awaiting_input_capable` `true` (Claude's historical
    /// behaviour) — the ~30 existing test call sites in this crate rely on
    /// that default. Production spawn paths that resolve an actual driver
    /// must call [`Self::register_spawn_with_capabilities`] instead, so the
    /// capability travels with registration rather than depending on a
    /// second call that a future call site could forget.
    #[track_caller]
    pub fn register_spawn(
        &self,
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
    ) {
        self.register_spawn_with_capabilities(
            slot_id,
            run_id,
            model,
            shell_pid,
            binding,
            true,
            LiveSpawnRouting::none(),
        );
    }

    /// Same as [`Self::register_spawn`], but takes `awaiting_input_capable`
    /// directly instead of seeding `true` and relying on a follow-up
    /// [`Self::set_awaiting_input_capable`] call. Production spawn sites
    /// that resolve a real driver should call this: it closes the
    /// fail-open gap where a spawn site that registers a slot but forgets
    /// the setter would silently default to "trust `Notification`", and it
    /// removes the window between the two calls where a concurrently
    /// delivered hook event would be evaluated against that stale default.
    ///
    /// `routing` carries the attributed worker pool (`"main"` /
    /// `"automation"` / `"review"`) and the execution kind
    /// (`"task_implementation"`, …). Production dispatch always passes
    /// both so `bossctl agents list` can render them without joining the
    /// execution table; tests may leave them `None` via
    /// [`LiveSpawnRouting::none`].
    ///
    /// Arity is one over clippy's default: the six spawn-identity args
    /// (slot/run/model/pid/binding/capability) predate this method's
    /// routing stamp, and collapsing them further would obscure the
    /// call site. Routing is already a struct to absorb pool + kind.
    ///
    /// Registration is traced, mirroring [`Self::release_slot`]'s removal
    /// trace. This registry is the *only* thing `bossctl agents list`
    /// renders, so "was this run ever listed, and for how long?" is a
    /// question operators ask of the engine trace after the fact. Removal
    /// was already greppable; registration was not, so the trace could
    /// show a slot being cleared with no record that it was ever occupied
    /// — and a run that never appeared in `agents list` was
    /// indistinguishable from one that appeared and was cleared
    /// milliseconds later. `#[track_caller]` names the spawn path
    /// (production dispatch vs. the remote-worker lazy registration)
    /// without threading a reason through every call site. The line is
    /// emitted *after* the insert, as `release_slot` emits its own after
    /// the removal, so the timestamps of the two halves are comparable.
    ///
    /// Displacing an existing entry additionally logs a `warn`: that is
    /// the prior run's last moment of visibility, and it happens with no
    /// `release_slot` to pair against.
    #[allow(clippy::too_many_arguments)]
    #[track_caller]
    pub fn register_spawn_with_capabilities(
        &self,
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
        awaiting_input_capable: bool,
        routing: LiveSpawnRouting,
    ) {
        let _lifecycle = self.lock_lifecycle();
        self.register_spawn_locked(
            slot_id,
            run_id,
            model,
            shell_pid,
            binding,
            awaiting_input_capable,
            routing,
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[track_caller]
    fn register_spawn_locked(
        &self,
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
        awaiting_input_capable: bool,
        routing: LiveSpawnRouting,
    ) {
        let caller = std::panic::Location::caller();
        let mut state = LiveWorkerState::new_spawning_with_routing_and_hosting(
            slot_id,
            run_id,
            model,
            shell_pid,
            binding,
            routing.pool,
            routing.kind,
            routing.tmux_hosted,
        );
        state.apply_metadata(routing.metadata);
        state.driver = routing.driver;
        // Persona DB work stays outside the registry lock: dispatch holds the
        // DB connection while calling `is_run_live`, so the reverse order
        // could deadlock.
        #[cfg(any(test, feature = "test-support"))]
        self.notify_persona_boundary();
        if let Some(db) = &self.collaborators.persona_store {
            match db.lease_persona_for_execution(&state.run_id) {
                Ok(name) => state.name = name,
                Err(error) => {
                    tracing::warn!(run_id = %state.run_id, %error, "could not load persona; using execution identity")
                }
            }
        }
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        // Copy what the trace line needs before `state` is moved into the
        // map. The line itself is emitted *after* the mutation, mirroring
        // `release_slot` — the two halves are meant to be diffed by
        // timestamp for a run id, so each must be stamped at the point its
        // own mutation actually lands, not before.
        let run_id = state.run_id.clone();
        let model = state.model.clone();
        let pool = state.pool.clone();
        let kind = state.kind.clone();
        let work_item_id = state.work_item_id.clone();

        // The whole entry — wire state and engine bookkeeping alike — is
        // replaced in one `insert`. A recycled slot therefore cannot
        // inherit *any* of the previous occupant's metadata. That is
        // hygiene for `progress_fidelity` (a fresh occupant defaults to
        // `Rich` until the spawn flow declares a tier) and load-bearing
        // for `driver_signal_at`: a slot whose prior run had a healthy
        // driver must never vouch for a new run whose driver never
        // exec'd, which is precisely the "one process stands in for
        // another" confusion that signal exists to remove.
        let mut meta = SlotMeta::builder()
            .spawned_at(boss_engine_utils::epoch_time::now_epoch_secs())
            .awaiting_input_capable(awaiting_input_capable)
            .restores_backgrounded_yields(routing.restores_backgrounded_yields)
            .build();
        // Hand over hooks that arrived between CLI launch and now, under the
        // same `inner` lock as the insert so a concurrent hook either lands
        // in the pending buffer before this drain or sees the new entry.
        let pending = self
            .pending_hooks
            .lock()
            .expect("pending hooks mutex poisoned")
            .remove(&run_id);
        if let Some(pending) = pending {
            if pending.driver_signal_at.is_some() {
                tracing::info!(
                    slot_id,
                    run_id = %run_id,
                    "driver-start verified: hook received before live-state registration",
                );
            }
            meta.driver_signal_at = pending.driver_signal_at;
            meta.prompt_accepted_at = pending.prompt_accepted_at;
            meta.first_hook_event = pending.first_hook_event;
        }
        let displaced = guard
            .insert(slot_id, SlotEntry { state, meta })
            .map(|prior| prior.state);
        drop(guard);

        tracing::info!(
            slot_id,
            run_id = %run_id,
            model = %model,
            shell_pid,
            pool = pool.as_deref().unwrap_or("-"),
            kind = kind.as_deref().unwrap_or("-"),
            work_item_id = work_item_id.as_deref().unwrap_or("-"),
            awaiting_input_capable,
            replaced_run_id = displaced.as_ref().map(|prior| prior.run_id.as_str()).unwrap_or("-"),
            registered_by = %caller,
            "live-state registry: slot entry registered; run is now visible to `bossctl agents list`",
        );

        // A slot re-registered without an intervening `release_slot` is an
        // engine bookkeeping desync (and what `EngineToAppError::SlotBusy`
        // reports when the app's viewer disagrees). The prior
        // run silently disappears from `agents list` here, so without this
        // line the trace would carry two `registered` events and one
        // `cleared` for the same slot, and diffing the pair for the
        // displaced run id would give the wrong answer.
        if let Some(prior) = displaced {
            // The displaced run's lease would otherwise stay active forever
            // (a same-run re-registration keeps its lease).
            if prior.run_id != run_id {
                self.release_persona_locked(&prior.run_id);
            }
            tracing::warn!(
                slot_id,
                run_id = %prior.run_id,
                activity = prior.activity.as_str(),
                shell_pid = prior.shell_pid,
                replaced_by_run_id = %run_id,
                registered_by = %caller,
                "live-state registry: registration displaced a live entry without a release_slot; \
                 the prior run's visibility in `bossctl agents list` ends here",
            );
        }
    }

    /// Register a slot for a worker that was **already running** before
    /// the engine re-established tracking for it.
    ///
    /// Same registration as [`Self::register_spawn_with_capabilities`],
    /// plus the three things re-adoption must not get wrong:
    ///
    /// 1. The entry is marked [`DriverStartExpectation::Readopted`], so
    ///    the pid-less tmux-invariant diagnostic does not treat a missing
    ///    pane pid as illegal, and `spawned_at` starts a fresh driver-start
    ///    grace window. The driver-start timeout still applies: a
    ///    shell-only re-adoption must time out unless a real driver signal
    ///    was observed.
    /// 2. When the re-adoption was triggered by a worker hook
    ///    ([`ReadoptionEvidence::DriverHook`]) the driver signal is
    ///    recorded, because that hook *is* driver-originated proof and
    ///    discarding real evidence is never the safe default. A pid-only
    ///    trigger ([`ReadoptionEvidence::LiveShellPid`]) records nothing:
    ///    a live shell says nothing about the driver.
    /// 3. Re-adopting the slot's current run is a reconciliation observation,
    ///    not registration: it retains every [`LiveWorkerState`] field and
    ///    `spawned_at`, while (re)asserting the readopted driver-start
    ///    expectation. Full registration below applies only when the slot's
    ///    occupant genuinely changes. A positive observed shell pid repairs a
    ///    provisional or stale stored pid; a zero observation never clobbers a
    ///    known pid.
    ///
    /// Exists as its own method rather than a flag on the spawn
    /// registration so the marking cannot be forgotten by a caller that
    /// registers and then returns — the failure direction of forgetting it
    /// is a live worker being killed.
    #[allow(clippy::too_many_arguments)]
    #[track_caller]
    pub fn register_readoption(
        &self,
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
        awaiting_input_capable: bool,
        routing: LiveSpawnRouting,
        evidence: ReadoptionEvidence,
    ) {
        let _lifecycle = self.lock_lifecycle();
        let run_id = run_id.into();
        // A prior DB failure may have left a placeholder name: look the persona
        // up outside the registry lock, then revalidate before patching.
        let needs_name_repair = self.collaborators.persona_store.is_some()
            && self
                .inner
                .lock()
                .expect("registry mutex poisoned")
                .get(&slot_id)
                .is_some_and(|entry| {
                    entry.state.run_id == run_id && entry.state.name == boss_protocol::placeholder_worker_name(&run_id)
                });
        let repaired_name = match (needs_name_repair, &self.collaborators.persona_store) {
            (true, Some(db)) => match db.lease_persona_for_execution(&run_id) {
                Ok(name) => Some(name),
                Err(error) => {
                    tracing::warn!(slot_id, run_id = %run_id, %error, "re-adoption could not repair placeholder persona name");
                    None
                }
            },
            _ => None,
        };
        let (retained_existing_state, repaired_shell_pid) = {
            let mut guard = self.inner.lock().expect("registry mutex poisoned");
            match guard.get_mut(&slot_id) {
                Some(entry) if entry.state.run_id == run_id => {
                    if let Some(name) = repaired_name
                        && entry.state.name == boss_protocol::placeholder_worker_name(&run_id)
                    {
                        entry.state.name = name;
                    }
                    // The worker already owns this slot. Re-adoption is a
                    // reconciliation observation, not a new spawn, so retain
                    // every live-state field (including an operator hold) rather
                    // than replacing it with the freshly-spawned fiction.
                    entry.meta.driver_start_expectation = DriverStartExpectation::Readopted;
                    entry.meta.restores_backgrounded_yields |= routing.restores_backgrounded_yields;
                    // Backfill (never overwrite) metadata the retained state
                    // lacks, so a worker first registered without it still
                    // gains type/project/host/start once a path can supply it.
                    let state = &mut entry.state;
                    let supplied = routing.metadata.clone();
                    state.agent_type = state.agent_type.take().or(supplied.agent_type);
                    state.project_id = state.project_id.take().or(supplied.project_id);
                    state.project_name = state.project_name.take().or(supplied.project_name);
                    state.host_id = state.host_id.take().or(supplied.host_id);
                    state.started_at = state.started_at.take().or(supplied.started_at);
                    state.product_id = state.product_id.take().or(supplied.product_id);
                    state.product_name = state.product_name.take().or(supplied.product_name);
                    state.owning_work_item_id = state.owning_work_item_id.take().or(supplied.owning_work_item_id);
                    state.owning_work_item_title =
                        state.owning_work_item_title.take().or(supplied.owning_work_item_title);
                    state.work_item_short_id = state.work_item_short_id.take().or(supplied.work_item_short_id);
                    state.pr_url = state.pr_url.take().or(supplied.pr_url);
                    state.driver = state.driver.take().or(routing.driver.clone());
                    let repaired_shell_pid = (shell_pid > 0 && shell_pid != entry.state.shell_pid).then(|| {
                        let previous_shell_pid = entry.state.shell_pid;
                        entry.state.shell_pid = shell_pid;
                        previous_shell_pid
                    });
                    // Same-run re-adoption is proof the worker survived an inferred
                    // or confirmed death. Clear the fence and restore activity from
                    // the in-memory semantic checkpoint; ordinary hooks cannot.
                    if entry.meta.observed_dead || entry.meta.inferred_terminated {
                        revive_slot_entry(entry);
                    }
                    (true, repaired_shell_pid)
                }
                _ => (false, None),
            }
        };
        if retained_existing_state {
            if evidence == ReadoptionEvidence::DriverHook {
                self.record_driver_signal(&run_id, DriverSignalKind::HookEvent);
            }
            if let Some(previous_shell_pid) = repaired_shell_pid {
                tracing::info!(
                    slot_id,
                    run_id = %run_id,
                    previous_shell_pid,
                    shell_pid,
                    "live-state registry: re-adoption repaired the retained shell pid",
                );
            }
            tracing::info!(
                slot_id,
                run_id = %run_id,
                evidence = ?evidence,
                "live-state registry: re-adoption found the same run already tracked; retained its live state",
            );
            return;
        }
        self.register_spawn_locked(
            slot_id,
            run_id.clone(),
            model,
            shell_pid,
            binding,
            awaiting_input_capable,
            routing,
        );
        {
            let mut guard = self.inner.lock().expect("registry mutex poisoned");
            if let Some(entry) = guard.get_mut(&slot_id) {
                entry.meta.driver_start_expectation = DriverStartExpectation::Readopted;
            }
        }
        if evidence == ReadoptionEvidence::DriverHook {
            self.record_driver_signal(&run_id, DriverSignalKind::HookEvent);
        }
        tracing::info!(
            slot_id,
            run_id = %run_id,
            evidence = ?evidence,
            "live-state registry: slot re-adopted for an already-running worker; \
             driver-start verification still applies and starts a fresh grace window",
        );
    }

    /// Drop the entry for `slot_id`. Called when the engine releases
    /// a pane (slot is recycled).
    ///
    /// Removal is traced. Dropping an entry is not merely bookkeeping: a
    /// slot with no live-tracked run becomes a husk candidate, and
    /// `husk_pane_sweep` kills that pane's process one pass later. There
    /// was previously no trace event on removal, so when live workers were
    /// killed the clearing call site was invisible in the logs and the
    /// mechanism could not be identified from a production incident.
    /// `#[track_caller]` records which caller cleared it without requiring
    /// every call site to thread a reason through.
    #[track_caller]
    pub fn release_slot(&self, slot_id: u8) {
        let _lifecycle = self.lock_lifecycle();
        let caller = std::panic::Location::caller();
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        // One `remove` drops the slot's entire footprint — wire state and
        // every piece of engine bookkeeping — so no field can outlive the
        // occupant it describes.
        let removed = guard.remove(&slot_id).map(|entry| entry.state);
        drop(guard);
        if let Some(state) = &removed {
            self.release_persona_locked(&state.run_id);
        }

        match removed {
            Some(state) => tracing::info!(
                slot_id,
                run_id = %state.run_id,
                activity = state.activity.as_str(),
                last_event_at = ?state.last_event_at,
                current_tool = ?state.current_tool,
                shell_pid = state.shell_pid,
                cleared_by = %caller,
                "live-state registry: slot entry cleared; slot is now a husk candidate",
            ),
            None => tracing::debug!(
                slot_id,
                cleared_by = %caller,
                "live-state registry: release_slot on a slot with no entry (no-op)",
            ),
        }
    }

    /// Drop the live-state entry belonging to `run_id`, whichever slot it
    /// currently occupies. Returns the slot id that was released, or
    /// `None` if no live entry matches `run_id` (already released, or
    /// never registered — a benign no-op).
    ///
    /// For callers that only know the run id, not the slot — e.g.
    /// `TransientRecoveryReaper::reap_worker` after `release_worker_pane`
    /// found no run→slot mapping (its `NoLiveWorker` and untracked-viewer
    /// arms skip [`Self::release_slot`]). Left alone, that shape strands both the
    /// pool claim and this live-state entry: an entry still backing the
    /// claim is exactly what `pool_claim_sweep` skips by design, so
    /// nothing else ever reconciles it. Dropping the entry here clears
    /// that gate.
    #[track_caller]
    pub fn release_slot_for_run(&self, run_id: &str) -> Option<u8> {
        let _lifecycle = self.lock_lifecycle();
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let slot_id = guard.values().find(|entry| entry.state.run_id == run_id)?.state.slot_id;
        guard.remove(&slot_id);
        drop(guard);
        self.release_persona_locked(run_id);
        tracing::info!(slot_id, run_id, cleared_by = %std::panic::Location::caller(), "live-state registry: matching run entry cleared");
        Some(slot_id)
    }
}
