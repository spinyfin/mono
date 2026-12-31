//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;

/// Corrective nudge sent when a worker's final message still emits the retired
/// legacy `[effort-escalation]` text marker instead of calling
/// `boss propose effort-escalation`.
pub const PROBE_LEGACY_EFFORT_ESCALATION_MARKER: &str = "The `[effort-escalation]` text marker is not supported and was NOT applied. \
To request an effort escalation, run:\n\
\"$BOSS_BIN\" propose effort-escalation --level <trivial|small|medium|large|max> --reason \"<why>\"\n\
Automatic application stops at `large`; a request for `max` is recorded and you should continue at the current level (only a human can set `max`).\n\
Otherwise, continue your work or finish and declare the run done.";

/// Circuit-breaker fingerprint for [`PROBE_LEGACY_EFFORT_ESCALATION_MARKER`].
pub const LEGACY_EFFORT_ESCALATION_MARKER_FINGERPRINT: &str = "legacy-effort-escalation-marker";

/// Result of [`WorkerCompletionHandler::finalize_effort_escalation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortEscalationFinalizeOutcome {
    /// Execution was cancelled and its pane/lease/slot released. Carries the
    /// ready successor execution id when the work item was auto-requeued.
    Released { successor_execution_id: Option<String> },
    /// Execution was already terminal — idempotent no-op.
    AlreadyTerminal,
    /// Storage error while releasing the execution.
    DbError,
}

/// True when `item` is one of the unresolved worker-signal attention kinds
/// that keep an execution parked awaiting coordinator/operator action.
/// Shared by [`WorkerCompletionHandler::try_unresolved_worker_signal_reason`]
/// and [`crate::parked_activity::NativeParkedActivity`] so the two cannot drift.
pub(crate) fn is_unresolved_worker_signal(item: &boss_protocol::WorkAttentionItem) -> bool {
    (item.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND
        || item.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND
        || item.kind == boss_engine_storage_values::attention_kinds::PR_METADATA_BASELINE_MISSING_ATTENTION_KIND)
        && item.status != "resolved"
}

impl WorkerCompletionHandler {
    /// Stage a tool call that had no completion at its turn boundary, or
    /// return `None` for an agy call that cannot change files and under the
    /// legacy end-turn waiting policy. Native waiting never treats a
    /// declaration as evidence of command completion.
    ///
    /// Still staged regardless of a wait: a tool the harness refused, a
    /// `boss propose` submission (its result must be observed), and anything
    /// left open by a run that declared `no-changes-needed`.
    pub fn stage_unobserved_command(
        &self,
        execution_id: &str,
        command: &str,
    ) -> Option<crate::codex_unobserved_command::RecordOutcome> {
        let (is_running, command) = match command.strip_prefix(driver::agy::RUNNING_COMMAND_TAG) {
            Some(call) => (true, call),
            None => (false, command),
        };
        if driver::agy::unobserved_call_cannot_change_files(command)
            && self
                .feature_flags
                .is_enabled(feature_flags::AGY_FILE_SAFE_CALLS_DO_NOT_BLOCK_NO_OP_FLAG)
        {
            tracing::info!(
                execution_id,
                command,
                "unobserved_command: call cannot change files; not staged",
            );
            return None;
        }
        let excused = self
            .feature_flags
            .is_enabled(feature_flags::END_TURN_WHILE_WAITING_FLAG)
            && !self
                .feature_flags
                .is_enabled(feature_flags::NATIVE_COMMAND_WAITING_FLAG)
            && !command.starts_with(driver::agy::REFUSED_TOOL_PREFIX)
            && !crate::proposal_channel_error::is_boss_propose_submit_command(&serde_json::json!({"command": command}))
            && !self.worker_signalled_no_op(execution_id)
            && matches!(self.active_completion_wait(execution_id), Ok(Some(_)));
        if excused {
            tracing::info!(
                execution_id,
                command,
                "unobserved_command: command left running under a declared wait; not staged",
            );
            return None;
        }
        let outcome = if is_running
            && self
                .feature_flags
                .is_enabled(feature_flags::AGY_RUNNING_COMMANDS_PERSIST_NO_OP_BLOCK_FLAG)
        {
            self.staged_unobserved_commands.record_active(execution_id, command)
        } else {
            self.staged_unobserved_commands.record(execution_id, command)
        };
        Some(outcome)
    }

