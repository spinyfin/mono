//! `ServerState` methods for the small, uniformly-shaped engine→app
//! pane RPCs: focus / send-input / interrupt / reveal-work-item /
//! retire-pane / list-hosted-pane-statuses / open-document. Split out of
//! `app.rs` for file-size hygiene; behavior is unchanged from when these
//! lived inline. See
//! [`super::panes`] for the `FrontendRequest` handlers that call into
//! most of these (`reveal_work_item` is called from `app/work_items.rs`
//! instead, since it's keyed by work-item id rather than run id).

use super::*;

mod interrupt_recovery_prep;

/// Surfaced by [`ServerState::focus_worker_pane`]. Distinguishes
/// engine-side resolution failures (run id has no allocated slot)
/// from transport/app failures so the `bossctl` handler can produce
/// a precise error message.
#[derive(Debug, thiserror::Error)]
pub enum FocusPaneError {
    #[error("no worker pane mapped for that run id")]
    UnknownRun,
    #[error("app reported error: {0:?}")]
    App(EngineToAppError),
    #[error(transparent)]
    Send(#[from] SendToAppError),
    #[error("app returned unexpected response: {0}")]
    ResponseKindMismatch(String),
}

/// Surfaced by [`ServerState::send_input_to_worker`]. Same shape as
/// [`FocusPaneError`]: separates "no slot mapping for that run id"
/// from app-side / transport failures so `bossctl agents send` can
/// produce a precise error message.
#[derive(Debug, thiserror::Error)]
pub enum SendInputError {
    #[error("no worker pane mapped for that run id")]
    UnknownRun,
    #[error("nudge {probe_id} settled as {}: {detail}", state.as_str())]
    NudgeDelivery {
        probe_id: String,
        state: boss_protocol::ProbeDeliveryState,
        detail: String,
    },
    /// Live worker activity does not accept typed input (or is
    /// unknown). No bytes were written to the pane — see
    /// [`boss_protocol::WorkerActivity::accepts_typed_input`].
    #[error(
        "worker is not accepting typed input (activity={})",
        activity.map(boss_protocol::WorkerActivity::as_str).unwrap_or("unknown")
    )]
    NotAcceptingInput {
        activity: Option<boss_protocol::WorkerActivity>,
    },
    #[error(
        "worker driver exited before pane input (expected {expected_driver_binary:?}, observed {observed_process:?}); \
         the run was terminalized and its pane released"
    )]
    DriverExited {
        expected_driver_binary: String,
        observed_process: Option<String>,
    },
    #[error("worker driver liveness could not be established; no pane input was sent: {0}")]
    DriverLivenessUnavailable(String),
    #[error("tmux pane delivery failed: {0:#}")]
    Tmux(#[source] anyhow::Error),
    /// The worker lives on a spoke host and the request did not reach it as
    /// delivered. The text says whether anything was sent; an uncertain
    /// request is never resent automatically.
    #[error("spoke host control: {0}")]
    Host(String),
}

/// Surfaced by [`ServerState::interrupt_worker_pane`]. Distinguishes
/// engine-side resolution failures (run id has no allocated slot)
/// from tmux transport failures.
#[derive(Debug, thiserror::Error)]
pub enum InterruptPaneError {
    #[error("delivery deadline too close to send an interrupt safely")]
    DeadlineExceeded,
    #[error("no worker pane mapped for that run id")]
    UnknownRun,
    #[error("tmux pane delivery failed: {0:#}")]
    Tmux(#[source] anyhow::Error),
    #[error("spoke host control: {0}")]
    Host(String),
    #[error("native turn cancellation failed: {0:#}")]
    Boundary(#[source] anyhow::Error),
}

/// Outcome of [`ServerState::interrupt_plan_lookup`].
///
/// Splits what [`ServerState::interrupt_plan_for_run`]'s bare `Option`
/// collapses: a driver that was resolved and declares no interrupt mechanism
/// is a capability gap, but no driver resolving at all is a lookup failure —
/// distinct causes an operator would take different action on.
#[derive(Debug)]
pub(crate) enum InterruptPlanLookup {
    /// The driver was resolved and declares this plan.
    Plan(boss_engine_driver::InterruptPlan),
    /// The driver was resolved and explicitly declares no interrupt
    /// mechanism (`AgentDriver::interrupt_plan() == None`).
    NotInterruptible,
    /// No driver could be resolved for this run at all — missing execution
    /// row, unregistered slug, or a DB error. Not a declared property of any
    /// driver; a lookup failure the operator can potentially fix.
    DriverUnresolved,
}

/// Surfaced by [`ServerState::reveal_work_item`]. Separates
/// id-resolution failures from app-side / transport failures so
/// `bossctl reveal` can produce a precise error.
#[derive(Debug, thiserror::Error)]
pub enum RevealItemError {
    #[error("no work item found for id: {0}")]
    NotFound(String),
    #[error("{0}")]
    NotOnBoard(String),
    #[error("{0}")]
    Resolution(String),
    #[error("{message}")]
    Ambiguous {
        selector: String,
        message: String,
        candidates: Vec<boss_work_db::ShortIdCandidate>,
    },
    #[error("{}", format_reveal_app_error(.0))]
    App(EngineToAppError),
    #[error(transparent)]
    Send(#[from] SendToAppError),
    #[error("app returned unexpected response: {0}")]
    ResponseKindMismatch(String),
}

fn format_reveal_app_error(err: &EngineToAppError) -> String {
    match err {
        EngineToAppError::Internal { message } => message.clone(),
        EngineToAppError::AppDisconnected => "Boss app disconnected while revealing the item.".to_owned(),
        EngineToAppError::Timeout => "Boss app did not respond in time while revealing the item.".to_owned(),
        other => other.to_string(),
    }
}

fn format_reveal_task_label(task: &boss_protocol::Task, product_slug: &str) -> String {
    match task.short_id {
        Some(short_id) if !product_slug.is_empty() => format!(
            "{product_slug}/{} (\"{}\")",
            boss_protocol::short_id_wire_form(short_id),
            task.name
        ),
        Some(short_id) => format!("{} (\"{}\")", boss_protocol::short_id_wire_form(short_id), task.name),
        None => format!("{} (\"{}\")", task.id, task.name),
    }
}

/// Surfaced by [`ServerState::open_document`]. Separates path-validation
/// failures (checked engine-side so the app stays a thin reader) from
/// app-side / transport failures, mirroring [`RevealItemError`].
#[derive(Debug, thiserror::Error)]
pub enum OpenDocumentError {
    #[error("no such file: {0}")]
    NotFound(String),
    #[error("not a regular file: {0}")]
    NotAFile(String),
    #[error("file is not readable: {0}")]
    NotReadable(String),
    #[error("not a markdown file (expected .md or .markdown): {0}")]
    NotMarkdown(String),
    /// Distinguished from the generic [`SendToAppError::NotRegistered`] /
    /// [`SendToAppError::AppDisconnected`] / [`SendToAppError::SessionWedged`]
    /// Display text so `bossctl open` fails with an actionable remedy;
    /// the bare "no app session is registered" text doesn't say what to
    /// do about it.
    #[error("no Boss app session is registered — launch (or relaunch) the Boss app and try again")]
    NoAppSession,
    #[error("app reported error: {0:?}")]
    App(EngineToAppError),
    #[error(transparent)]
    Send(#[from] SendToAppError),
    #[error("app returned unexpected response: {0}")]
    ResponseKindMismatch(String),
}

/// Surfaced by [`ServerState::retire_pane`] / [`ServerState::list_hosted_pane_statuses`].
#[derive(Debug, thiserror::Error)]
pub enum RetirePaneError {
    /// The engine's own `LiveWorkerStateRegistry` still shows a live,
    /// non-terminal run in this slot, or (with no live-state entry) the
    /// slot's durable occupant is in a status that plausibly has a worker
    /// (`claimed` / `running` / `waiting_human`) — it is not a husk. Refusing here
    /// is the safety check the break-glass verb exists to have: a
    /// caller must go through `agents stop` to tear down a pane the
    /// engine still considers active.
    #[error(
        "slot {slot_id} has a live engine-tracked run ({run_id}); \
         use `bossctl agents stop {run_id}` instead of retire-pane"
    )]
    LiveRunTracked { slot_id: u8, run_id: String },
    /// The engine's bookkeeping says this slot is finished, but the OS and
    /// the worker's own hook stream say otherwise: the shell process is
    /// alive AND the worker either has a tool in flight or emitted a hook
    /// recently. Retiring would kill a working worker.
    ///
    /// Distinct from [`Self::LiveRunTracked`], which is the *bookkeeping*
    /// check. This one exists precisely because the bookkeeping can be
    /// wrong — see the 2026-07-26 `SessionEnd` burst documented on
    /// [`boss_engine_runtime::husk_pane_sweep::live_process_evidence`].
    #[error(
        "slot {slot_id} holds a terminal entry for run {run_id}, but its worker process is still alive \
         ({evidence}); refusing to retire — use `bossctl agents stop {run_id}` to tear it down deliberately"
    )]
    LiveProcessCorroborated {
        slot_id: u8,
        run_id: String,
        evidence: String,
    },
    /// Durable occupancy of this slot could not be corroborated against
    /// live tmux: the recorded identity is unparseable or names another
    /// slot, the live token does not match, the session is missing, or
    /// the probe failed. Treating an uncorroborated slot as empty would
    /// release claims and detach the viewer of a worker that may still be live.
    #[error(
        "slot {slot_id} occupancy is inconclusive ({reason}); refusing to retire \
         — resolve the probe failure, or use `bossctl agents stop <run_id>` for the recorded run, \
         then `bossctl agents retire-pane {slot_id}`"
    )]
    OccupancyInconclusive { slot_id: u8, reason: String },
    #[error("app reported error: {0:?}")]
    App(EngineToAppError),
    #[error(transparent)]
    Send(#[from] SendToAppError),
    #[error("app returned unexpected response: {0}")]
    ResponseKindMismatch(String),
}

/// Durable occupancy of a hosted pane slot. Callers must distinguish
/// absence (safe to treat as a husk) from an inconclusive probe (must
/// refuse retirement and must not list as a husk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlotOccupancy {
    Occupied(String),
    Absent,
    Inconclusive { run_id: Option<String>, reason: String },
}

impl SlotOccupancy {
    fn inconclusive(run_id: Option<&str>, reason: impl Into<String>) -> Self {
        Self::Inconclusive {
            run_id: run_id.map(str::to_owned),
            reason: reason.into(),
        }
    }
}

/// Pane `send-keys` adapter for [`boss_engine_driver::send_interrupt_gesture`].
struct PaneInterruptSink<'a> {
    state: &'a ServerState,
    run_id: &'a str,
    slot_id: u8,
    budget: Option<&'a super::probe_interrupt::InterruptBudget<'a>>,
}

