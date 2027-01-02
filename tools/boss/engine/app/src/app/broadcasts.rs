//! Topic broadcasts pushed to subscribed frontends.
//!
//! Each helper snapshots a piece of engine state and publishes it on its
//! topic so subscribers re-render without polling. Called from wherever the
//! underlying state changes (the events-socket consumer, the spawn flow, the
//! GitHub auth forwarder, the health-affecting RPC handlers).
//!
//! Split out of `app.rs`; pure structural move — no behavioural change.

use super::*;
use boss_engine_callback_loops as callbacks;
use boss_engine_storage_values::attention_kinds::HUNG_WORKER_ATTENTION_KIND;

pub(super) type HungWorkerSnapshot = std::collections::HashMap<String, (String, Option<String>)>;

impl ServerState {
    /// One liveness pass for both the timer and explicit rechecks. The shared
    /// snapshot keeps persisted attention transitions consistent across callers.
    pub(super) async fn refresh_worker_liveness(self: &Arc<Self>) -> Result<bool, tokio::task::JoinError> {
        self.refresh_worker_liveness_at(boss_engine_utils::epoch_time::now_epoch_secs())
            .await
    }

    pub(super) async fn refresh_worker_liveness_at(
        self: &Arc<Self>,
        now_epoch_secs: i64,
    ) -> Result<bool, tokio::task::JoinError> {
        self.resume_expired_waits(now_epoch_secs).await;
        let server = Arc::clone(self);
        let hung_result = callbacks::spawn_blocking(move || {
            let mut previous = match server.hung_workers.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    tracing::warn!("hung worker snapshot mutex was poisoned; resetting snapshot");
                    let mut guard = poisoned.into_inner();
                    guard.clear();
                    server.hung_workers.clear_poison();
                    guard
                }
            };
            let changed = server.refresh_hung_workers(&mut previous);
            let plan = server.plan_hung_wait_probes(&previous, now_epoch_secs);
            (changed, plan)
        })
        .await;
        let hung_result = match hung_result {
            Ok((changed, plan)) => {
                for (run, item, since) in plan.to_probe {
                    self.probe_hung_worker(&run, &item, &since).await;
                }
                let mut escalated_any = false;
                for escalation in plan.to_escalate {
                    if self.escalate_hung_probe_failures(&escalation, now_epoch_secs).await {
                        escalated_any = true;
                    }
                }
                Ok(changed || escalated_any)
            }
            Err(error) => Err(error),
        };
        self.sweep_waits_and_combine_liveness(hung_result).await
    }

    pub(super) async fn sweep_waits_and_combine_liveness(
        self: &Arc<Self>,
        hung_result: Result<bool, tokio::task::JoinError>,
    ) -> Result<bool, tokio::task::JoinError> {
        let wait_changed = boss_engine_runtime::awaiting_input_status::sweep_declared_waits(
            &self.live_worker_states,
            &self.work_db,
            &self.publisher,
            &self.live_status_manager,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .await;
        match hung_result {
            Ok(hung_changed) => Ok(hung_changed || !wait_changed.is_empty()),
            Err(error) => {
                tracing::warn!(%error, "hung worker refresh task failed; declared-wait sweep still ran");
                if !wait_changed.is_empty() {
                    self.broadcast_live_worker_states().await;
                }
                Err(error)
            }
        }
    }

    /// Reconcile warning transitions without changing execution or tool state.
    pub(super) fn refresh_hung_workers(
        &self,
        previous: &mut std::collections::HashMap<String, (String, Option<String>)>,
    ) -> bool {
        let current: std::collections::HashMap<_, _> = self
            .refresh_background_task_verdicts()
            .into_iter()
            .filter_map(|state| Some((state.run_id, (state.work_item_id?, state.hung_since))))
            .collect();
        for (run, (_, since)) in &current {
            if since.is_none() {
                self.drain_pending_probes_matching(
                    run,
                    ProbeDeliveryState::Dropped,
                    "suppressed: no current hung verdict; this does not confirm worker resumption",
                    |probe| matches!(probe.origin, super::probes::ProbeOrigin::HungWait),
                );
            }
        }
        let mut changed = *previous != current;
        let mut persisted = true;
        // Persisted warnings outlive this cache. Protect executions still awaiting
        // adoption, then reconcile warnings even when both snapshots are empty.
        let open = self
            .work_db
            .list_open_attention_items_of_kind(HUNG_WORKER_ATTENTION_KIND);
        let adopting = self.work_db.list_in_flight_executions();
        let (open, adopting) = match (open, adopting) {
            (Ok(open), Ok(adopting)) => (open, adopting),
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(?error, "failed to load persisted hung warnings");
                return false;
            }
        };
        let mut hung = std::collections::HashMap::new();
        for (run, (item, since)) in &current {
            if let Some(since) = since {
                let owner = self.work_db.owning_work_item_id(item);
                // Stable selection avoids rewriting an owner's warning as siblings
                // change iteration order.
                let candidate = (since, run);
                let selected = hung.entry(owner).or_insert(candidate);
                if candidate < *selected {
                    *selected = candidate;
                }
            }
        }
        for attention in &open {
            let Some(owner) = &attention.work_item_id else { continue };
            let pending = adopting.iter().any(|execution| {
                !current.contains_key(&execution.id)
                    && self.work_db.owning_work_item_id(&execution.work_item_id) == *owner
            });
            if !hung.contains_key(owner) && !pending {
                match self
                    .work_db
                    .resolve_external_tracker_attention(owner, HUNG_WORKER_ATTENTION_KIND)
                {
                    Ok(_) => changed = true,
                    Err(error) => {
                        persisted = false;
                        tracing::warn!(?error, "failed to resolve hung warning");
                    }
                }
            }
        }
        for (owner, (since, run)) in hung {
            // Dismissal lasts for the owner's continuous hung episode.
            // An empty restart cache still reconciles persisted warnings.
            if previous
                .values()
                .any(|(item, since)| since.is_some() && self.work_db.owning_work_item_id(item) == owner)
            {
                continue;
            }
            let body = format!(
                "Driver has made no observable progress since {since}, with no blocking tool poll or declared wait, either while awaiting model output or with a tool call open past its limit. This is a suspected hang, not a confirmed failure: provider retries can recover. Inspect the worker and interrupt or restart it if needed. Boss has not killed it. Execution: `{run}`."
            );
            match self.work_db.upsert_refreshing_work_item_attention_for_execution(
                &owner,
                run,
                HUNG_WORKER_ATTENTION_KIND,
                "Worker hung; inspect or restart",
                &body,
            ) {
                Ok(_) => changed = true,
                Err(error) => {
                    persisted = false;
                    tracing::warn!(?error, "failed to raise hung warning");
                }
            }
        }
        if persisted {
            *previous = current;
        }
        changed
    }

    /// Snapshot of every allocated worker slot's live runtime state.
    ///
    /// Performs no database, filesystem or process probing: the native
    /// background-task verdict that suppresses hang detection is the one the
    /// periodic [`Self::refresh_hung_workers`] tick last computed off the async
    /// runtime, so the hook-driven broadcasts stay lightweight.
    pub fn live_worker_states_snapshot(&self) -> Vec<boss_protocol::LiveWorkerState> {
        let agy_live_background = self.background_tasks.agy_live_runs();
        self.build_live_worker_states(|run_id| agy_live_background.contains(run_id))
    }

    /// Build the snapshot, asking `has_agy_background_task(run_id)` whether
    /// each run is an Antigravity run covered by a still-running native
    /// background task (only Antigravity suppresses hang detection on working
    /// runs via `has_blocking_tool_poll`).
    fn build_live_worker_states(
        &self,
        mut has_agy_background_task: impl FnMut(&str) -> bool,
    ) -> Vec<boss_protocol::LiveWorkerState> {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut states = self.live_worker_states.snapshot();
        for state in &mut states {
            let in_turn = self
                .live_worker_states
                .semantic_progress_for_slot(state.slot_id)
                .is_some_and(|progress| {
                    progress.turn_condition
                        == boss_engine_live_worker_state::semantic_progress::SemanticTurnCondition::InTurn
                });
            if state.activity == boss_protocol::WorkerActivity::WaitOverdue {
                if let Some(wait) = self.wait_registry.lapsed_record(&state.run_id, now) {
                    state.wait_reason = Some(wait.reason);
                    state.wait_expires_at =
                        Some(boss_engine_utils::iso8601::format_epoch_iso8601(wait.expires_at_epoch));
                }
            } else if let Some(wait) = self.wait_registry.active(&state.run_id, now)
                && !in_turn
            {
                state.wait_reason = Some(wait.reason);
                state.wait_expires_at = Some(boss_engine_utils::iso8601::format_epoch_iso8601(wait.expires_at_epoch));
                // An unexpired declared wait means the worker is waiting on a
                // job, not on the owner. The hook-derived `WaitingForInput`
                // activity (and its "awaiting input" subtitle) would make the
                // owner look needed, so report WaitingOnWork consistently with the registry.
                // A prompt raised mid-turn, before the turn that declared the
                // wait ended, is still a real ask of the owner.
                let turn_ended = self
                    .live_worker_states
                    .last_stop_ingress_seq(state.slot_id)
                    .is_some_and(|stop| wait.declared_after_seq.is_none_or(|declared| stop > declared));
                if turn_ended
                    && state.activity == boss_protocol::WorkerActivity::WaitingForInput
                    && !self.live_worker_states.has_blocking_prompt(state.slot_id)
                {
                    state.activity = boss_protocol::WorkerActivity::WaitingOnWork;
                    if state.live_status.as_deref() == Some(boss_engine_runtime::live_status::AWAITING_INPUT_LITERAL) {
                        state.live_status = Some(boss_engine_runtime::live_status::WAITING_ON_WORK_LITERAL.into());
                    }
                }
            }
        }
        for state in &mut states {
            state.hung_since = self.worker_hung_since(state, has_agy_background_task(&state.run_id), now);
        }
        super::worker_conversation::apply_feed_switch(self, &mut states);
        states
    }

    /// Shared by snapshot rendering and ingress deduplication: progress can
    /// clear this derived warning without changing any raw display field.
    pub(super) fn worker_hung_since(
        &self,
        state: &boss_protocol::LiveWorkerState,
        has_live_background_task: bool,
        now: i64,
    ) -> Option<String> {
        let checkpoint = self.live_worker_states.semantic_progress_for_slot(state.slot_id);
        if !self.feature_flags.is_enabled("bounded_tool_hang_probe")
            && self.live_worker_states.has_backgrounded_call(state.slot_id)
            && self.background_tasks.has_scanned_run(&state.run_id)
        {
            return None;
        }
        let fidelity = self.live_worker_states.progress_fidelity_for_slot(state.slot_id);
        let signals = boss_engine_runtime::hung_worker::HungSignals {
            held: self.hold_registry.is_held(&state.run_id),
            has_active_wait: self.wait_registry.active(&state.run_id, now).is_some(),
            has_blocking_tool_poll: has_live_background_task,
            tool_completed_since_prompt: self.live_worker_states.tool_completed_since_prompt(state.slot_id),
            bound_open_tools: self.feature_flags.is_enabled("bounded_tool_hang_probe"),
        };
        boss_engine_runtime::hung_worker::hung_since(state, checkpoint.as_ref(), fidelity, signals, now)
    }

    /// Recompute which runs have a live native background task and publish the
    /// verdicts for [`Self::live_worker_states_snapshot`]. Blocking: it reads
    /// SQLite and transcript files, so callers run it off the async runtime.
    fn refresh_background_task_verdicts(&self) -> Vec<boss_protocol::LiveWorkerState> {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut live = std::collections::HashSet::new();
        let mut agy_live = std::collections::HashSet::new();
        let states = self.build_live_worker_states(|run_id| {
            let verdict = self.live_background_task_is_agy(run_id, now);
            self.record_backgrounded_tools(run_id);
            if let Some(is_agy) = verdict {
                live.insert(run_id.to_owned());
                if is_agy {
                    agy_live.insert(run_id.to_owned());
                }
            }
            verdict == Some(true)
        });
        self.background_tasks.replace_live_runs(live);
        self.background_tasks.replace_agy_live_runs(agy_live);
        states
    }

    /// Record calls the polled transcript shows in the background as yielded,
    /// so their missing `PostToolUse` cannot hold the worker in flight.
    fn record_backgrounded_tools(&self, execution_id: &str) {
        if !self.feature_flags.is_enabled("bounded_tool_hang_probe") {
            return;
        }
        let launches = self.background_tasks.running_launches(execution_id);
        let Some((slot_id, condition)) = self.live_worker_states.mark_tools_backgrounded(execution_id, &launches)
        else {
            return;
        };
        tracing::info!(execution_id, slot_id, ?condition, "tool call moved to the background");
        // Capture under the persist lock, then wait after releasing it so an
        // engine restart restores the call as yielded. Enqueue-only left a
        // window where the durable column was still empty.
        let pending = self
            .live_worker_states
            .with_semantic_progress(slot_id, execution_id, |checkpoint| {
                checkpoint.map(|checkpoint| {
                    self.work_db
                        .enqueue_record_semantic_checkpoint(execution_id, &checkpoint)
                })
            });
        super::worker_events::finish_semantic_progress(execution_id, pending);
    }

    pub(super) fn has_live_background_task(&self, execution_id: &str, now: i64) -> bool {
        self.live_background_task_is_agy(execution_id, now).is_some()
    }

    /// Returns `Some(true)` for a live Antigravity background task,
    /// `Some(false)` for a live Claude/Codex background task, and `None`
    /// when no live task is found.
    fn live_background_task_is_agy(&self, execution_id: &str, now: i64) -> Option<bool> {
        use boss_engine_completion::background_task::BackgroundTaskLiveness;

        let driver =
            boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, execution_id)?;
        let native = self
            .feature_flags
            .is_enabled(boss_engine_completion::parked_activity::FLAG);
        let mut is_agy = false;
        let live = background_task_for_driver(driver.as_ref(), native, |harness| {
            is_agy = harness == boss_engine_driver::background_tasks::BackgroundTaskHarness::Antigravity;
            let transcript_path = self
                .transcript_path_cache
                .get(execution_id)
                .or_else(|| self.work_db.transcript_path_for_execution(execution_id).ok().flatten());
            let Some(transcript_path) = transcript_path else {
                return false;
            };
            let containment_root = match driver.transcript_containment_root(execution_id) {
                Ok(root) => root,
                Err(error) => {
                    if self.background_tasks.first_warning(execution_id) {
                        tracing::warn!(execution_id, %error, "native transcript containment check failed");
                    }
                    return false;
                }
            };
            self.background_tasks.poll_with_probe(
                execution_id,
                harness,
                std::path::Path::new(&transcript_path),
                containment_root.as_deref(),
                now,
                || match self
                    .live_worker_states
                    .snapshot()
                    .into_iter()
                    .find(|state| state.run_id == execution_id)
                {
                    Some(state) if state.slot_id >= boss_engine_runtime::worker_registry::REMOTE_SLOT_BASE => {
                        BackgroundTaskLiveness::Unknown
                    }
                    state => match state.map(|state| state.shell_pid) {
                        Some(pid) if pid > 0 && super::process_signals::pid_is_alive(pid as libc::pid_t) => {
                            BackgroundTaskLiveness::Alive
                        }
                        // Only a dead worker is positive evidence the task is gone. A
                        // live process whose task is quiet stays covered until the
                        // per-task horizon expires.
                        Some(pid) if pid > 0 => BackgroundTaskLiveness::Exited,
                        _ => BackgroundTaskLiveness::Unknown,
                    },
                },
            )
        });
        live.then_some(is_agy)
    }

    /// Push the current GitHub OAuth auth state on the `github.auth` topic.
    /// Called by the auth forwarder on every state transition so subscribed
    /// frontends re-render the issue-sync "GitHub account" section as the
    /// device flow advances. The DTO is display-safe — the token and the
    /// private device code never appear in it.
    pub async fn broadcast_github_auth_state(&self, state: GitHubAuthStateDto) {
        let envelope = FrontendEventEnvelope::push(FrontendEvent::GitHubAuthState { state });
        self.topic_broker.publish(TOPIC_GITHUB_AUTH, envelope).await;
    }

    /// Push the current engine-health snapshot on the `engine.health` topic.
    /// Called whenever health-affecting state changes (dispatch pause/resume,
    /// etc.) so subscribed frontends update the health banner without polling
    /// or restarting.
    pub async fn broadcast_engine_health(self: &Arc<Self>) {
        let post_start = match self.read_post_start_streaks().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(?error, "failed to read post-start streaks for health broadcast");
                return;
            }
        };
        self.broadcast_engine_health_with_post_start(&post_start).await;
    }

    /// Broadcast health using the availability snapshot the caller already
    /// read, keeping one availability refresh to one Bedrock spend read.
    pub(super) async fn broadcast_engine_health_with_availability(
        self: &Arc<Self>,
        availability: &boss_work_db::DriverAvailability,
    ) {
        let post_start = match self.read_post_start_streaks().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(?error, "failed to read post-start streaks for health broadcast");
                return;
            }
        };
        self.broadcast_engine_health_with_post_start_and_availability(&post_start, Some(availability))
            .await;
    }

    pub(super) async fn read_post_start_streaks(&self) -> anyhow::Result<Vec<boss_protocol::SpawnFailureStreak>> {
        let db = Arc::clone(&self.work_db);
        callbacks::spawn_blocking(move || db.active_post_start_failure_streaks()).await?
    }

    async fn broadcast_engine_health_with_post_start(
        self: &Arc<Self>,
        post_start: &[boss_protocol::SpawnFailureStreak],
    ) {
        self.broadcast_engine_health_with_post_start_and_availability(post_start, None)
            .await;
    }

    async fn broadcast_engine_health_with_post_start_and_availability(
        self: &Arc<Self>,
        post_start: &[boss_protocol::SpawnFailureStreak],
        availability: Option<&boss_work_db::DriverAvailability>,
    ) {
        let report = super::handler_helpers::build_engine_health_report_with_post_start_and_availability(
            self,
            post_start,
            availability,
        );
        let envelope = FrontendEventEnvelope::push(FrontendEvent::EngineHealthResult { report });
        self.topic_broker.publish(TOPIC_ENGINE_HEALTH, envelope).await;
    }

    /// Push a fresh engine-health snapshot on every dispatch- or
    /// automation-pause transition, whatever caused it.
    ///
    /// This is the single seam that keeps the app's pause banner honest.
    /// It deliberately subscribes to
    /// [`ExecutionCoordinator::subscribe_pause_state`](
    /// boss_engine_dispatch::coordinator::ExecutionCoordinator::subscribe_pause_state) —
    /// the pause-state *transition* — rather than being called by each
    /// pauser: every pauser, the `Set*Paused` RPC handlers, the
    /// spawn-capability circuit breaker, and any future programmatic one,
    /// pushes a fresh health snapshot through here without knowing this
    /// exists. A pause that only reached the CLI would leave the app's
    /// banner silently stale.
    ///
    /// The app's connect-time `get_engine_health` still covers the
    /// start-into-a-pause case — this task is purely about transitions
    /// observed by an already-running app. Nothing polls: the loop is
    /// parked in `changed()` until a transition happens.
    ///
    /// Supervised, so a panic inside the loop restarts it with a fresh
    /// subscription instead of silently ending pause pushes for the
    /// lifetime of the engine. Each (re)start broadcasts once before
    /// waiting, which is the reconcile pass `spawn_supervised` subscribers
    /// owe: it closes the gap where a transition landed while a prior
    /// attempt was between panic and restart.
    pub fn spawn_pause_state_health_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let callback_state = weak_state.clone();
        callbacks::spawn_custom(
            callbacks::Supervised("engine_pause_state_health"),
            callbacks::RegistrationSpec::new(
                "engine_pause_state_health",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            true,
            move |changed| {
                let weak_state = callback_state.clone();
                async move {
                    if let Some(state) = weak_state.upgrade() {
                        state.broadcast_engine_health().await;
                        if changed {
                            state.republish_queued_dispatch_if_changed().await;
                        }
                    }
                }
            },
            move |callback| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let mut pause_changes = state.execution_coordinator.subscribe_pause_state();
                    callback.invoke(false).await;
                    drop(state);
                    while pause_changes.changed().await.is_ok() {
                        // Re-read authoritative state through a fresh upgrade so
                        // this task never keeps the `ServerState` alive past
                        // engine shutdown.
                        let Some(state) = weak_state.upgrade() else {
                            return;
                        };
                        tracing::debug!(
                            dispatch_paused = state.execution_coordinator.is_dispatch_paused(),
                            automation_paused = state.execution_coordinator.is_automation_paused(),
                            "pause state changed — broadcasting engine health to subscribed frontends",
                        );
                        callback.invoke(true).await;
                        drop(state);
                    }
                    // The sender lives inside the coordinator, which lives
                    // inside `ServerState`; `changed()` therefore only errors
                    // once the engine is tearing down. Log it rather than
                    // exiting silently so a future refactor that drops the
                    // coordinator early is observable instead of quietly
                    // ending pause pushes.
                    tracing::warn!(
                        "pause-state broadcaster: notifier closed, subscription ended; \
                     pause transitions will no longer push engine health",
                    );
                }
            },
        )
    }

    /// Push a fresh engine-health snapshot whenever a pre-start or post-start
    /// driver failure-streak alert is raised, updated or resolved.
    ///
    /// The companion of [`Self::spawn_pause_state_health_broadcaster`] for
    /// [`boss_engine_runtime::pre_start_streak`] and post-start streaks: the
    /// alert is only worth anything if it reaches the app's banner without a
    /// poll or RPC, so the push is keyed to both the in-memory pre-start
    /// tracker's change notifier and `EventKind::ExecutionTerminal` on the
    /// event bus (deduped against the last observed post-start alert snapshot
    /// so ordinary completions do not broadcast). Every in-place update pushes
    /// too, so the banner shows the live count and latest error rather than the
    /// values from the moment the alert was first raised.
    ///
    /// Supervised, and each (re)start broadcasts once before waiting, so a
    /// change that landed across a panic/restart is still delivered.
    pub fn spawn_spawn_streak_health_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let handler_state = weak_state.clone();
        let last_post_start = Arc::new(tokio::sync::Mutex::new(None));
        callbacks::spawn_custom(
            callbacks::Supervised("engine_spawn_streak_health"),
            callbacks::RegistrationSpec::new(
                "engine_spawn_streak_health",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            Some(false),
            move |pre_start: Option<bool>| {
                let weak_state = handler_state.clone();
                let last_post_start = last_post_start.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return false;
                    };
                    if pre_start == Some(true) {
                        let reconcile = state.clone();
                        let _ =
                            callbacks::spawn_blocking(move || reconcile.withdraw_disabled_traffic_pre_start_streaks())
                                .await;
                        tracing::debug!(
                            active_alerts = state.execution_coordinator.pre_start_streaks().active_alerts().len(),
                            "pre-start spawn failure streak changed — broadcasting engine health to subscribed frontends"
                        );
                        state.broadcast_engine_health().await;
                        return true;
                    }
                    let current = match state.read_post_start_streaks().await {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            tracing::warn!(?error, "spawn-streak broadcaster: failed to read post-start streaks");
                            return false;
                        }
                    };
                    let mut last = last_post_start.lock().await;
                    if pre_start.is_none() || last.as_ref() != Some(&current) {
                        state.broadcast_engine_health_with_post_start(&current).await;
                        *last = Some(current);
                    }
                    true
                }
            },
            move |callback| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let mut alert_changes = state.execution_coordinator.pre_start_streaks().subscribe();
                    let mut terminal_events = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
                        boss_event_bus::EventKind::ExecutionTerminal,
                    ));
                    while !callback.invoke(None).await {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    drop(state);
                    loop {
                        let pre_start = tokio::select! {
                            changed = alert_changes.changed() => {
                                if changed.is_err() { break; }
                                true
                            }
                            event = terminal_events.recv() => {
                                if event.is_none() { break; }
                                false
                            }
                        };
                        if weak_state.upgrade().is_none() {
                            return;
                        }
                        callback.invoke(Some(pre_start)).await;
                    }
                    tracing::warn!(
                        "spawn-streak broadcaster: notifier closed, subscription ended; streak alert changes will no longer push engine health"
                    );
                }
            },
        )
    }

    /// Push a fresh engine-health snapshot whenever the merge poller raises,
    /// updates or withdraws its abandoned-pass notice. Built like
    /// [`Self::spawn_spawn_streak_health_broadcaster`], for the same reason:
    /// the notice exists so a card stuck behind a stalled detection pass is
    /// explained on the banner while it is happening.
    pub fn spawn_merge_detection_stall_health_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let callback_state = weak_state.clone();
        callbacks::spawn_custom(
            callbacks::Supervised("engine_merge_detection_stall_health"),
            callbacks::RegistrationSpec::new(
                "engine_merge_detection_stall_health",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            true,
            move |_changed| {
                let weak_state = callback_state.clone();
                async move {
                    if let Some(state) = weak_state.upgrade() {
                        state.broadcast_engine_health().await;
                    }
                }
            },
            move |callback| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let mut stall_changes = state.merge_detection_stall.subscribe();
                    callback.invoke(false).await;
                    drop(state);
                    while stall_changes.changed().await.is_ok() {
                        let Some(state) = weak_state.upgrade() else {
                            return;
                        };
                        tracing::debug!(
                            stalled = stall_changes.borrow().is_some(),
                            "merge detection stall changed — broadcasting engine health to subscribed frontends",
                        );
                        callback.invoke(true).await;
                        drop(state);
                    }
                    tracing::warn!(
                        "merge-detection-stall broadcaster: notifier closed, subscription ended; \
                     abandoned detection passes will no longer push engine health",
                    );
                }
            },
        )
    }

    /// Push a fresh engine-health snapshot whenever the merge poller opens,
    /// clears, or materially updates its CI-not-moving condition. Ignores
    /// periodic `last_seen_epoch_s`-only refreshes so steady-state polls do not
    /// spam frontends.
    pub fn spawn_ci_stall_health_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let callback_state = weak_state.clone();
        callbacks::spawn_custom(
            callbacks::Supervised("engine_ci_stall_health"),
            callbacks::RegistrationSpec::new(
                "engine_ci_stall_health",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            true,
            move |_changed| {
                let weak_state = callback_state.clone();
                async move {
                    if let Some(state) = weak_state.upgrade() {
                        state.broadcast_engine_health().await;
                    }
                }
            },
            move |callback| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let mut stall_changes = state.ci_stall.subscribe();
                    let mut last_material = stall_changes.borrow().as_ref().map(|s| {
                        (
                            s.waiting_prs,
                            s.since_epoch_s,
                            s.waiting_pr_urls.clone(),
                            s.auto_retried_prs,
                        )
                    });
                    drop(state);
                    while stall_changes.changed().await.is_ok() {
                        let current_material = stall_changes.borrow().as_ref().map(|s| {
                            (
                                s.waiting_prs,
                                s.since_epoch_s,
                                s.waiting_pr_urls.clone(),
                                s.auto_retried_prs,
                            )
                        });
                        if current_material == last_material {
                            continue;
                        }
                        last_material = current_material;
                        let Some(state) = weak_state.upgrade() else {
                            return;
                        };
                        tracing::debug!(
                            stalled = last_material.is_some(),
                            "CI stall condition changed — broadcasting engine health to subscribed frontends",
                        );
                        callback.invoke(true).await;
                        drop(state);
                    }
                    tracing::warn!(
                        "ci-stall broadcaster: notifier closed, subscription ended; \
                     CI stall transitions will no longer push engine health",
                    );
                }
            },
        )
    }

    /// Push a fresh engine-health snapshot whenever the progression sweep
    /// starts, changes or ends its launch backoff notice, and every minute
    /// while it remains active so relative times stay current. Built like
    /// [`Self::spawn_spawn_streak_health_broadcaster`], for the same reason:
    /// the notice is worth nothing if it only reaches the banner on a poll.
    pub fn spawn_progression_backoff_health_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let callback_state = weak_state.clone();
        callbacks::spawn_custom(
            callbacks::Supervised("engine_progression_backoff_health"),
            callbacks::RegistrationSpec::new(
                "engine_progression_backoff_health",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            true,
            move |_changed| {
                let weak_state = callback_state.clone();
                async move {
                    if let Some(state) = weak_state.upgrade() {
                        state.broadcast_engine_health().await;
                    }
                }
            },
            move |callback| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let mut backoff_changes = state.progression_launch_backoff.subscribe();
                    callback.invoke(false).await;
                    drop(state);
                    while boss_engine_runtime::progression_sweep::wait_for_backoff_health_refresh(&mut backoff_changes)
                        .await
                        .is_ok()
                    {
                        let Some(state) = weak_state.upgrade() else {
                            return;
                        };
                        tracing::debug!(
                            backing_off = backoff_changes.borrow().is_some(),
                            "refreshing progression launch backoff health for subscribed frontends",
                        );
                        callback.invoke(true).await;
                        drop(state);
                    }
                }
            },
        )
    }
}