    /// Release an active Antigravity `run_command` after its matching
    /// `PostToolUse` arrives.
    pub fn resolve_unobserved_active_command(&self, execution_id: &str, command: &str) -> bool {
        self.staged_unobserved_commands.resolve_active(execution_id, command)
    }

    /// Release a live execution after an accepted `effort_escalation` proposal
    /// was auto-applied. Mirrors `finalize_declared_run_done`: takes the
    /// per-execution boundary lock, cancels the live execution with
    /// `CancelSource::EffortEscalation`, tears down the pane and releases the
    /// cube lease/slot, publishes terminal/work-item events, and kicks the
    /// scheduler so any ready successor dispatches at the new effort level.
    pub async fn finalize_effort_escalation(
        &self,
        execution_id: &str,
        detail: &str,
    ) -> EffortEscalationFinalizeOutcome {
        let lock = self.boundary_lock(execution_id);
        let _boundary = lock.lock().await;
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::error!(
                    execution_id,
                    ?err,
                    "effort_escalation finalize: execution lookup failed"
                );
                return EffortEscalationFinalizeOutcome::DbError;
            }
        };
        if !execution.status.is_live() {
            return EffortEscalationFinalizeOutcome::AlreadyTerminal;
        }

        let teardown = self.begin_teardown(&execution.id);
        let release = match self
            .work_db
            .release_execution_for_effort_escalation(&execution.id, detail)
        {
            Ok(Some(release)) => release,
            Ok(None) => return EffortEscalationFinalizeOutcome::AlreadyTerminal,
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "effort_escalation finalize: failed to release execution in DB",
                );
                return EffortEscalationFinalizeOutcome::DbError;
            }
        };

        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        crate::structured_output::clear_all(&self.structured_output_dir, &execution.id);
        self.finish_worker_teardown(
            &execution.id,
            &release.cancelled_execution.work_item_id,
            release.released_lease_id.as_deref(),
            release.released_workspace_path.as_deref().map(std::path::Path::new),
            "effort_escalation_released",
            teardown,
        )
        .await;

        let work_item_id = release.cancelled_execution.work_item_id.clone();
        self.publisher
            .publish(
                &release.cancelled_execution.id,
                &work_item_id,
                release.cancelled_execution.status.as_str(),
                "effort_escalation_released",
            )
            .await;
        if let Some(work_item) = release.work_item.as_ref() {
            self.publisher
                .publish_work_item_changed(work_item.product_id(), &work_item_id, "effort_escalation_released")
                .await;
        }
        self.publisher.kick_scheduler();

        let successor_execution_id = release.successor_execution.map(|exec| exec.id);
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %work_item_id,
            successor_execution_id = ?successor_execution_id,
            "effort_escalation finalize: released live execution, pane, and lease for next dispatch",
        );
        EffortEscalationFinalizeOutcome::Released { successor_execution_id }
    }

    /// Whether the worker's final assistant message still carries the retired
    /// `[effort-escalation]` text marker and no `effort_escalation` proposal
    /// exists for this execution. This check only selects the corrective reply
    /// ([`PROBE_LEGACY_EFFORT_ESCALATION_MARKER`]): the marker's fields are
    /// never parsed or applied and nothing is recorded.
    pub(super) async fn detect_legacy_effort_escalation_marker(&self, execution: &crate::work::WorkExecution) -> bool {
        let crate::finalize_passes::AssistantTurnRead::Turns(turns) =
            self.read_assistant_text_turns(&execution.id).await
        else {
            return false;
        };
        let has_marker = turns
            .last()
            .is_some_and(|turn| turn.lines().any(|line| line.trim().starts_with("[effort-escalation]")));
        if !has_marker {
            return false;
        }
        let already_proposed = self
            .work_db
            .list_worker_proposals_for_execution(&execution.id, ProposalKind::EffortEscalation)
            .ok()
            .is_some_and(|rows| !rows.is_empty());
        if !already_proposed {
            tracing::warn!(
                execution_id = %execution.id,
                work_item_id = %execution.work_item_id,
                "retired [effort-escalation] text marker in the final message; sending a corrective reply",
            );
        }
        !already_proposed
    }

    /// Shared fallback-hit recorder every proposal-backed seam uses: bumps
    /// `counter` and logs a WARN carrying the seam name, the signal/marker
    /// kind, and `detail` — a channel-neutral description of what triggered
    /// the legacy path. For the follow-ups seam, which has no single marker
    /// line, `detail` names which legacy source fired
    /// (`"reconcile_task_followups"` for the structured-output artifact —
    /// see [`Self::record_followup_fallback_hit`]).
    ///
    /// `reason` is the human-readable statement of *why* the legacy path
    /// fired, logged verbatim in the WARN — callers that only ever hit the
    /// "no proposal row at all" case pass the fixed message below via
    /// [`Self::record_proposal_fallback_hit_no_row`]; callers whose fallback
    /// can also be reached with a row present but undecidable (e.g.
    /// [`Self::record_automation_outcome_fallback_hit`]) pass a reason that
    /// says so, so the WARN doesn't contradict a more specific WARN logged
    /// moments earlier for the same event.
    pub(super) fn record_proposal_fallback_hit(
        &self,
        execution: &crate::work::WorkExecution,
        counter: &'static crate::metrics::CounterHandle,
        seam: &str,
        kind: &str,
        detail: &str,
        reason: &str,
    ) {
        counter.inc(&self.metrics);
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            seam,
            kind,
            detail,
            reason,
            "legacy detection path fired instead of the proposal path",
        );
    }

    /// Convenience wrapper for the common case: no `worker_proposals` row
    /// existed at all for this execution/kind, so the legacy path is the
    /// only source of truth. See [`Self::record_proposal_fallback_hit`].
    pub(super) fn record_proposal_fallback_hit_no_row(
        &self,
        execution: &crate::work::WorkExecution,
        counter: &'static crate::metrics::CounterHandle,
        seam: &str,
        kind: &str,
        detail: &str,
    ) {
        self.record_proposal_fallback_hit(
            execution,
            counter,
            seam,
            kind,
            detail,
            "no worker_proposals row found for this execution/kind",
        );
    }

    /// Count one legacy-chain hit for the follow-ups seam and log a WARN.
    /// Called once per genuinely new follow-up the legacy structured-output
    /// artifact recorded (i.e. once per member `crate::pr_transition`'s
    /// followups block actually inserted, not once per call — a
    /// `followup_task` proposal already covering that member's
    /// `proposed_name` is filtered out for free by
    /// [`crate::work::WorkDb::reconcile_attentions`]'s content dedup before
    /// this is reached). `source` names which legacy path fired.
    pub(super) fn record_followup_fallback_hit(&self, execution: &crate::work::WorkExecution, source: &str) {
        self.record_proposal_fallback_hit_no_row(
            execution,
            &FOLLOWUP_FALLBACK_HIT,
            "followup_proposals_seam",
            "followup_task",
            source,
        );
    }

    /// Count one legacy-chain hit for the automation-triage-outcome seam
    /// (design implementation task 11) and log a WARN. Called by
    /// `finalize_automation_triage` only when `automation_outcome_proposals_seam`
    /// is on, no `automation_outcome` proposal existed for the execution, AND
    /// `finalize_automation_triage_run` actually recorded the legacy-derived
    /// outcome (`Ok(true)`). `detail` carries the same human-readable
    /// detail string the legacy path recorded onto the `automation_runs` row,
    /// so the WARN is diagnosable without a second lookup.
    ///
    /// `row_existed` distinguishes the two ways this fallback can be
    /// reached: `false` when no `automation_outcome` proposal row existed at
    /// all for the execution (the common case, same as every other seam's
    /// fallback), `true` when a row *did* exist but
    /// [`WorkerCompletionHandler::automation_outcome_from_proposal`] could not
    /// use it — the `list_worker_proposals_for_execution` error path or an
    /// unexpected `Proposed`/`Superseded`/`Expired` state — each of which
    /// already logged its own specific WARN moments earlier. Passing the
    /// right reason here keeps this WARN from asserting "no row found" on a
    /// path where a row was in fact found, which made the two situations
    /// impossible to tell apart in logs.
    pub(super) fn record_automation_outcome_fallback_hit(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        row_existed: bool,
    ) {
        let reason = if row_existed {
            "an automation_outcome worker_proposals row existed but was not in a decidable state \
             (see the preceding WARN for specifics); falling back to the legacy marker parser"
        } else {
            "no worker_proposals row found for this execution/kind"
        };
        self.record_proposal_fallback_hit(
            execution,
            &AUTOMATION_OUTCOME_FALLBACK_HIT,
            "automation_outcome_proposals_seam",
            "automation_outcome",
            detail,
            reason,
        );
    }

    /// Count one legacy-ladder hit for the PR-created-declaration seam only
    /// after a proposal-first read failed to cover a successful ladder
    /// finalization. Sources that only act on a pre-existing binding never
    /// reach this recorder.
    fn record_pr_created_fallback_hit(&self, execution: &crate::work::WorkExecution, source: &str, row_existed: bool) {
        let reason = if row_existed {
            "a pr_created worker_proposals row existed but could not be used (see the preceding WARN for specifics); falling back to the legacy PR-detection ladder"
        } else {
            "no worker_proposals row found for this execution/kind"
        };
        self.record_proposal_fallback_hit(
            execution,
            &PR_CREATED_FALLBACK_HIT,
            "pr_created_proposals_seam",
            "pr_created",
            source,
            reason,
        );
    }

    pub(super) fn record_pr_created_fallback_after_success(
        &self,
        execution: &crate::work::WorkExecution,
        source: &'static str,
        row_existed: bool,
        outcome: &StopOutcome,
    ) {
        let finalized = matches!(
            outcome,
            StopOutcome::PrDetected { .. } | StopOutcome::PrMerged { .. } | StopOutcome::ReviewerEnqueued { .. }
        );
        let terminal_policy = self.feature_flags.worker_terminal_policy();
        if terminal_policy.pr_created
            // Legacy revision prompts do not teach PR reporting.
            && (terminal_policy.normal_instructions
                || execution.kind != ExecutionKind::RevisionImplementation)
            && finalized
        {
            self.record_pr_created_fallback_hit(execution, source, row_existed);
        }
    }

    /// Consume this execution's staged `proposal_channel_error` (if any —
    /// see [`crate::proposal_channel_error`]), file an attention for it, and
    /// increment `worker_proposals.channel_error`. Design §"Failure
    /// semantics: degrade loudly": "the completion path records
    /// `proposal_channel_error` on the run outcome and files an
    /// engine-side attention, so the degradation is recorded, not inferred
    /// from prose." Best-effort: filing failures are logged and swallowed,
    /// never block completion.
    pub(super) async fn detect_and_file_proposal_channel_error(&self, execution: &crate::work::WorkExecution) {
        let Some(staged) = self.staged_proposal_channel_errors.take(&execution.id) else {
            return;
        };
        crate::proposal_channel_error::PROPOSAL_CHANNEL_ERROR.inc(&self.metrics);
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            command = %staged.command,
            error_text = %staged.error_text,
            "proposal_channel_error: worker's `boss propose` submission failed this Stop-boundary window",
        );

        let body = format!(
            "Worker's `boss propose` submission failed during this run.\n\n\
             - execution: `{execution_id}`\n\
             - work item: `{work_item_id}`\n\n\
             Command:\n\n```\n{command}\n```\n\n\
             Error:\n\n```\n{error_text}\n```\n\n\
             This is the proposal API's degrade-loudly path: the failure is recorded here rather \
             than being silently lost or inferred from prose. If the worker's transcript claims to \
             have proposed something (a followup, an escalation, a blocker) around this point, treat \
             that claim as unconfirmed and check `bossctl work proposals list --execution-id \
             {execution_id}` for what actually landed.",
            execution_id = execution.id,
            work_item_id = execution.work_item_id,
            command = staged.command,
            error_text = staged.error_text,
        );

        if let Err(err) = self
            .file_execution_attention(
                execution,
                crate::proposal_channel_error::PROPOSAL_CHANNEL_ERROR_ATTENTION_KIND,
                "Worker's proposal submission failed",
                body,
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "proposal_channel_error: failed to file attention item (non-fatal)",
            );
        }
    }

    /// File an attention item for every unobserved tool staged for
    /// `execution` — a Codex `command_execution` whose `item.started` (stdout) /
    /// `function_call` (rollout) was observed with no matching completion
    /// before a turn boundary, or an Antigravity parent `PreToolUse` with no
    /// matching `PostToolUse` at the claimed parent's idle Stop. See
    /// [`crate::codex_unobserved_command`].
    ///
    /// Content-keyed dedup on the command text: `staged_unobserved_commands`
    /// never clears, so this runs safely on every terminal Stop of the same
    /// execution without re-filing a command already surfaced. Transcript
    /// corroboration is read only for the first not-already-seen Antigravity
    /// tool.
    pub(super) async fn detect_and_file_unobserved_command_signal(&self, execution: &crate::work::WorkExecution) {
        let kind = crate::codex_unobserved_command::UNOBSERVED_COMMAND_ATTENTION_KIND;
        let commands = self.staged_unobserved_commands.list(&execution.id);
        let mut agy_context = None;
        for command in commands {
            let already_seen = self
                .work_db
                .list_attention_items(&execution.id)
                .map(|items| {
                    items
                        .iter()
                        .any(|i| i.kind == kind && i.body_markdown.contains(&command))
                })
                .unwrap_or(false);
            if already_seen {
                continue;
            }

            let (title, body) = if command.starts_with(boss_engine_driver::agy::REFUSED_TOOL_PREFIX) {
                if agy_context.is_none() {
                    let path = self.work_db.transcript_path_for_execution(&execution.id).ok().flatten();
                    let root = crate::driver_transcript::driver_for_spawned_execution(&self.work_db, &execution.id)
                        .and_then(|driver| driver.transcript_containment_root(&execution.id).ok().flatten());
                    agy_context = Some(crate::agy_tool_evidence::transcript_context(path, root).await);
                }
                (
                    "Antigravity left a tool unobserved",
                    format!(
                        "Antigravity emitted PreToolUse without a matching PostToolUse at the claimed parent's idle Stop (this includes calls made by native subagent conversations). The call may have been refused; a clean Stop does not prove it ran.\n\n{command}\n\nThe next no-changes-needed claim after this is refused: the declaration is discarded and the worker is asked to re-verify and declare again.\n\n{context}",
                        context = agy_context.as_deref().unwrap_or(""),
                    ),
                )
            } else {
                (
                    "Codex left a command unobserved",
                    format!(
                        "Codex started a shell command but Boss never observed its completion before the \
                         turn boundary (`item.started` with no `item.completed`).\n\n\
                         - execution: `{execution_id}`\n\
                         - work item: `{work_item_id}`\n\n\
                         Command:\n\n```\n{command}\n```\n\n\
                         Boss cannot confirm this command's outcome (exit code, output). Any claim in this \
                         run that depends on it — tests passing, a build succeeding, a `no-changes-needed` \
                         declaration — is treated as unconfirmed: the next no-changes-needed claim after this \
                         abandonment is refused: the declaration is discarded and the worker is asked to re-verify and declare again.",
                        execution_id = execution.id,
                        work_item_id = execution.work_item_id,
                    ),
                )
            };
            if let Err(err) = self.file_execution_attention(execution, kind, title, body).await {
                tracing::warn!(
                    execution_id = %execution.id,
                    command = %command,
                    ?err,
                    "codex_unobserved_command: failed to file attention item (non-fatal)",
                );
            }
        }
        self.detect_and_file_unobserved_command_overflow(execution).await;
    }

    /// File the one-time "audit trail overflowed" attention for `execution`
    /// once [`crate::codex_unobserved_command::MAX_COMMANDS_PER_EXECUTION`]
    /// has been exceeded — the operator-visible signal that Boss can no
    /// longer name every distinct command this execution has abandoned
    /// (`crate::codex_unobserved_command::UnobservedCommandTracker::overflowed`
    /// is sticky, so a matching sticky attention is the right shape here; the
    /// per-execution attention-list check below is what keeps this filed
    /// exactly once despite `overflowed` staying `true` on every later Stop).
    async fn detect_and_file_unobserved_command_overflow(&self, execution: &crate::work::WorkExecution) {
        if !self.staged_unobserved_commands.overflowed(&execution.id) {
            return;
        }
        let kind = crate::codex_unobserved_command::UNOBSERVED_COMMAND_OVERFLOW_ATTENTION_KIND;
        let already_filed = self
            .work_db
            .list_attention_items(&execution.id)
            .map(|items| items.iter().any(|i| i.kind == kind))
            .unwrap_or(false);
        if already_filed {
            return;
        }

        let body = format!(
            "This worker left more than \
             {max} distinct tool calls without matching completion in this run — the \
             audit trail stopped recording further ones by name.\n\n\
             - execution: `{execution_id}`\n\
             - work item: `{work_item_id}`\n\n\
             This does not weaken the no-changes-needed refusal gate, which does not depend on \
             this trail — but it does mean the list of abandoned commands surfaced as attention \
             items on this run is incomplete. Treat this run's completion claims with extra \
             scrutiny.",
            max = crate::codex_unobserved_command::MAX_COMMANDS_PER_EXECUTION,
            execution_id = execution.id,
            work_item_id = execution.work_item_id,
        );
        if let Err(err) = self
            .file_execution_attention(execution, kind, "Unobserved-tool audit trail overflowed", body)
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "codex_unobserved_command: failed to file overflow attention item (non-fatal)",
            );
        }
    }

    /// `Some(reason)` when `execution` has at least one *unresolved*
    /// (`status != "resolved"`) worker-escalation, blocker, or
    /// PR-metadata-baseline-missing attention item — the condition
    /// [`Self::nudge_or_park`] uses to suppress the "produce a PR"
    /// auto-nudge loop. `None` when there is none (never filed, or
    /// filed-and-resolved).
    ///
    /// Kind and unresolved status are the only predicates: the nudge breaker
    /// is never allowed to close this hold. [`Self::settle_worker_signal`]
    /// bounds only the worker-blocker and escalation holds. The
    /// baseline-missing hold lasts until a person resolves its attention item.
    /// A leftover worker blocker on a primary run that already has delivery
    /// the PR finalizer would accept is not this hold: it must not veto
    /// completion authority, the declaration ask, or unanswered-ask close.
    ///
    /// The one bounded reason is a completion report refused at the
    /// submission limit: the worker can add nothing, and
    /// [`Self::settle_run_at_report_limit`] ends the run within minutes. That
    /// path never consults this function, so an open signal, including the
    /// `boss propose blocked` a refused worker falls back to, cannot keep a
    /// run at the limit alive.
    pub(super) fn unresolved_worker_signal_reason(&self, execution: &crate::work::WorkExecution) -> Option<String> {
        self.try_unresolved_worker_signal_reason(execution).ok().flatten()
    }

    pub(super) fn try_unresolved_worker_signal_reason(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> anyhow::Result<Option<String>> {
        if self.settles_runs_at_report_limit() && self.work_db.pending_run_report_limit(&execution.id)?.is_some() {
            return Ok(Some(
                "the engine is settling this run after refusing its completion report at the limit".to_owned(),
            ));
        }
        let items = self.work_db.list_attention_items(&execution.id)?;
        let open: Vec<&str> = items
            .iter()
            .filter(|i| is_unresolved_worker_signal(i))
            .map(|i| i.kind.as_str())
            .collect();
        if open.is_empty() {
            return Ok(None);
        }
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG)
            && open
                .iter()
                .all(|kind| *kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
            && self.stale_blocker_yields_to_primary_delivery(execution)
        {
            return Ok(None);
        }
        Ok(Some(format!(
            "{} unresolved worker signal(s) pending coordinator action ({})",
            open.len(),
            open.join(", ")
        )))
    }

    /// `Some(reason)` when `hold_design_worker_while_plan_pending` is on and
    /// `execution` submitted the plan or is another run on the submitting work
    /// item, and the stored project plan is waiting on editorial
    /// review or an owner decision (`pending`, `escalated`, or
    /// `awaiting_merge_approval` with Merge plan signoff turned off). Returns
    /// `None` for `changes_requested` (the worker must revise), `approved`, no
    /// plan, a run on a different work item (including the design task when a
    /// revision submitted the plan), or any run when
    /// the hold flag is off.
    pub(super) fn awaiting_project_plan_decision_reason(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> Option<String> {
        if !self
            .feature_flags
            .is_enabled(crate::feature_flags::HOLD_DESIGN_WORKER_WHILE_PLAN_PENDING_FLAG)
        {
            return None;
        }
        let background_coordinator_enabled = self.feature_flags.is_enabled("background_coordinator");
        match self
            .work_db
            .awaiting_project_plan_decision_for_execution(&execution.id, background_coordinator_enabled)
        {
            Ok(reason) => reason,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "failed to check awaiting project-plan decision state; continuing without suppression",
                );
                None
            }
        }
    }

    /// Whether the worker declared that its run had nothing to produce —
    /// the "verified already done, nothing to commit/push/open a PR for"
    /// claim that closes a task without a PR.
    ///
    /// The only channel is the typed declaration: a `run_done` proposal
    /// carrying [`boss_protocol::RunDoneOutcome::NoChangesNeeded`]
    /// (`boss propose done --outcome no-changes-needed`), read from the
    /// durable stamp `apply_run_done` writes unconditionally — so this does
    /// not depend on the `run_done_proposals_seam` flag. That flag only
    /// governs whether the early Stop-boundary branch accepts the
    /// declaration; revisions take their own gated path.
    ///
    /// The worker's prose is never consulted: a run that stops
    /// without declaring is "gave up / not done" and falls through to the
    /// normal produce-a-PR nudge (and, if the worker cannot reach the
    /// engine at all, to the nudge breaker's visible failure — never to a
    /// no-op close inferred from silence).
    ///
    /// A `run_done` declaration with any *other* outcome is not a no-op
    /// claim: `delivered` and `blocked` say the opposite thing.
    ///
    /// Returns `false` on any read failure — absence of the signal must
    /// never be guessed at.
    pub(super) fn worker_signalled_no_op(&self, execution_id: &str) -> bool {
        match self.work_db.execution_run_done_outcome(execution_id) {
            Ok(Some(boss_protocol::RunDoneOutcome::NoChangesNeeded)) => true,
            Ok(_) => false,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "no-op claim: failed to read the run_done declaration; treating the run as undeclared",
                );
                false
            }
        }
    }
}