#[async_trait::async_trait]
impl boss_engine_driver::InterruptKeySink for PaneInterruptSink<'_> {
    type Error = InterruptPaneError;

    async fn send_interrupt_key(&mut self, key: &'static str) -> Result<(), Self::Error> {
        self.state
            .send_interrupt_key(self.run_id, self.slot_id, key, self.budget)
            .await
            .map(|_| ())
    }
}

impl ServerState {
    /// Resolve `run_id → slot_id` and ask the app to bring that
    /// worker pane to the front. Returns the resolved slot on success
    /// so callers (`bossctl agents focus`) can confirm in JSON output
    /// which slot was raised.
    pub async fn focus_worker_pane(&self, run_id: &str) -> Result<u8, FocusPaneError> {
        let Some(slot_id) = self.worker_registry.slot_for_run(run_id) else {
            return Err(FocusPaneError::UnknownRun);
        };
        let request = EngineToAppRequest::FocusWorkerPane(FocusWorkerPaneInput {
            run_id: run_id.to_owned(),
            slot_id,
        });
        match self.send_to_app(request, Duration::from_secs(5)).await {
            Ok(EngineToAppResponse::FocusWorkerPane { result: Ok(_) }) => Ok(slot_id),
            Ok(EngineToAppResponse::FocusWorkerPane { result: Err(err) }) => Err(FocusPaneError::App(err)),
            Ok(other) => Err(FocusPaneError::ResponseKindMismatch(format!("{other:?}"))),
            Err(err) => Err(FocusPaneError::Send(err)),
        }
    }

    /// Resolve `run_id → slot_id` and write `text` into that worker pane
    /// via `tmux send-keys`. Returns the
    /// resolved slot on success so `bossctl agents send` can echo back
    /// which pane was targeted (useful when the agent reference was a
    /// crew name). Mirrors [`focus_worker_pane`] in shape, but refuses
    /// when the run's `(activity, driver)` pair yields no injectable
    /// posture (see [`SendInputError::NotAcceptingInput`] /
    /// `pane_input_posture_for_run`). A mid-turn worker on a driver whose
    /// foreground process buffers stdin is interrupted and brought back to
    /// its prompt before submission, using the shared probe delivery path.
    /// When the guard passes it also verifies the write actually became a queued
    /// prompt. This is the path for explicit input and recovery messages;
    /// the engine's own messages (auto-nudges and task-update notices)
    /// travel the run's probe queue (see [`super::task_update_notice`]).
    ///
    /// An unconfirmed write is not proof of loss: the text may still have
    /// reached the worker through a channel this engine can't yet observe.
    /// On [`PaneInjectOutcome::Unconfirmed`] and
    /// [`PaneInjectOutcome::PaneEcho`] this therefore does **not** fall
    /// back to `queue_probe`, because that risks delivering the same text
    /// twice at the worker's next `Stop` boundary (see "One ordered path
    /// for the engine's own messages" in
    /// `tools/boss/docs/worker-liveness-contract.md`). Pane echo is only
    /// the engine's own paste on screen, not consumption; it is logged as
    /// such and treated with the same do-not-redeliver rule. Instead this
    /// returns success (the write did reach the pane) and leaves the
    /// unverified state observable via the probe/lifecycle machinery rather
    /// than silently retrying.
    pub async fn send_input_to_worker(&self, run_id: &str, text: String) -> Result<u8, SendInputError> {
        self.send_input_to_worker_with_receipt(run_id, text)
            .await
            .map(|(slot, _)| slot)
    }

    /// Preserve the probe id for callers that expose delivery verification.
    pub(super) async fn send_input_to_worker_with_receipt(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<(u8, Option<String>), SendInputError> {
        // A worker supervised by a spoke is reached through its host's adapter;
        // it has no local pane to write to and no slot to look up.
        match self.spoke_worker_adapter(run_id).await {
            Ok(Some(adapter)) => {
                if !super::spoke_probes::spoke_parked_for_delivery(self, run_id) {
                    let activity = self
                        .worker_registry
                        .slot_for_run(run_id)
                        .and_then(|slot_id| self.pane_typed_input_activity(slot_id));
                    return Err(SendInputError::NotAcceptingInput { activity });
                }
                let outcome = adapter
                    .deliver_worker_input(run_id, boss_execution_contracts::WorkerInputKind::Nudge, &text)
                    .await
                    .map_err(|err| SendInputError::Host(format!("{err:#}")))?;
                self.settle_spoke_dialog_failure(run_id, &outcome).await;
                return spoke_delivery(outcome).map(|()| (boss_protocol::REMOTE_SLOT_BASE, None));
            }
            Ok(None) => {}
            Err(err) => return Err(SendInputError::Host(format!("{err:#}"))),
        }
        let Some(slot_id) = self.worker_registry.slot_for_run(run_id) else {
            return Err(SendInputError::UnknownRun);
        };
        if self.acp_probe_declared(run_id) {
            let controller = self.acp_workers.controller(run_id).ok_or_else(|| {
                SendInputError::DriverLivenessUnavailable(
                    "the driver declares ACP prompt delivery but no ACP worker controller is attached".to_owned(),
                )
            })?;
            if controller.is_busy() {
                if !self.acp_interrupt_declared(run_id) {
                    return Err(SendInputError::NotAcceptingInput {
                        activity: Some(boss_protocol::WorkerActivity::Working),
                    });
                }
                let probe_id = self.queue_probe_inner(
                    run_id.to_owned(),
                    text,
                    false,
                    false,
                    super::probes::QueueOptions {
                        origin: super::probes::ProbeOrigin::Requested,
                        interrupt: true,
                        requires_turn_boundary: false,
                    },
                );
                let delivery = super::probe_interrupt::deliver_probe_interrupting(self, run_id, &probe_id).await;
                if delivery.state.is_delivered()
                    || (delivery.state == ProbeDeliveryState::Injected
                        && self
                            .probe_record(&probe_id)
                            .is_some_and(|record| record.submitted == Some(true)))
                {
                    return Ok((slot_id, Some(probe_id)));
                }
                return Err(SendInputError::NudgeDelivery {
                    probe_id,
                    state: delivery.state,
                    detail: delivery.detail.unwrap_or_else(|| {
                        "delivery is not confirmed; inspect probe-status before retrying".to_owned()
                    }),
                });
            }
            let mut prompt = controller
                .enqueue_prompt(text, boss_engine_acp_worker::PromptPriority::Normal)
                .await
                .map_err(|error| SendInputError::Host(format!("ACP session/prompt enqueue failed: {error}")))?;
            prompt
                .wait_dispatched()
                .await
                .map_err(|error| SendInputError::Host(format!("ACP session/prompt dispatch failed: {error}")))?;
            return Ok((slot_id, None));
        }
        if let Some(control) = self.boundary_control_for_run(run_id)
            && !control.input_ready().map_err(SendInputError::Tmux)?
        {
            if !self.kiro_probe_delivery_enabled() {
                let probe_id = self.queue_probe(run_id.to_owned(), text, false);
                return Ok((slot_id, Some(probe_id)));
            }
            if let Some(queued) = self
                .queue_or_wait_for_native_send(run_id, slot_id, control.as_ref(), &text)
                .await?
            {
                return Ok(queued);
            }
        }
        let posture = self.pane_input_posture_for_run(run_id, slot_id);
        if posture == PaneInputPosture::MidTurnBuffered {
            let probe_id = self.queue_probe_inner(
                run_id.to_owned(),
                text,
                false,
                false,
                super::probes::QueueOptions {
                    origin: super::probes::ProbeOrigin::Requested,
                    interrupt: true,
                    requires_turn_boundary: false,
                },
            );
            let delivery = super::probe_interrupt::deliver_probe_interrupting(self, run_id, &probe_id).await;
            if delivery.state.is_delivered()
                || (delivery.state == ProbeDeliveryState::Injected
                    && self
                        .probe_record(&probe_id)
                        .is_some_and(|record| record.submitted == Some(true)))
            {
                return Ok((slot_id, Some(probe_id)));
            }
            return Err(SendInputError::NudgeDelivery {
                probe_id,
                state: delivery.state,
                detail: delivery
                    .detail
                    .unwrap_or_else(|| "delivery is not confirmed; inspect probe-status before retrying".to_owned()),
            });
        }
        let (transcript_path, offset_bytes) = super::worker_events::transcript_offset_for_run(self, run_id).await;
        match self
            .inject_pane_text_verified(
                PaneInjectRequest::builder()
                    .run_id(run_id)
                    .slot_id(slot_id)
                    .text(text.clone())
                    .maybe_transcript_path(transcript_path.as_deref())
                    .offset_bytes(offset_bytes)
                    .verify_timeout(Duration::from_secs(6))
                    .posture(posture)
                    .build(),
            )
            .await
        {
            PaneInjectOutcome::Confirmed => Ok(slot_id),
            PaneInjectOutcome::PaneEcho => {
                tracing::info!(
                    run_id,
                    slot_id,
                    "send_input_to_worker: pane echo observed (engine paste visible in capture); \
                     consumption is unconfirmed — not re-queuing as a probe",
                );
                Ok(slot_id)
            }
            PaneInjectOutcome::Buffered => {
                tracing::info!(
                    run_id,
                    slot_id,
                    "send_input_to_worker: text buffered by a mid-turn agent; it surfaces as a prompt \
                     when the agent's composer next drains — inside the running turn on a driver that \
                     folds it there, at the next turn otherwise. Nothing here waits for either.",
                );
                Ok(slot_id)
            }
            PaneInjectOutcome::Unconfirmed => {
                tracing::warn!(
                    run_id,
                    slot_id,
                    "send_input_to_worker: pane write unconfirmed (no UserPromptSubmit or transcript match \
                     observed within the window); NOT re-queuing as a probe, since the corrected probe-6 \
                     understanding is that the text likely still reached the worker and redelivery would risk \
                     duplicating it",
                );
                Ok(slot_id)
            }
            PaneInjectOutcome::NotAcceptingInput { activity } => Err(SendInputError::NotAcceptingInput { activity }),
            PaneInjectOutcome::SendFailed(PaneSendFailure::DriverExited {
                expected_driver_binary,
                observed_process,
            }) => Err(SendInputError::DriverExited {
                expected_driver_binary,
                observed_process,
            }),
            PaneInjectOutcome::SendFailed(PaneSendFailure::DriverLivenessUnavailable(reason)) => {
                Err(SendInputError::DriverLivenessUnavailable(reason))
            }
            PaneInjectOutcome::SendFailed(PaneSendFailure::Tmux(err)) => Err(SendInputError::Tmux(err)),
        }
        .map(|slot| (slot, None))
    }

    /// Resolve `run_id → slot_id` and deliver an Esc keystroke through tmux
    /// — equivalent to the human
    /// pressing Esc with the pane focused. The worker run stays
    /// alive; only the in-flight turn is cancelled. Returns the
    /// resolved slot on success so callers (`bossctl agents
    /// interrupt`) can confirm in JSON output which slot received
    /// the interrupt.
    ///
    /// For a driver whose interrupt path skips its normal turn-boundary
    /// channel (Grok's Esc-cancelled turn skips the `Stop` hook entirely —
    /// design T-12), this also snapshots and spawns the bounded
    /// interrupt-recovery observer (`boss_engine_runtime::interrupt_recovery`) so the run's
    /// slot does not pin at `Working` forever. The snapshot is taken
    /// *before* the Esc is sent (see [`boss_engine_driver::InterruptRecoverySnapshot`]
    /// for why), and the observer itself runs detached in the background —
    /// it does not delay this call's response. Claude and Codex are
    /// unaffected: their driver's `prepare_interrupt_recovery` default
    /// returns `None`, so nothing is spawned for them.
    ///
    /// Deliberately does NOT go through `send_pane_text_checked`/
    /// `tmux_pane_confirmed_dead` (the shared, driver-verified boundary
    /// every text write uses). An interrupt sends a single control key
    /// (`Escape`) rather than agent-directed text, so the tty-leak
    /// safety concern that boundary exists for does not apply here: a
    /// stray Escape reaching a bare shell (or nothing at all) is
    /// harmless, unlike a stray prompt. Skipping the liveness probe also
    /// keeps interrupt cheap and side-effect-free on a slot that turns
    /// out to be gone, rather than adding a reap path to a call whose
    /// job is only to cancel a turn.
    pub async fn interrupt_worker_pane(&self, run_id: &str) -> Result<u8, InterruptPaneError> {
        if let Some(control) = self.boundary_control_for_run(run_id) {
            return self
                .interrupt_at_native_boundary(run_id, control.as_ref())
                .await
                .map(|(slot, _)| slot);
        }
        if self.acp_interrupt_declared(run_id) {
            let slot_id = self
                .worker_registry
                .slot_for_run(run_id)
                .ok_or(InterruptPaneError::UnknownRun)?;
            let controller = self.acp_workers.controller(run_id).ok_or_else(|| {
                InterruptPaneError::Boundary(anyhow::anyhow!(
                    "the driver declares ACP interruption but no ACP worker controller is attached"
                ))
            })?;
            let cancelled = controller
                .cancel_active_turn()
                .await
                .map_err(|error| InterruptPaneError::Boundary(anyhow::anyhow!("ACP session/cancel failed: {error}")))?;
            tracing::info!(
                run_id,
                slot_id,
                cancelled,
                "ACP worker interrupt delivered via session/cancel"
            );
            return Ok(slot_id);
        }
        match self.spoke_worker_adapter(run_id).await {
            Ok(Some(adapter)) => {
                let outcome = adapter
                    .interrupt_worker(run_id)
                    .await
                    .map_err(|err| InterruptPaneError::Host(format!("{err:#}")))?;
                self.settle_spoke_dialog_failure(run_id, &outcome).await;
                return spoke_delivery(outcome)
                    .map(|()| boss_protocol::REMOTE_SLOT_BASE)
                    .map_err(|err| match err {
                        SendInputError::Host(reason) => InterruptPaneError::Host(reason),
                        other => InterruptPaneError::Host(other.to_string()),
                    });
            }
            Ok(None) => {}
            Err(err) => return Err(InterruptPaneError::Host(format!("{err:#}"))),
        }
        let plan = self.interrupt_plan_for_run(run_id);
        self.deliver_interrupt_gesture(run_id, plan.as_ref()).await
    }

    pub(super) fn boundary_control_for_run(
        &self,
        run_id: &str,
    ) -> Option<Box<dyn boss_engine_driver::BoundaryControl>> {
        boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)?
            .boundary_control_with_options(run_id, self.boundary_control_options())
    }