/// Whether live-background-task transcript scanning applies to `driver`.
///
/// Keyed on the CLI harness rather than the routable driver slug: every driver
/// running on the Antigravity harness writes the same `brain/` transcript
/// schema and needs unmatched-background-task suppression for hung-worker
/// detection.
fn background_task_for_driver(
    driver: &dyn boss_engine_driver::AgentDriver,
    native: bool,
    scan: impl FnOnce(boss_engine_driver::background_tasks::BackgroundTaskHarness) -> bool,
) -> bool {
    use boss_engine_driver::background_tasks::BackgroundTaskHarness;
    match driver.descriptor().harness {
        boss_engine_driver::HARNESS_AGY => scan(BackgroundTaskHarness::Antigravity),
        boss_engine_driver::HARNESS_CLAUDE if native => scan(BackgroundTaskHarness::Claude),
        boss_engine_driver::HARNESS_CODEX if native => scan(BackgroundTaskHarness::Codex),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::background_task_for_driver;
    use boss_engine_completion::background_task::{BackgroundTaskLiveness, BackgroundTaskScanCache};
    use boss_engine_driver::DriverRegistry;
    use boss_engine_driver::test_support::AgyHarnessAliasDriver;
    use std::sync::Arc;

    #[test]
    fn every_agy_harness_driver_tracks_background_tasks() {
        let registry = DriverRegistry::default().with_driver(
            "agy-harness-alias",
            Arc::new(AgyHarnessAliasDriver::new("agy-harness-alias")),
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        std::fs::write(&path, concat!(
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
            "\n"
        )).unwrap();
        let cases = registry
            .slugs_for_harness(boss_engine_driver::HARNESS_AGY)
            .into_iter()
            .map(|slug| (slug, true))
            .chain(std::iter::once(("claude", false)));
        for (slug, expected) in cases {
            let driver = registry.require(slug).unwrap();
            let cache = BackgroundTaskScanCache::new();
            let mut scanned = false;
            assert_eq!(
                background_task_for_driver(driver.as_ref(), false, |harness| {
                    scanned = true;
                    cache.poll_with_probe(slug, harness, &path, Some(tmp.path()), 1_700_000_000, || {
                        BackgroundTaskLiveness::Alive
                    })
                }),
                expected,
                "{slug}"
            );
            assert_eq!(scanned, expected, "{slug} scan gate");
        }
    }

    #[test]
    fn working_claude_run_with_background_command_is_still_flagged_hung() {
        let (state, _tmp) = super::super::tests::test_server_state();
        state.feature_flags.set("bounded_tool_hang_probe", true).unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let stale_secs = now - boss_engine_runtime::hung_worker::OPEN_TOOL_HANG_LIMIT_SECS - 1;
        state
            .live_worker_states
            .register_spawn(1, "claude-run", "opus", 4242, None);
        state.live_worker_states.apply_hook_event(
            1,
            boss_engine_live_worker_state::HookOrigin {
                observed_at_ms: Some(stale_secs * 1000),
                ..Default::default()
            },
            &boss_protocol::WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "sleep 9999"}),
            },
        );
        // Simulate a live Claude background command: present in `live_runs`,
        // absent from `agy_live_runs`.
        state
            .background_tasks
            .replace_live_runs(std::iter::once("claude-run".to_owned()).collect());
        let snapshot = state.live_worker_states_snapshot();
        let worker = snapshot.iter().find(|s| s.run_id == "claude-run").unwrap();
        assert!(
            worker.hung_since.is_some(),
            "working Claude run with a live background command and hung foreground call must still be flagged"
        );
    }
}