    pub(super) fn kiro_probe_delivery_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::KIRO_PROBE_DELIVERY_FLAG)
    }

    pub(super) fn native_input_admission_pending(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
    ) -> bool {
        self.worker_registry
            .slot_for_run(run_id)
            .and_then(|slot| self.pane_typed_input_activity(slot))
            == Some(boss_protocol::WorkerActivity::Spawning)
            || control.input_admission_pending().unwrap_or(false)
    }

    /// Runtime switches for every native boundary control the engine builds.
    pub(super) fn boundary_control_options(&self) -> boss_engine_driver::BoundaryControlOptions {
        boss_engine_driver::BoundaryControlOptions {
            attribute_native_turns: self.feature_flags.is_enabled("kiro_native_turn_attribution"),
            kiro_probe_delivery: self.kiro_probe_delivery_enabled(),
        }
    }

    /// Handle `send_input_to_worker` when a native boundary control reports
    /// `!input_ready()`.
    ///
    /// - When a native turn is actively running, queue the input for that
    ///   turn's boundary (`Ok(Some((slot_id, Some(probe_id))))`).
    /// - When no native turn is running, wait up to one confirm window for an
    ///   in-flight boundary or admission flush: return `Ok(None)` to deliver
    ///   immediately once `input_ready()` opens, queue if an active turn
    ///   appears, or settle a terminal failed probe and return
    ///   `Err(SendInputError::NudgeDelivery)` rather than leaving a probe
    ///   `queued` forever with no active turn to produce a future boundary.
    async fn queue_or_wait_for_native_send(
        &self,
        run_id: &str,
        slot_id: u8,
        control: &dyn boss_engine_driver::BoundaryControl,
        text: &str,
    ) -> Result<Option<(u8, Option<String>)>, SendInputError> {
        if !control.delivery_stopped().unwrap_or(false)
            && (self.native_input_admission_pending(run_id, control)
                || control.interrupt_generation().map_err(SendInputError::Tmux)?.is_some())
        {
            let probe_id = self.queue_probe(run_id.to_owned(), text.to_owned(), false);
            return Ok(Some((slot_id, Some(probe_id))));
        }
        let settle_window = self
            .interrupt_plan_for_run(run_id)
            .map_or(Duration::from_secs(5), |plan| plan.confirm_window);
        let deadline = tokio::time::Instant::now() + settle_window;
        loop {
            if self.worker_registry.slot_for_run(run_id) != Some(slot_id) {
                return Err(SendInputError::UnknownRun);
            }
            if self.execution_is_terminal(run_id)
                || control.delivery_stopped().unwrap_or(false)
                || control.verify_boundary().is_err()
            {
                break;
            }
            if control.input_ready().map_err(SendInputError::Tmux)? {
                return Ok(None);
            }
            if self.native_input_admission_pending(run_id, control)
                || control.interrupt_generation().map_err(SendInputError::Tmux)?.is_some()
            {
                let probe_id = self.queue_probe(run_id.to_owned(), text.to_owned(), false);
                return Ok(Some((slot_id, Some(probe_id))));
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(now))).await;
        }
        let detail = format!(
            "worker has no active native turn and prompt admission did not settle within {settle_window:?}; {}",
            control
                .unsettled_detail()
                .unwrap_or_else(|error| format!("could not read native state: {error:#}"))
        );
        let probe_id = self
            .record_failed_probe_before_queue(run_id, ProbeDeliveryState::Abandoned, detail.clone())
            .await;
        Err(SendInputError::NudgeDelivery {
            probe_id,
            state: ProbeDeliveryState::Abandoned,
            detail,
        })
    }

    /// Shared by explicit interruption and interrupting probes. No pane-text
    /// fallback: an admitted generation must have its native boundary, and the
    /// driver's admission fence prevents queued text from starting another turn.
    pub(super) async fn interrupt_at_native_boundary(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
    ) -> Result<(u8, u8), InterruptPaneError> {
        self.interrupt_at_native_boundary_inner(run_id, control, None, true)
            .await
            .map_err(|(_, error)| error)
    }

    pub(super) async fn interrupt_at_native_boundary_for_probe(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
        budget: &super::probe_interrupt::InterruptBudget<'_>,
    ) -> Result<(u8, u8), (u8, InterruptPaneError)> {
        self.interrupt_at_native_boundary_inner(run_id, control, Some(budget), false)
            .await
    }

    async fn interrupt_at_native_boundary_inner(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
        budget: Option<&super::probe_interrupt::InterruptBudget<'_>>,
        drop_queue_when_not_interrupted: bool,
    ) -> Result<(u8, u8), (u8, InterruptPaneError)> {
        let result = if self.kiro_probe_delivery_enabled() {
            self.interrupt_native_generation_active_aware(run_id, control, budget, drop_queue_when_not_interrupted)
                .await
        } else {
            let max_attempts = self
                .pane_input_driver(run_id)
                .ok()
                .and_then(|d| d.interrupt_plan())
                .map_or(0, |p| p.max_attempts);
            self.interrupt_native_generation_legacy(run_id, control, budget)
                .await
                .map_err(|error| (max_attempts, error))
        };
        if let Err((attempts, error)) = &result {
            // Failure to confirm cancellation is not evidence of worker death.
            // Restore admission even after a key was sent: native turn evidence
            // still gates delivery, while typed steering remains available.
            if let Err(recovery) = control.abort_interrupt() {
                return Err((
                    *attempts,
                    InterruptPaneError::Boundary(anyhow::anyhow!(
                        "{error}; could not reopen prompt admission: {recovery:#}"
                    )),
                ));
            }
            tracing::warn!(run_id, %error, "native interrupt unconfirmed; worker retained");
        }
        result
    }

    async fn interrupt_native_generation_active_aware(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
        budget: Option<&super::probe_interrupt::InterruptBudget<'_>>,
        drop_queue_when_not_interrupted: bool,
    ) -> Result<(u8, u8), (u8, InterruptPaneError)> {
        let slot = self
            .worker_registry
            .slot_for_run(run_id)
            .ok_or((0, InterruptPaneError::UnknownRun))?;
        let driver = self
            .pane_input_driver(run_id)
            .map_err(|err| (0, InterruptPaneError::Boundary(err)))?;
        let plan = driver.interrupt_plan().ok_or_else(|| {
            (
                0,
                InterruptPaneError::Boundary(anyhow::anyhow!("driver has no interrupt plan")),
            )
        })?;
        let revoked = control
            .begin_interrupt()
            .map_err(|err| (0, InterruptPaneError::Boundary(err)))?;
        if revoked {
            self.drop_revoked_native_probe(run_id).await;
        }
        let mut attempts_sent: u8 = 0;
        let mut waited_without_active_turn = false;
        loop {
            if control
                .interrupt_settled()
                .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?
            {
                if attempts_sent > 0 || drop_queue_when_not_interrupted {
                    self.drain_pending_probes(
                        run_id,
                        ProbeDeliveryState::Dropped,
                        "discarded by native turn cancellation",
                    );
                }
                control
                    .finish_interrupt()
                    .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?;
                return Ok((slot, attempts_sent));
            }
            let generation = control
                .interrupt_generation()
                .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?;
            let Some(generation) = generation else {
                if waited_without_active_turn {
                    let unsettled = control
                        .unsettled_detail()
                        .unwrap_or_else(|error| format!("could not read native state: {error:#}"));
                    let detail = if attempts_sent == 0 {
                        format!(
                            "no active native turn to interrupt and prompt admission did not settle within {:?}; {unsettled}; worker left running",
                            plan.confirm_window,
                        )
                    } else {
                        format!(
                            "Escape ended the active generation after {attempts_sent} attempt(s), but pending admissions did not settle within {:?}; {unsettled}; worker left running",
                            plan.confirm_window,
                        )
                    };
                    return Err((attempts_sent, InterruptPaneError::Boundary(anyhow::anyhow!(detail))));
                }
                waited_without_active_turn = true;
                let deadline = tokio::time::Instant::now() + plan.confirm_window;
                while tokio::time::Instant::now() < deadline {
                    if self.worker_registry.slot_for_run(run_id) != Some(slot) {
                        return Err((attempts_sent, InterruptPaneError::UnknownRun));
                    }
                    if control
                        .interrupt_settled()
                        .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?
                    {
                        if attempts_sent > 0 || drop_queue_when_not_interrupted {
                            self.drain_pending_probes(
                                run_id,
                                ProbeDeliveryState::Dropped,
                                "discarded by native turn cancellation",
                            );
                        }
                        control
                            .finish_interrupt()
                            .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?;
                        return Ok((slot, attempts_sent));
                    }
                    if control
                        .interrupt_generation()
                        .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?
                        .is_some()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                continue;
            };
            if attempts_sent >= plan.max_attempts {
                break;
            }
            waited_without_active_turn = false;
            self.deliver_interrupt_gesture_with_budget(run_id, Some(&plan), budget)
                .await
                .map_err(|err| (attempts_sent, err))?;
            attempts_sent += 1;
            // Keep queued probes until cancellation is confirmed. An
            // unconfirmed interrupt leaves the worker and its queue intact.
            let deadline = tokio::time::Instant::now() + plan.confirm_window;
            while tokio::time::Instant::now() < deadline {
                if self.worker_registry.slot_for_run(run_id) != Some(slot) {
                    return Err((attempts_sent, InterruptPaneError::UnknownRun));
                }
                if control
                    .interrupt_settled()
                    .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?
                {
                    self.drain_pending_probes(
                        run_id,
                        ProbeDeliveryState::Dropped,
                        "discarded by native turn cancellation",
                    );
                    control
                        .finish_interrupt()
                        .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?;
                    return Ok((slot, attempts_sent));
                }
                let next = control
                    .interrupt_generation()
                    .map_err(|err| (attempts_sent, InterruptPaneError::Boundary(err)))?;
                if next != Some(generation) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let detail = format!(
            "Escape did not settle the active generation and pending admissions after {attempts_sent} attempts; {}; worker left running",
            control
                .unsettled_detail()
                .unwrap_or_else(|error| format!("could not read native state: {error:#}"))
        );
        Err((attempts_sent, InterruptPaneError::Boundary(anyhow::anyhow!(detail))))
    }

    /// Admission stays closed until the revoked write has a terminal record,
    /// so a later send cannot make its parked watcher claim delivery.
    async fn drop_revoked_native_probe(&self, run_id: &str) {
        let Some(probe_id) = self.in_flight_probe_id(run_id) else {
            return;
        };
        if !self.probe_awaiting_turn_start(run_id, &probe_id)
            || self.take_in_flight_probe_if(run_id, &probe_id, |_| true).is_none()
        {
            return;
        }
        let detail = "native interrupt revoked the prompt before admission";
        self.set_probe_lifecycle_detail(&probe_id, ProbeDeliveryState::Dropped, Some(detail.to_owned()));
        self.surface_undelivered_probe(run_id, &probe_id, ProbeDeliveryState::Dropped, detail)
            .await;
    }

    async fn interrupt_native_generation_legacy(
        &self,
        run_id: &str,
        control: &dyn boss_engine_driver::BoundaryControl,
        budget: Option<&super::probe_interrupt::InterruptBudget<'_>>,
    ) -> Result<(u8, u8), InterruptPaneError> {
        let slot = self
            .worker_registry
            .slot_for_run(run_id)
            .ok_or(InterruptPaneError::UnknownRun)?;
        let driver = self.pane_input_driver(run_id).map_err(InterruptPaneError::Boundary)?;
        let plan = driver
            .interrupt_plan()
            .ok_or_else(|| InterruptPaneError::Boundary(anyhow::anyhow!("driver has no interrupt plan")))?;
        control.begin_interrupt().map_err(InterruptPaneError::Boundary)?;
        for attempt in 0..=plan.max_attempts {
            if control.interrupt_settled().map_err(InterruptPaneError::Boundary)? {
                self.drain_pending_probes(
                    run_id,
                    ProbeDeliveryState::Dropped,
                    "discarded by native turn cancellation",
                );
                control.finish_interrupt().map_err(InterruptPaneError::Boundary)?;
                return Ok((slot, attempt));
            }
            if attempt == plan.max_attempts {
                break;
            }
            let generation = control.interrupt_generation().map_err(InterruptPaneError::Boundary)?;
            self.deliver_interrupt_gesture_with_budget(run_id, Some(&plan), budget)
                .await?;
            // Keep queued probes until cancellation is confirmed. An
            // unconfirmed interrupt leaves the worker and its queue intact.
            let deadline = tokio::time::Instant::now() + plan.confirm_window;
            while tokio::time::Instant::now() < deadline {
                if self.worker_registry.slot_for_run(run_id) != Some(slot) {
                    return Err(InterruptPaneError::UnknownRun);
                }
                if control.interrupt_settled().map_err(InterruptPaneError::Boundary)? {
                    self.drain_pending_probes(
                        run_id,
                        ProbeDeliveryState::Dropped,
                        "discarded by native turn cancellation",
                    );
                    control.finish_interrupt().map_err(InterruptPaneError::Boundary)?;
                    return Ok((slot, attempt + 1));
                }
                let next = control.interrupt_generation().map_err(InterruptPaneError::Boundary)?;
                if next.is_some() && next != generation {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let detail = format!(
            "Escape did not settle the active generation and pending admissions after {} attempts; {}; worker left running",
            plan.max_attempts,
            control
                .unsettled_detail()
                .unwrap_or_else(|error| format!("could not read native state: {error:#}"))
        );
        Err(InterruptPaneError::Boundary(anyhow::anyhow!(detail)))
    }

    /// The driver-declared [`boss_engine_driver::InterruptPlan`] for `run_id`, or
    /// `None` when the run's driver cannot be resolved or declares itself
    /// uninterruptible.
    ///
    /// An unresolvable driver answers `None` rather than a default plan on
    /// purpose: guessing a gesture for an unknown agent is how one driver's
    /// keystroke gets typed into another's TUI, and the caller that needs a
    /// plan (the interrupting probe path) has a well-defined, visible failure
    /// for `None` — it says the driver cannot be interrupted instead of
    /// pretending otherwise.
    ///
    /// Collapses [`InterruptPlanLookup::NotInterruptible`] and
    /// [`InterruptPlanLookup::DriverUnresolved`] onto the same `None` — fine
    /// for [`Self::interrupt_worker_pane`], which falls back to a bare
    /// `Escape` either way, but wrong for a caller that must tell the two
    /// apart. Use [`Self::interrupt_plan_lookup`] there instead.
    pub(crate) fn interrupt_plan_for_run(&self, run_id: &str) -> Option<boss_engine_driver::InterruptPlan> {
        match self.interrupt_plan_lookup(run_id) {
            InterruptPlanLookup::Plan(plan) => Some(plan),
            InterruptPlanLookup::NotInterruptible | InterruptPlanLookup::DriverUnresolved => None,
        }
    }

    /// Like [`Self::interrupt_plan_for_run`], but keeps apart the two reasons
    /// a plan can be missing: a driver that was resolved and explicitly
    /// declares no interrupt mechanism, versus no driver resolving at all
    /// (missing execution row, unregistered slug, DB error). The interrupting
    /// probe path needs this distinction — every registered driver declares a
    /// runnable interrupt plan (`every_registered_driver_declares_a_runnable_interrupt_plan`),
    /// so in production a genuinely uninterruptible driver cannot occur; a
    /// `None` in practice almost always means the lookup itself failed, and
    /// telling the operator "this driver declares no interrupt mechanism" for
    /// what is actually a resolution failure points them at a permanent
    /// capability gap when the real, fixable problem is the lookup.
    pub(crate) fn interrupt_plan_lookup(&self, run_id: &str) -> InterruptPlanLookup {
        // The spawned resolver permits a legacy engine-default fallback;
        // an orphan pane with no execution must still fail visibly.
        if self.work_db.get_execution(run_id).is_err() {
            return InterruptPlanLookup::DriverUnresolved;
        }
        let Some(driver) =
            boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)
        else {
            return InterruptPlanLookup::DriverUnresolved;
        };
        match driver.interrupt_plan() {
            Some(plan) => InterruptPlanLookup::Plan(plan),
            None => InterruptPlanLookup::NotInterruptible,
        }
    }

    /// Deliver one interrupt **attempt** — the driver's key, repeated
    /// `plan.presses` times — into `run_id`'s pane, and arm the bounded
    /// turn-end recovery observer for a driver that needs one.
    ///
    /// This is the primitive both interrupt callers share: `bossctl agents
    /// interrupt` (one attempt, fire and forget) and the interrupting probe
    /// path (one attempt per retry, each followed by its own confirmation
    /// wait). Sharing it is what keeps "what Boss sends to interrupt this
    /// driver" in exactly one place — the driver's plan — rather than a
    /// hard-coded `Escape` at each site.
    ///
    /// `plan` is `None` for a run whose driver could not be resolved or
    /// declares no interrupt mechanism. Rather than refuse, this falls back
    /// to a single `Escape`, preserving the pre-existing behaviour of
    /// `bossctl agents interrupt` for such a run: that verb is an operator
    /// reaching for the same key they would press by hand, and it worked
    /// before any plan existed. Callers for which a missing plan is
    /// *meaningful* — the probe path, which must not claim to have
    /// interrupted a driver that declares it cannot be — check
    /// [`Self::interrupt_plan_for_run`] first and never reach here with
    /// `None`.
    ///
    /// The recovery snapshot is taken **before** the keys go out (see
    /// [`boss_engine_driver::InterruptRecoverySnapshot`] for why), and the
    /// observer runs detached — it does not delay this call. Claude and Codex
    /// arm nothing: their `prepare_interrupt_recovery` returns `None` because
    /// their cancelled turns reach the ordinary turn-boundary channel.
    pub(crate) async fn deliver_interrupt_gesture(
        &self,
        run_id: &str,
        plan: Option<&boss_engine_driver::InterruptPlan>,
    ) -> Result<u8, InterruptPaneError> {
        self.deliver_interrupt_gesture_with_budget(run_id, plan, None).await
    }

    pub(super) async fn deliver_interrupt_gesture_with_budget(
        &self,
        run_id: &str,
        plan: Option<&boss_engine_driver::InterruptPlan>,
        budget: Option<&super::probe_interrupt::InterruptBudget<'_>>,
    ) -> Result<u8, InterruptPaneError> {
        let Some(slot_id) = self.worker_registry.slot_for_run(run_id) else {
            return Err(InterruptPaneError::UnknownRun);
        };
        let recovery_prep = boss_engine_completion::driver_transcript::driver_for_spawned_execution(
            &self.work_db,
            run_id,
        )
        .and_then(|driver| {
            interrupt_recovery_prep::prepare(&self.work_db, driver.as_ref(), run_id).map(|snapshot| (driver, snapshot))
        });
        boss_engine_driver::send_interrupt_gesture(
            plan,
            &mut PaneInterruptSink {
                state: self,
                run_id,
                slot_id,
                budget,
            },
        )
        .await?;
        if let Some((driver, snapshot)) = recovery_prep {
            match self._self_weak.upgrade() {
                Some(arc_self) => {
                    let run_id = run_id.to_owned();
                    boss_task_scope::spawn(async move {
                        boss_engine_runtime::interrupt_recovery::run_interrupt_recovery(
                            driver,
                            run_id,
                            snapshot,
                            super::worker_events::ServerEventSink(arc_self),
                        )
                        .await;
                    });
                }
                None => tracing::debug!(run_id, "interrupt recovery: ServerState already dropped; skipping"),
            }
        }
        Ok(slot_id)
    }

    /// One keypress into the run's pane via tmux `send-keys <key>`.
    /// Local workers without a tmux session identity fail closed.
    async fn send_interrupt_key(
        &self,
        run_id: &str,
        slot_id: u8,
        key: &str,
        budget: Option<&super::probe_interrupt::InterruptBudget<'_>>,
    ) -> Result<u8, InterruptPaneError> {
        let Some(pane) = self.worker_registry.pane_for_run(run_id) else {
            return Err(InterruptPaneError::UnknownRun);
        };
        let Some(session_name) = pane.tmux_session_name.filter(|name| !name.is_empty()) else {
            return Err(InterruptPaneError::Tmux(anyhow::anyhow!(
                super::pane_delivery::missing_session_identity_message(run_id, pane.slot_id)
            )));
        };
        let tmux = self
            .tmux_for_pane_delivery(run_id)
            .and_then(|tmux| self.guard_pane_input(run_id, tmux))
            .map_err(InterruptPaneError::Tmux)?;
        let result = tmux
            .send_key_if(&session_name, key, || {
                budget.is_none_or(|budget| budget.permit_key(self))
            })
            .await;
        if matches!(result, Ok(false)) {
            return Err(InterruptPaneError::DeadlineExceeded);
        }
        let result = result.map(|_| ());
        self.settle_pane_input_failure(run_id, &result).await;
        result.map(|_| slot_id).map_err(InterruptPaneError::Tmux)
    }

    /// Resolve `id` (a short-form or canonical work-item identifier) and ask
    /// the app to reveal its card. Bare short ids use chat resolution: a
    /// globally unique match or the conversation product. Remaining ties are
    /// [`RevealItemError::Ambiguous`] (with non-terminal candidates ordered
    /// first for the picker). The app's currently viewed product is not a
    /// fallback. Returns the canonical id on success so `bossctl reveal` can
    /// confirm what was highlighted.
    pub async fn reveal_work_item(&self, id: &str) -> Result<String, RevealItemError> {
        let canonical_id = match self.resolve_work_item_id_for_reveal(id).await {
            Ok(resolved) => resolved,
            Err(err @ (RevealItemError::NotFound(_) | RevealItemError::Resolution(_))) => {
                if let Ok(Some(deleted_reason)) = self.work_db.describe_deleted_work_item_for_reveal(id) {
                    return Err(RevealItemError::NotOnBoard(deleted_reason));
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        let item = match self.work_db.get_work_item(&canonical_id) {
            Ok(item) => item,
            Err(_) => {
                if let Ok(Some(deleted_reason)) = self.work_db.describe_deleted_work_item_for_reveal(&canonical_id) {
                    return Err(RevealItemError::NotOnBoard(deleted_reason));
                }
                return Err(RevealItemError::NotFound(id.to_owned()));
            }
        };
        let product_id = item.product_id().to_string();
        let product_slug = match self.work_db.get_work_item(&product_id) {
            Ok(boss_work_db::WorkItem::Product(prod)) => {
                if prod.status == "archived" {
                    return Err(RevealItemError::NotOnBoard(format!(
                        "Product \"{}\" is archived and is not shown on the board.",
                        prod.name
                    )));
                }
                prod.slug
            }
            _ => String::new(),
        };
        let canonical_id = match &item {
            boss_work_db::WorkItem::Task(t) | boss_work_db::WorkItem::Chore(t) => {
                let label = format_reveal_task_label(t, &product_slug);
                if t.deleted_at.is_some() {
                    return Err(RevealItemError::NotOnBoard(format!(
                        "{label} was deleted and is no longer on the board."
                    )));
                }
                if t.status == boss_protocol::TaskStatus::Archived {
                    return Err(RevealItemError::NotOnBoard(format!(
                        "{label} is archived and is not shown on the board."
                    )));
                }
                if t.board_folded_revision {
                    let Some(parent_id) = t.parent_task_id.as_deref() else {
                        return Err(RevealItemError::NotOnBoard(format!(
                            "{label} has no parent card on the board."
                        )));
                    };
                    match self.work_db.get_work_item(parent_id) {
                        Ok(boss_work_db::WorkItem::Task(parent) | boss_work_db::WorkItem::Chore(parent)) => {
                            if parent.deleted_at.is_some() {
                                return Err(RevealItemError::NotOnBoard(format!(
                                    "{label} cannot be shown on the board because its parent task was deleted."
                                )));
                            }
                            if parent.status == boss_protocol::TaskStatus::Archived {
                                return Err(RevealItemError::NotOnBoard(format!(
                                    "{label} cannot be shown on the board because its parent task is archived."
                                )));
                            }
                        }
                        _ => {
                            return Err(RevealItemError::NotOnBoard(format!(
                                "{label} cannot be shown on the board because its parent task was deleted."
                            )));
                        }
                    }
                }
                t.id.clone()
            }
            boss_work_db::WorkItem::Project(p) => p.id.clone(),
            boss_work_db::WorkItem::Product(p) => p.id.clone(),
        };
        let request = EngineToAppRequest::RevealWorkItem(RevealWorkItemInput {
            work_item_id: canonical_id.clone(),
            product_id,
        });
        // The app allows 3s for the product tree, then 3s for viewport confirmation.
        // Keep both named app deadlines inside the transport budget, with delivery margin.
        match self.send_to_app(request, Duration::from_secs(8)).await {
            Ok(EngineToAppResponse::RevealWorkItem { result: Ok(_) }) => Ok(canonical_id),
            Ok(EngineToAppResponse::RevealWorkItem { result: Err(err) }) => Err(RevealItemError::App(err)),
            Ok(other) => Err(RevealItemError::ResponseKindMismatch(format!("{other:?}"))),
            Err(err) => Err(RevealItemError::Send(err)),
        }
    }

    /// Validate `path` (must exist, be a regular readable file, and
    /// have a `.md`/`.markdown` extension) and ask the app to open it
    /// in the design-renderer window — the same in-app markdown
    /// surface File ▸ Open uses. Validation lives here, not in the
    /// app, so the SwiftUI layer stays a thin reader per the design
    /// note in [`boss_protocol::FrontendRequest::OpenDocument`].
    /// Powers `bossctl open`.
    pub async fn open_document(&self, path: &str) -> Result<(), OpenDocumentError> {
        let metadata = std::fs::metadata(path).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => OpenDocumentError::NotFound(path.to_owned()),
            _ => OpenDocumentError::NotReadable(path.to_owned()),
        })?;
        if !metadata.is_file() {
            return Err(OpenDocumentError::NotAFile(path.to_owned()));
        }
        if std::fs::File::open(path).is_err() {
            return Err(OpenDocumentError::NotReadable(path.to_owned()));
        }
        let is_markdown = Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
        if !is_markdown {
            return Err(OpenDocumentError::NotMarkdown(path.to_owned()));
        }
        let request = EngineToAppRequest::OpenDocument(OpenDocumentInput { path: path.to_owned() });
        match self.send_to_app(request, Duration::from_secs(5)).await {
            Ok(EngineToAppResponse::OpenDocument { result: Ok(_) }) => Ok(()),
            Ok(EngineToAppResponse::OpenDocument { result: Err(err) }) => Err(OpenDocumentError::App(err)),
            Ok(other) => Err(OpenDocumentError::ResponseKindMismatch(format!("{other:?}"))),
            Err(SendToAppError::NotRegistered | SendToAppError::AppDisconnected | SendToAppError::SessionWedged) => {
                Err(OpenDocumentError::NoAppSession)
            }
            Err(err) => Err(OpenDocumentError::Send(err)),
        }
    }

    /// Break-glass release of a worker slot the engine has NO live run
    /// tracked for — a leftover Ghostty viewer on a slot that has no
    /// live-tracked run. The engine has already terminal-failed or
    /// forgotten the run that used to occupy it. `bossctl agents retire-pane`
    /// resolves a crew name or run id to `slot_id` client-side before
    /// calling this. App viewer requests target the reported run identity.
    ///
    /// Refuses with [`RetirePaneError::LiveRunTracked`] when
    /// `LiveWorkerStateRegistry` still shows a live (non-terminal) run
    /// in `slot_id`, or — when live-state has nothing — when the slot's
    /// durable occupant ([`Self::hosted_pane_run_for_slot`]) is in a status
    /// that plausibly has a worker (`claimed`, `running`, `waiting_human`;
    /// see [`Self::durable_occupant_with_worker`]). That pane is not a husk,
    /// and tearing it down would kill a pane the engine still considers
    /// active; the caller must use `agents stop` instead. A durable
    /// occupant parked in `waiting_review` / `waiting_merge` has no worker
    /// by design, so it falls through to husk retirement. Also refuses with
    /// [`RetirePaneError::LiveProcessCorroborated`] when the registry
    /// has a *terminal* entry contradicted by the worker's own hook
    /// stream showing real recent activity — same reasoning, weaker
    /// bookkeeping. [`RetirePaneError::LiveRunTracked`] comes either from
    /// the live-state guard or, when live-state is empty, from
    /// [`Self::durable_occupant_with_worker`]. [`RetirePaneError::LiveProcessCorroborated`]
    /// still requires a live-state entry. Durable occupancy that live tmux
    /// cannot corroborate refuses with
    /// [`RetirePaneError::OccupancyInconclusive`] and does not release
    /// claims or detach the viewer.
    ///
    /// When there is no live-state entry at all but durable state
    /// (`work_runs.shell_pid` plus the execution's own row) corroborates
    /// a still-running process for an execution terminalized by
    /// inference (`orphaned`/`abandoned`) — the shape a worker the
    /// engine lost track of takes, and the one `agents stop` reaches via
    /// its own durable fallback — this does not refuse: it performs that
    /// same durable-state teardown ([`Self::release_worker_pane`]) and
    /// completes the retirement.
    ///
    /// Otherwise (no live-state entry and no durable evidence at all —
    /// a genuine husk) inventories viewers for this slot and detaches each
    /// by run id. A delayed request cannot detach a replacement viewer.
    /// Bookkeeping cleanup is scoped to the retiring execution.
    pub async fn retire_pane(&self, slot_id: u8) -> Result<(), RetirePaneError> {
        let mut retiring_run = None;
        if let Some(state) = self.live_worker_states.get(slot_id) {
            retiring_run = Some(state.run_id.clone());
            // Guard 1 (bookkeeping): the engine still considers this run live.
            if !state.activity.is_terminal() {
                return Err(RetirePaneError::LiveRunTracked {
                    slot_id,
                    run_id: state.run_id,
                });
            }
            // Guard 2 (reality): the engine considers the run finished, but
            // the OS and the worker's hook stream disagree. This is the last
            // check before an irreversible SIGTERM of the worker's process
            // group, and it is deliberately independent of the bookkeeping
            // guard above — the 2026-07-26 incident was precisely a case of
            // the bookkeeping being uniformly wrong.
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            if let Some(evidence) = boss_engine_runtime::husk_pane_sweep::live_process_evidence(&state, now) {
                tracing::warn!(
                    slot_id,
                    run_id = %state.run_id,
                    activity = state.activity.as_str(),
                    %evidence,
                    "retire_pane: refusing to retire — the live-state entry is terminal but the worker \
                     process is demonstrably alive; killing it would destroy in-flight work",
                );
                return Err(RetirePaneError::LiveProcessCorroborated {
                    slot_id,
                    run_id: state.run_id,
                    evidence,
                });
            }
        } else {
            match self.hosted_pane_run_for_slot(slot_id).await {
                SlotOccupancy::Occupied(run_id) => {
                    retiring_run = Some(run_id.clone());
                    match self.durable_occupant_with_worker(&run_id) {
                        Ok(Some(status)) => {
                            // Durable occupancy says a run that plausibly has a worker
                            // still holds this slot, even though live-state has nothing.
                            // Retiring it as a husk would tear down a worker the engine
                            // lost track of rather than a leftover viewer.
                            tracing::warn!(
                                slot_id,
                                run_id = %run_id,
                                %status,
                                "retire_pane: refusing — no live-state entry, but the slot's durable occupant still \
                                 plausibly has a worker",
                            );
                            return Err(RetirePaneError::LiveRunTracked { slot_id, run_id });
                        }
                        Err(err) => {
                            tracing::warn!(
                                slot_id,
                                run_id = %run_id,
                                error = %format!("{err:#}"),
                                "retire_pane: refusing — durable occupancy of this slot could not be read",
                            );
                            return Err(RetirePaneError::OccupancyInconclusive {
                                slot_id,
                                reason: format!("could not read execution status: {err:#}"),
                            });
                        }
                        Ok(None) => {}
                    }
                    if let Some(evidence) = self.durable_live_process_evidence(&run_id) {
                        // Guard 3 (reality, with NO bookkeeping at all): the engine has no
                        // live-state entry for this slot, so guards 1 and 2 both had
                        // nothing to read — which is the state a wrongly-terminalized
                        // worker is always in, since the terminal path clears the entry.
                        // Occupancy comes from durable identity (live-state, worker
                        // registry, then `work_runs.agent_id`), never from the app's
                        // hosted-pane inventory.
                        //
                        // This is the same shape `agents stop` reaps via
                        // `release_worker_pane` (tmux identity, then the recorded
                        // pid): an execution terminalized by inference
                        // (`orphaned`/`abandoned`) whose worker is still alive. The
                        // reap runs here directly and completes the retirement.
                        // Guards 1 and 2 refuse outright: guard 1 is a run the
                        // engine considers live, and guard 2 is a terminal entry
                        // contradicted by the worker's own hook stream. Both are
                        // ambiguous or in-flight work that only an explicit
                        // `agents stop` should kill.
                        tracing::warn!(
                            slot_id,
                            run_id = %run_id,
                            %evidence,
                            "retire_pane: no live registry entry for this slot, but durable state shows an \
                             inferred-terminal execution with a still-alive worker process — reaping it via the \
                             same durable-state teardown `agents stop` uses, then completing the retirement",
                        );
                        let outcome = self.release_worker_pane(&run_id).await;
                        tracing::info!(
                            slot_id,
                            run_id = %run_id,
                            ?outcome,
                            "retire_pane: durable-state teardown completed for a terminal-entry-with-live-process pane",
                        );
                        return match outcome {
                            PaneReleaseOutcome::Reaped => Ok(()),
                            PaneReleaseOutcome::NoLiveWorker => Err(RetirePaneError::OccupancyInconclusive {
                                slot_id,
                                reason: format!("durable pid is alive but tmux teardown was refused for {run_id}"),
                            }),
                        };
                    }
                }
                SlotOccupancy::Inconclusive { reason, .. } => {
                    tracing::warn!(
                        slot_id,
                        %reason,
                        "retire_pane: refusing — durable occupancy of this slot could not be corroborated \
                         against live tmux; releasing claims or detaching the viewer would not be safe",
                    );
                    return Err(RetirePaneError::OccupancyInconclusive { slot_id, reason });
                }
                SlotOccupancy::Absent => {}
            }
        }
        self.check_retiring_slot_owner(slot_id, retiring_run.as_deref()).await?;
        // Inventory selects presentation identity only. Process/pool safety is
        // established above from engine state and durable tmux identity.
        let viewers = self
            .hosted_worker_viewers()
            .await
            .map_err(|message| RetirePaneError::App(EngineToAppError::Internal { message }))?;
        for pane in viewers
            .unwrap_or_default()
            .into_iter()
            .filter(|pane| pane.slot_id == slot_id)
        {
            self.check_retiring_slot_owner(slot_id, retiring_run.as_deref()).await?;
            self.detach_viewer(&pane.run_id, pane.slot_id)
                .await
                .map_err(|message| RetirePaneError::App(EngineToAppError::Internal { message }))?;
        }
        self.check_retiring_slot_owner(slot_id, retiring_run.as_deref()).await?;
        if let Some(run_id) = retiring_run {
            if let Some(worker_id) = boss_execution_contracts::try_worker_id_for_slot(slot_id) {
                self.execution_coordinator
                    .release_pool_claim_if_execution(&worker_id, &run_id)
                    .await;
            }
            self.live_worker_states.release_slot_for_run(&run_id);
            self.live_status_manager.stop_slot_for_run(slot_id, &run_id);
        }
        self.broadcast_live_worker_states().await;
        Ok(())
    }

    /// Refuse slot-scoped viewer operations if ownership changed during an await.
    async fn check_retiring_slot_owner(&self, slot_id: u8, run_id: Option<&str>) -> Result<(), RetirePaneError> {
        let holder = match boss_execution_contracts::try_worker_id_for_slot(slot_id) {
            Some(worker_id) => self.execution_coordinator.claim_holder(&worker_id).await,
            None => None,
        };
        let live = self.live_worker_states.get(slot_id);
        if let Some(owner) = holder.filter(|owner| Some(owner.as_str()) != run_id).or_else(|| {
            live.filter(|state| Some(state.run_id.as_str()) != run_id || !state.activity.is_terminal())
                .map(|state| state.run_id)
        }) {
            return Err(RetirePaneError::LiveRunTracked { slot_id, run_id: owner });
        }
        Ok(())
    }

    /// Ask the app which slots currently have a Ghostty viewer attached,
    /// then classify each against durable occupancy
    /// ([`Self::hosted_pane_run_for_slot`]) and
    /// [`Self::live_worker_states_snapshot`]: live,
    /// engine-lost-track-of-it-but-durably-alive (`LiveProcessNoRegistry`),
    /// durable status says a worker should exist (`DurableOccupantNoRegistry`),
    /// uncorroborated occupancy (`OccupancyInconclusive`), or a true husk.
    /// `ListHostedPanes` describes the viewer (summary,
    /// task title, which slots have a surface); it is not the occupancy
    /// oracle. Powers `bossctl agents list --all` and worker-reference
    /// resolution (crew name / slot id / run id) for every `agents` verb —
    /// both need to see a pane the live registry has dropped, including
    /// `LiveProcessNoRegistry` panes a husk-only view would hide.
    ///
    /// Returns an empty list (not an error) when no app session is
    /// registered — there is nothing to describe, and an operator running
    /// `agents list --all` against a headless/test engine shouldn't see
    /// a hard failure for a query that is inherently best-effort.
    pub async fn list_hosted_pane_statuses(&self) -> Result<Vec<HostedPaneStatus>, RetirePaneError> {
        let request = EngineToAppRequest::ListHostedPanes(ListHostedPanesInput {});
        let hosted = match self.send_to_app(request, Duration::from_secs(5)).await {
            Ok(EngineToAppResponse::ListHostedPanes { result: Ok(result) }) => result.panes,
            Ok(EngineToAppResponse::ListHostedPanes { result: Err(err) }) => {
                return Err(RetirePaneError::App(err));
            }
            Ok(other) => return Err(RetirePaneError::ResponseKindMismatch(format!("{other:?}"))),
            Err(SendToAppError::NotRegistered) => return Ok(Vec::new()),
            Err(err) => return Err(RetirePaneError::Send(err)),
        };
        let live_by_slot: std::collections::HashMap<u8, boss_protocol::LiveWorkerState> = self
            .live_worker_states_snapshot()
            .into_iter()
            .map(|state| (state.slot_id, state))
            .collect();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        let mut statuses = Vec::with_capacity(hosted.len());
        for pane in hosted {
            let occupancy = self.hosted_pane_run_for_slot(pane.slot_id).await;
            let display_run_id = match &occupancy {
                SlotOccupancy::Occupied(run_id) => run_id.clone(),
                SlotOccupancy::Inconclusive {
                    run_id: Some(run_id), ..
                } => run_id.clone(),
                SlotOccupancy::Inconclusive { run_id: None, .. } | SlotOccupancy::Absent => pane.run_id.clone(),
            };
            let state = match (live_by_slot.get(&pane.slot_id), occupancy) {
                // Durable occupancy (or live-state, which occupancy prefers)
                // says a non-terminal run holds this slot.
                (Some(state), _) if !state.activity.is_terminal() => HostedPaneState::Live,
                (Some(state), SlotOccupancy::Occupied(run_id)) if run_id == state.run_id => {
                    match boss_engine_runtime::husk_pane_sweep::live_process_evidence(state, now) {
                        Some(evidence) => {
                            tracing::warn!(
                                slot_id = pane.slot_id,
                                run_id = %state.run_id,
                                activity = state.activity.as_str(),
                                %evidence,
                                "pane classification: slot has a TERMINAL live-state entry but the worker \
                                 process is demonstrably alive; NOT a husk. The engine's own bookkeeping is \
                                 wrong for this slot — something terminalized a run whose process kept \
                                 working.",
                            );
                            HostedPaneState::LiveProcessNoRegistry { evidence }
                        }
                        None => HostedPaneState::Husk,
                    }
                }
                // No live-state (or live-state for a different run than
                // occupancy). Classify from durable occupancy of THIS slot,
                // never from the viewer's claimed `pane.run_id`.
                (_, SlotOccupancy::Occupied(run_id)) => match self.durable_occupant_with_worker(&run_id) {
                    Err(err) => {
                        tracing::warn!(
                            slot_id = pane.slot_id,
                            run_id = %run_id,
                            error = %format!("{err:#}"),
                            "pane classification: durable occupancy of this slot could not be read; NOT a husk",
                        );
                        HostedPaneState::OccupancyInconclusive {
                            evidence: format!("could not read execution status: {err:#}"),
                        }
                    }
                    Ok(Some(status)) => {
                        tracing::warn!(
                            slot_id = pane.slot_id,
                            run_id = %run_id,
                            %status,
                            "pane classification: the engine has no live-state entry for this slot, but \
                             durable status says a worker should exist; NOT a husk",
                        );
                        HostedPaneState::DurableOccupantNoRegistry {
                            status: status.to_string(),
                        }
                    }
                    Ok(None) => match self.durable_live_process_evidence(&run_id) {
                        Some(evidence) => {
                            tracing::warn!(
                                slot_id = pane.slot_id,
                                run_id = %run_id,
                                %evidence,
                                "pane classification: the engine has no live-state entry for this slot, but the \
                                 run's durably-recorded worker process is still alive; NOT a husk. This is a \
                                 re-adoption candidate for the sweep, and a `LiveProcessNoRegistry` pane for \
                                 `agents list --all` / worker-reference resolution — see \
                                 `boss_engine::worker_readoption`.",
                            );
                            HostedPaneState::LiveProcessNoRegistry { evidence }
                        }
                        None => HostedPaneState::Husk,
                    },
                },
                (_, SlotOccupancy::Inconclusive { reason, .. }) => {
                    tracing::warn!(
                        slot_id = pane.slot_id,
                        %reason,
                        "pane classification: durable occupancy of this slot could not be corroborated \
                         against live tmux; NOT a husk",
                    );
                    HostedPaneState::OccupancyInconclusive { evidence: reason }
                }
                // Viewer with no durable occupancy: leftover Ghostty surface.
                (_, SlotOccupancy::Absent) => HostedPaneState::Husk,
            };
            let crew_name = self
                .work_db
                .persona_display_name(&display_run_id)
                .unwrap_or_else(|error| {
                    tracing::warn!(run_id = %display_run_id, %error, "could not read hosted worker persona");
                    None
                })
                .unwrap_or_else(|| boss_protocol::placeholder_worker_name(&display_run_id));
            statuses.push(HostedPaneStatus {
                slot_id: pane.slot_id,
                run_id: display_run_id,
                crew_name,
                summary: pane.summary,
                task_title: pane.task_title,
                state,
            });
        }
        Ok(statuses)
    }

    /// Assess the current occupant of `slot_id` from durable identity
    /// rather than the app's hosted-pane inventory. Needed by `retire_pane`
    /// and `list_hosted_pane_statuses`, whose input is a slot rather than a
    /// run. ([`ServerState::hosted_pane_slot_for_run`] is a different
    /// question: it returns the slot a run was once recorded against, a
    /// historical hint that may since have been reassigned.)
    ///
    /// Order: live-state registry, then worker registry, then the newest
    /// local `work_runs` row whose `agent_id` maps to this slot. A
    /// `work_runs` candidate is accepted as [`SlotOccupancy::Occupied`]
    /// only when it is corroborated:
    ///
    /// - the execution's own newest local run
    ///   ([`boss_work_db::WorkDb::latest_local_agent_id_for_execution`],
    ///   the same row the pid probe reads) is still on this slot's worker
    ///   id, so an execution that resumed onto another slot is
    ///   [`SlotOccupancy::Absent`] here; and
    /// - its recorded tmux identity, when present, names this slot's
    ///   session and live tmux agrees
    ///   ([`boss_engine_runtime::tmux_adoption::observe_tmux_identity`]). An unparseable
    ///   or mismatched identity, a token mismatch, a missing session, or a
    ///   failed probe is [`SlotOccupancy::Inconclusive`]. Absent identity
    ///   is tolerated — inferred-terminal rows may have had it cleared
    ///   while the pid column still survives.
    pub(super) async fn hosted_pane_run_for_slot(&self, slot_id: u8) -> SlotOccupancy {
        if let Some(state) = self.live_worker_states.get(slot_id) {
            return SlotOccupancy::Occupied(state.run_id);
        }
        if let Some(run_id) = self.worker_registry.run_for_slot(slot_id) {
            return SlotOccupancy::Occupied(run_id);
        }
        let Some(worker_id) = boss_execution_contracts::try_worker_id_for_slot(slot_id) else {
            return SlotOccupancy::Absent;
        };
        let execution_id = match self.work_db.latest_local_execution_id_for_agent_id(&worker_id) {
            Ok(Some(execution_id)) => execution_id,
            Ok(None) => return SlotOccupancy::Absent,
            Err(err) => {
                tracing::debug!(
                    slot_id,
                    %err,
                    "hosted_pane_run_for_slot: could not read durable occupancy for this slot"
                );
                return SlotOccupancy::inconclusive(None, "durable occupancy read failed");
            }
        };
        match self.work_db.latest_local_agent_id_for_execution(&execution_id) {
            Ok(Some(current)) if current == worker_id => {}
            Ok(current) => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    current_agent_id = ?current,
                    "hosted_pane_run_for_slot: execution's newest run is no longer on this slot; \
                     not its occupant"
                );
                return SlotOccupancy::Absent;
            }
            Err(err) => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    %err,
                    "hosted_pane_run_for_slot: could not read the execution's newest run; occupancy inconclusive"
                );
                return SlotOccupancy::inconclusive(
                    Some(&execution_id),
                    "could not read the execution's newest local run",
                );
            }
        }
        match self.work_db.tmux_identity_for_execution(&execution_id) {
            Ok(Some(identity)) => {
                self.corroborate_recorded_tmux_identity(slot_id, &execution_id, &identity)
                    .await
            }
            Ok(None) => SlotOccupancy::Occupied(execution_id),
            Err(err) => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    %err,
                    "hosted_pane_run_for_slot: tmux identity read failed; occupancy inconclusive"
                );
                SlotOccupancy::inconclusive(Some(&execution_id), "tmux identity read failed")
            }
        }
    }

    /// Live-tmux half of a `work_runs` occupancy candidate: the recorded
    /// session must name this slot, and [`boss_engine_runtime::tmux_adoption::observe_tmux_identity`]
    /// must corroborate the token. Anything else is inconclusive.
    async fn corroborate_recorded_tmux_identity(
        &self,
        slot_id: u8,
        execution_id: &str,
        identity: &boss_work_db::TmuxIdentity,
    ) -> SlotOccupancy {
        match slot_from_tmux_session_name(&identity.session_name) {
            Some(hosted_slot) if hosted_slot != slot_id => {
                tracing::warn!(
                    slot_id,
                    execution_id,
                    hosted_slot,
                    session_name = %identity.session_name,
                    "hosted_pane_run_for_slot: tmux identity names a different slot; occupancy inconclusive"
                );
                return SlotOccupancy::inconclusive(
                    Some(execution_id),
                    format!(
                        "tmux identity names slot {hosted_slot} (session {})",
                        identity.session_name
                    ),
                );
            }
            None => {
                tracing::warn!(
                    slot_id,
                    execution_id,
                    session_name = %identity.session_name,
                    "hosted_pane_run_for_slot: tmux session name is unparseable; occupancy inconclusive"
                );
                return SlotOccupancy::inconclusive(
                    Some(execution_id),
                    format!("tmux session name {} is unparseable", identity.session_name),
                );
            }
            Some(_) => {}
        }
        let tmux = match self.tmux_for_pane_delivery(execution_id) {
            Ok(tmux) => tmux,
            Err(err) => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    error = %format!("{err:#}"),
                    "hosted_pane_run_for_slot: tmux probe unavailable; occupancy inconclusive"
                );
                return SlotOccupancy::inconclusive(Some(execution_id), "tmux probe unavailable");
            }
        };
        let session_exists = match tmux.list_sessions().await {
            Ok(sessions) => sessions.iter().any(|session| session.name == identity.session_name),
            Err(err) => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    error = %format!("{err:#}"),
                    "hosted_pane_run_for_slot: tmux session inventory unavailable; occupancy inconclusive"
                );
                return SlotOccupancy::inconclusive(Some(execution_id), "tmux session inventory unavailable");
            }
        };
        let observation = boss_engine_runtime::tmux_adoption::observe_tmux_identity(
            &tmux,
            &identity.session_name,
            &identity.spawn_token,
            session_exists,
        )
        .await;
        match observation.adoption_state {
            boss_protocol::TmuxAdoptionState::Adopted => SlotOccupancy::Occupied(execution_id.to_owned()),
            boss_protocol::TmuxAdoptionState::TokenMismatch => {
                tracing::warn!(
                    slot_id,
                    execution_id,
                    session_name = %identity.session_name,
                    "hosted_pane_run_for_slot: live tmux spawn token does not match; occupancy inconclusive"
                );
                SlotOccupancy::inconclusive(Some(execution_id), "live tmux spawn token does not match")
            }
            boss_protocol::TmuxAdoptionState::SessionMissing => {
                tracing::warn!(
                    slot_id,
                    execution_id,
                    session_name = %identity.session_name,
                    "hosted_pane_run_for_slot: recorded tmux session is missing; occupancy inconclusive"
                );
                SlotOccupancy::inconclusive(
                    Some(execution_id),
                    format!(
                        "recorded tmux session is missing; run `bossctl agents stop {execution_id}` to clear stale identity, then `bossctl agents retire-pane {slot_id}`"
                    ),
                )
            }
            boss_protocol::TmuxAdoptionState::ProbeUnavailable => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    session_name = %identity.session_name,
                    "hosted_pane_run_for_slot: live tmux probe failed; occupancy inconclusive"
                );
                SlotOccupancy::inconclusive(Some(execution_id), "live tmux probe failed")
            }
            boss_protocol::TmuxAdoptionState::NotTmuxHosted => {
                tracing::debug!(
                    slot_id,
                    execution_id,
                    "hosted_pane_run_for_slot: live tmux did not corroborate identity; occupancy inconclusive"
                );
                SlotOccupancy::inconclusive(Some(execution_id), "live tmux did not corroborate identity")
            }
        }
    }

    /// `Some(status)` when `run_id`'s execution is in a status that
    /// plausibly has a worker (`claimed`, `running`, `waiting_human`).
    /// Statuses parked on review/merge (`waiting_review`, `waiting_merge`)
    /// have no worker by design and are not included. Shared by
    /// `retire_pane`'s refusal and `list_hosted_pane_statuses`'s non-husk
    /// classification so the two cannot disagree.
    fn durable_occupant_with_worker(&self, run_id: &str) -> Result<Option<boss_protocol::ExecutionStatus>> {
        let status = self.work_db.get_execution(run_id)?.status;
        Ok((status.is_live() || status == boss_protocol::ExecutionStatus::Claimed).then_some(status))
    }

    /// Restart-robust counterpart to
    /// [`boss_engine_runtime::husk_pane_sweep::live_process_evidence`] for a run the engine
    /// has no `LiveWorkerState` for at all.
    ///
    /// `live_process_evidence` corroborates a pid against the worker's hook
    /// stream, and deliberately requires both halves — for a slot whose
    /// live-state entry still exists, "pid alive" alone would match a genuine
    /// husk (the pane's shell lingers after `claude` exits) and disable the
    /// sweep. Here there is no entry to read a hook stream from, so the test is
    /// different and narrower: the pid is alive AND the execution row is
    /// terminal *by inference* (`orphaned` / `abandoned`).
    ///
    /// That pairing is what distinguishes the two cases. A genuine husk's
    /// execution went terminal for a real reason — it completed, it was
    /// cancelled — and those statuses are excluded, so a lingering shell under
    /// a finished run is still retired exactly as before. An `orphaned` row
    /// with a live process is the engine's own guess contradicted by the OS,
    /// and killing it is how in-flight work is destroyed.
    ///
    /// `Some(evidence)` means "do not retire", with `evidence` naming the
    /// contradicting signal for the log.
    fn durable_live_process_evidence(&self, run_id: &str) -> Option<String> {
        let process = boss_engine_runtime::durable_liveness::probe_execution_worker(&self.work_db, run_id);
        let shell_pid = process.alive_pid()?;
        let execution = self.work_db.get_execution(run_id).ok()?;
        if !matches!(
            execution.status,
            boss_protocol::ExecutionStatus::Orphaned | boss_protocol::ExecutionStatus::Abandoned
        ) {
            return None;
        }
        Some(format!(
            "durably-recorded shell pid {shell_pid} is alive and execution status `{}` was \
             inferred, not decided",
            execution.status,
        ))
    }
}

/// Slot id encoded in a worker tmux session name (`boss-{slot_id}-{short_execution_id}`,
/// see `PaneSpawnRunner::tmux_worker_host`). `None` when the name does not
/// follow that shape.
pub(super) fn slot_from_tmux_session_name(session_name: &str) -> Option<u8> {
    let rest = session_name.strip_prefix("boss-")?;
    let (slot, _) = rest.split_once('-')?;
    slot.parse().ok()
}

/// How long a stopping spoke worker may take to exit before its session is killed.
const SPOKE_STOP_GRACE: Duration = Duration::from_secs(10);

impl ServerState {
    /// The host adapter that supervises `run_id`'s worker, when that worker
    /// belongs to a spoke assignment: `Ok(None)` for every other run, which
    /// keeps its local path. An assignment whose adapter cannot be resolved is
    /// an error rather than a silent fall back to a local pane that is not there.
    pub(super) async fn spoke_worker_adapter(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Option<Arc<dyn boss_execution_contracts::HostAdapter>>> {
        let Some(assignment) = self.work_db.spoke_assignment_for_execution(run_id)? else {
            return Ok(None);
        };
        if assignment.resolved {
            return Ok(None);
        }
        let provider = self.execution_coordinator.host_adapter_provider();
        let adapter = boss_engine_completion::remote_host::resolve_host_adapter(
            &self.work_db,
            provider.as_ref(),
            &assignment.host_id,
        )
        .await?;
        Ok(Some(adapter))
    }

    /// Ask a spoke worker's host to stop its session. A no-op for any other run.
    /// The answer is advisory: whether the worker is really gone is established
    /// by the host's own observation (`probe_remote_worker_alive`), never by this.
    pub(super) async fn stop_spoke_worker(&self, run_id: &str) {
        let adapter = match self.spoke_worker_adapter(run_id).await {
            Ok(Some(adapter)) => adapter,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(run_id, error = %format!("{err:#}"), "cannot reach the host of a spoke worker to stop it");
                return;
            }
        };
        // The adapter persists a stable Stop command. Releasing a pane must not
        // wait through the host grace period on every completion sweep; a lost
        // reply remains uncertain and the next call reuses that command.
        match tokio::time::timeout(
            std::time::Duration::from_secs(1),
            adapter.stop_worker(run_id, SPOKE_STOP_GRACE),
        )
        .await
        {
            Ok(Ok(outcome)) => tracing::info!(run_id, ?outcome, "asked a spoke host to stop its worker"),
            Ok(Err(err)) => tracing::warn!(run_id, error = %format!("{err:#}"), "stopping a spoke worker failed"),
            Err(_) => tracing::info!(
                run_id,
                "spoke stop remains pending; release continues with remote proof checks"
            ),
        }
    }

    /// Detach presentation for a worker whose tmux teardown was already verified.
    ///
    /// [`Self::hosted_pane_slot_for_run`] returns the slot this run was once
    /// given, not necessarily the slot it holds now — a leaked pool claim can
    /// have been reclaimed and reused by a different run in between. Every
    /// slot-scoped effect below is therefore conditioned on both occupancy
    /// oracles agreeing the slot is either unowned or owned by `run_id`: the
    /// pool that owns `worker_id` (main, automation, or review) and
    /// live-state. Acting unconditionally would tear down a newer occupant's
    /// viewer, pool claim and live state out from under it.
    pub(super) async fn detach_untracked_worker_viewer(&self, run_id: &str) -> PaneReleaseOutcome {
        self.live_worker_states.release_persona_for_run(run_id);
        if let Some(slot_id) = self.hosted_pane_slot_for_run(run_id) {
            let worker_id = boss_execution_contracts::try_worker_id_for_slot(slot_id);
            let pool_holder = match worker_id.as_deref() {
                Some(worker_id) => self.execution_coordinator.claim_holder(worker_id).await,
                None => None,
            };
            let pool_held_by_other = pool_holder.as_deref().is_some_and(|holder| holder != run_id);
            let live_held_by_other = self
                .live_worker_states
                .get(slot_id)
                .is_some_and(|state| state.run_id != run_id);
            if pool_held_by_other || live_held_by_other {
                tracing::warn!(
                    run_id,
                    slot_id,
                    pool_held_by_other,
                    live_held_by_other,
                    "detach_untracked_worker_viewer: the derived slot is occupied by a different \
                     live execution; skipping teardown so its viewer, pool claim and live state \
                     are left untouched",
                );
            } else {
                let request = EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
                    run_id: run_id.to_owned(),
                    slot_id,
                });
                if let Err(err) = self.send_to_app(request, PANE_RELEASE_ACK_TIMEOUT).await {
                    tracing::warn!(run_id, slot_id, ?err, "failed to detach untracked tmux viewer");
                }
                if let Some(worker_id) = worker_id.as_deref() {
                    self.execution_coordinator
                        .release_pool_claim_if_execution(worker_id, run_id)
                        .await;
                }
                self.live_worker_states.release_slot_for_run(run_id);
                self.live_status_manager.stop_slot_for_run(slot_id, run_id);
                self.broadcast_live_worker_states().await;
            }
        }
        self.forget_run_caches(run_id);
        self.forget_approval_watch(run_id);
        PaneReleaseOutcome::Reaped
    }
}

/// Collapse a spoke control outcome into the existing delivered/failed shape.
/// Delivery means the host wrote the bytes; like an unconfirmed pane write it
/// says nothing about consumption, and a refused or uncertain request is never
/// retried here.
fn spoke_delivery(outcome: boss_execution_contracts::ControlOutcome) -> Result<(), SendInputError> {
    use boss_execution_contracts::ControlOutcome::*;
    match outcome {
        Delivered(_) => Ok(()),
        Rejected { reason, .. } => Err(SendInputError::Host(format!("the host refused it: {reason}"))),
        Uncertain(reason) => Err(SendInputError::Host(format!(
            "the outcome is uncertain and it will not be resent automatically: {reason}"
        ))),
        NotSubmitted(reason) => Err(SendInputError::Host(format!("it was not sent: {reason}"))),
    }
}

#[cfg(test)]
mod spoke_control_tests {
    use super::*;
    use boss_execution_contracts::{ControlOutcome, WorkerLife, WorkerPane};

    fn pane() -> WorkerPane {
        WorkerPane {
            life: WorkerLife::Alive,
            session: "boss-token".into(),
            pane_id: "%1".into(),
            pid: Some(1),
            exit_code: None,
        }
    }

    #[test]
    fn only_a_delivered_request_succeeds_and_the_rest_say_what_happened() {
        assert!(spoke_delivery(ControlOutcome::Delivered(pane())).is_ok());
        let text = |outcome| spoke_delivery(outcome).unwrap_err().to_string();
        assert!(
            text(ControlOutcome::Rejected {
                reason: "worker is not running".into(),
                pane: None
            })
            .contains("refused")
        );
        assert!(text(ControlOutcome::Uncertain("no result".into())).contains("will not be resent"));
        assert!(text(ControlOutcome::NotSubmitted("host unavailable".into())).contains("not sent"));
    }
}
