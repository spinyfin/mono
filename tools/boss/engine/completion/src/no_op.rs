//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;

/// Unconfirmed calls named in one refusal; the rest are only counted.
const MAX_NAMED_CALLS: usize = 5;

/// Added to the refusal while a `run_command` is still running, because
/// declaring again cannot clear it.
const RUNNING_COMMAND_GUIDANCE: &str = "A command listed above is still running, and declaring again will be \
     refused until it exits. Wait for it to finish, or make it exit with a later command that it obeys itself \
     (a stop file it watches, or its own shutdown command). `kill`, `pkill` and `manage_task` cannot end it. \
     If nothing can make it exit, run `\"$BOSS_BIN\" propose done --outcome blocked --summary \"<the command \
     that is still running>\"` instead.";

/// Append the calls that have no confirmed result so the worker can resolve
/// them.
fn append_unconfirmed_calls(mut probe: String, unconfirmed: &[String], overflow: usize, running: bool) -> String {
    if unconfirmed.is_empty() && overflow == 0 {
        return probe;
    }
    probe.push_str("\n\nCalls with no confirmed result:");
    for call in unconfirmed.iter().take(MAX_NAMED_CALLS) {
        probe.push_str("\n- ");
        probe.push_str(call);
    }
    let more = unconfirmed
        .len()
        .saturating_sub(MAX_NAMED_CALLS)
        .saturating_add(overflow);
    if more > 0 {
        probe.push_str(&format!("\n- and {more} more"));
    }
    if running {
        probe.push_str("\n\n");
        probe.push_str(RUNNING_COMMAND_GUIDANCE);
    }
    probe
}

/// Why a `no-changes-needed` declaration was refused, together with any calls
/// that lacked a confirmed result.
pub(super) struct NoOpRefusal {
    reason: &'static str,
    unconfirmed: Vec<String>,
    overflow: usize,
    running: bool,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct PaneParkedFailure<'a> {
    teardown_reason: &'static str,
    attention_kind: &'a str,
    attention_title: &'a str,
    attention_body: String,
    publish_event: &'static str,
    log_label: &'a str,
    outcome: StopOutcome,
}

impl WorkerCompletionHandler {
    /// A worker's explicit no-op claim remains usable when GitHub cannot
    /// establish a head delta. Never describe that as a measured empty diff.
    pub(super) async fn try_revision_no_op(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: &str,
        contribution: ContributionEvidence,
    ) -> Option<StopOutcome> {
        tracing::info!(execution_id = %execution.id, ?contribution,
            "stop event: checking revision no-op before waiting for completion evidence");
        if !self.worker_signalled_no_op(&execution.id) {
            return None;
        }
        if let Some(refusal) = self.refuse_no_op_declaration(execution) {
            return Some(on_heap(|| self.nudge_refused_no_op(execution, refusal)).await);
        }
        let attention = Self::revision_no_op_attention_input(bound_pr_url, contribution);
        Some(on_heap(|| self.finalize_no_op_completion_retaining(execution, Some(contribution), Some(attention))).await)
    }

    pub(super) async fn nudge_refused_no_op(
        &self,
        execution: &crate::work::WorkExecution,
        refusal: NoOpRefusal,
    ) -> StopOutcome {
        if self.stranded_nudge_recovery() {
            let probe = append_unconfirmed_calls(
                refused_no_op_probe(refusal.reason),
                &refusal.unconfirmed,
                refusal.overflow,
                refusal.running,
            );
            return on_heap(|| self.nudge_refused_declaration(execution, &probe, "no_op_declaration_refused")).await;
        }
        let probe = append_unconfirmed_calls(
            NO_OP_DECLARATION_REFUSED_PROBE.to_owned(),
            &refusal.unconfirmed,
            refusal.overflow,
            refusal.running,
        );
        on_heap(|| {
            self.nudge_or_park(
                execution,
                &probe,
                "no_op_declaration_refused",
                None,
                StopOutcome::AwaitingInput,
            )
        })
        .await
    }

    /// Why the workspace does not allow closing a run without a PR, or `None`
    /// when its contribution is verified empty.
    pub(super) async fn workspace_contribution_blocker(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> Option<&'static str> {
        const UNVERIFIABLE: &str = "the engine could not verify that the workspace contribution is empty";
        let Some(path) = execution.workspace_path.as_deref() else {
            return Some(UNVERIFIABLE);
        };
        match self
            .workspace_diff_verifier
            .is_workspace_contribution_empty(std::path::Path::new(path))
            .await
        {
            Ok(true) => None,
            Ok(false) => Some("the workspace still contains uncommitted or unpublished changes"),
            Err(err) => {
                tracing::warn!(execution_id = %execution.id, ?err,
                    "done report: workspace contribution could not be verified");
                Some(UNVERIFIABLE)
            }
        }
    }

    /// The one guard every `no-changes-needed` acceptance path runs before
    /// closing a run as a no-op — the Stop-boundary paths (`on_stop_inner`'s
    /// primary arm, [`Self::try_revision_no_op`], and the declaration seam).
    /// Returns why the declaration is refused (plus any unconfirmed calls), or
    /// `None` to accept it.
    ///
    /// Refuses when (a) an unobserved tool is staged
    /// ([`crate::codex_unobserved_command::UnobservedCommandTracker::take_unresolved`]:
    /// read-and-clear for every driver, except that a still-running
    /// Antigravity `run_command` keeps refusing while its kill switch is on),
    /// or (b) for a revision, an observed contribution contradicts the claim
    /// (or the lookup failed, so the claim is unverifiable). Uses local DB
    /// reads and writes plus in-memory state, with no network I/O. This is
    /// not a pure predicate: refusal consumes the declaration.
    ///
    /// A refusal **consumes the declaration**: the durable `run_done` stamp
    /// is cleared, so a later Stop boundary cannot re-accept the same claim
    /// without the worker declaring again.
    pub(super) fn refuse_no_op_declaration(&self, execution: &crate::work::WorkExecution) -> Option<NoOpRefusal> {
        let (unconfirmed, overflow) = self.staged_unobserved_commands.take_unresolved_with_overflow(
            &execution.id,
            self.feature_flags
                .is_enabled(feature_flags::AGY_RUNNING_COMMANDS_PERSIST_NO_OP_BLOCK_FLAG),
        );
        let (reason, told) = if !unconfirmed.is_empty() || overflow > 0 {
            (
                "this run has unconfirmed tool execution evidence",
                "a command in this run has no confirmed result",
            )
        } else if execution.kind != ExecutionKind::RevisionImplementation {
            return None;
        } else {
            match self.work_db.get_revision_stop_contributed_head(&execution.id) {
                Ok(Some(head)) => match self.work_db.execution_pr_nudge_baseline(&execution.id) {
                    Ok(Some(before)) if before == head => return None,
                    Ok(_) => (
                        "the claim is contradicted by an observed contribution",
                        "this run was seen to add commits to the pull request, which contradicts having \
                         nothing to change",
                    ),
                    Err(err) => {
                        tracing::warn!(execution_id = %execution.id, ?err,
                            "no-op claim: nudge baseline read failed; refusing unverified claim");
                        (
                            "the contribution lookup failed, so the claim is unverified",
                            "the engine could not check whether this run added commits to the pull request",
                        )
                    }
                },
                Err(err) => {
                    tracing::warn!(execution_id = %execution.id, ?err,
                        "no-op claim: contribution lookup failed; refusing unverified claim");
                    (
                        "the contribution lookup failed, so the claim is unverified",
                        "the engine could not check whether this run added commits to the pull request",
                    )
                }
                Ok(None) => return None,
            }
        };
        tracing::warn!(execution_id = %execution.id, kind = %execution.kind, reason, ?unconfirmed, overflow,
            "no-op claim refused; consuming the declaration (the worker must declare again)");
        if let Err(err) = self.work_db.clear_no_changes_needed_declaration(&execution.id) {
            tracing::error!(execution_id = %execution.id, ?err,
                "no-op claim refused, but clearing the declaration failed");
        }
        Some(NoOpRefusal {
            reason: told,
            unconfirmed,
            overflow,
            running: self.staged_unobserved_commands.has_active(&execution.id),
        })
    }

    /// Finalize a sanctioned no-op by ending the execution and releasing its
    /// lease/pane. Work without an owned PR closes as done; an owner with a
    /// bound PR stays in review with contradiction attention instead. Revision
    /// no-ops retain their dedicated attention, except guide batches whose
    /// dispositions are reconciled in the transaction. Existing PR URLs are preserved.
    ///
    /// Idempotent against an already-finalized execution: the DB write
    /// returns `None` for a non-live row, which maps to `AlreadyTerminal`.
    pub(super) async fn finalize_no_op_completion(
        &self,
        execution: &crate::work::WorkExecution,
        contribution: Option<ContributionEvidence>,
        attention: Option<CreateAttentionItemInput>,
    ) -> StopOutcome {
        let declaration_id = match self.work_db.current_no_op_declaration_id(&execution.id) {
            Ok(Some(id)) => id,
            Ok(None) => return StopOutcome::AwaitingInput,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "no-op declaration lookup failed");
                return StopOutcome::DbError;
            }
        };
        on_heap(|| self.finalize_no_op_completion_for_declaration(execution, &declaration_id, contribution, attention))
            .await
    }

    pub(super) async fn finalize_no_op_completion_for_declaration(
        &self,
        execution: &crate::work::WorkExecution,
        declaration_id: &str,
        contribution: Option<ContributionEvidence>,
        attention: Option<CreateAttentionItemInput>,
    ) -> StopOutcome {
        if let Some(outcome) = on_heap(|| {
            self.try_complete_description_only_followup(execution, boss_protocol::RunDoneOutcome::NoChangesNeeded)
        })
        .await
        {
            return outcome;
        }
        // Both the proposal seam and the ordinary Stop path must verify a
        // primary workspace before accepting its no-changes-needed declaration.
        if should_enqueue_reviewer_for_primary(&execution.kind)
            && let Some(reason) = self.workspace_contribution_blocker(execution).await
        {
            if self.stranded_nudge_recovery() {
                if let Err(err) = self.work_db.clear_no_changes_needed_declaration(&execution.id) {
                    tracing::error!(execution_id = %execution.id, ?err,
                        "no-op declaration: failed to consume the refused declaration");
                }
                let refusal = NoOpRefusal {
                    reason,
                    unconfirmed: Vec::new(),
                    overflow: 0,
                    running: false,
                };
                return on_heap(|| self.nudge_refused_no_op(execution, refusal)).await;
            }
            return on_heap(|| {
                self.nudge_or_park(
                    execution,
                    PROBE_NO_PR,
                    NO_PR_FINGERPRINT,
                    None,
                    StopOutcome::AwaitingInput,
                )
            })
            .await;
        }
        let mut confirmed_merged_pr = None;
        if execution.kind == ExecutionKind::RevisionImplementation {
            let pr_url = self.resolve_bound_pr_url(execution);
            match on_heap(|| self.conflict_delivery_decision_for_no_op(execution, pr_url.as_deref())).await {
                ConflictDeliveryDecision::Failed(outcome) | ConflictDeliveryDecision::Unsettled(outcome) => {
                    return outcome;
                }
                ConflictDeliveryDecision::Merged => confirmed_merged_pr = pr_url,
                ConflictDeliveryDecision::ClosedUnmerged | ConflictDeliveryDecision::Proceed { .. } => {}
            }
        }
        // Captured before `record_worker_no_op_completion` below nulls
        // `workspace_path` in the same transaction that terminalizes the
        // execution — this path terminalizes a parked-live execution, so it
        // owns driver teardown.
        let workspace_path = execution.workspace_path.clone();
        // `None` (the plain task-implementation no-op path, which has no
        // bound PR at all) and `ProvenAbsent` both back a genuinely measured
        // empty diff. `Indeterminate` means GitHub's head check could not
        // establish a delta — the claim is the worker's alone, never
        // describe it as a measured empty diff (see `try_revision_no_op`).
        let detail = match contribution {
            None | Some(ContributionEvidence::ProvenAbsent) => {
                "Worker verified the assigned work was already done (empty diff — no changes \
                 needed); closed as a no-op without a PR."
            }
            Some(ContributionEvidence::Indeterminate) => {
                "Worker declared the assigned work was already done; the engine could not \
                 independently verify an empty diff (the baseline is unavailable or the GitHub \
                 head check was inconclusive); closed as a no-op without a PR."
            }
        };
        // The declaration and the completed driver validation must survive a
        // failed terminal write or an engine restart. Never infer this from
        // activity=idle, or let a later declaration reuse this proposal's proof.
        match self.work_db.mark_no_op_completion_ready(&execution.id, declaration_id) {
            Ok(true) => {}
            Ok(false) => {
                return match self.work_db.get_execution(&execution.id) {
                    Ok(current) if current.status.is_live() => StopOutcome::AwaitingInput,
                    Ok(_) => StopOutcome::AlreadyTerminal,
                    Err(_) => StopOutcome::DbError,
                };
            }
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "no-op completion: failed to persist validation");
                return StopOutcome::DbError;
            }
        }
        // Marked before the terminalizing write so no sweep can observe
        // this execution terminal-with-a-live-pane without also seeing
        // that its own teardown owns the pane — see `super::teardown`.
        let teardown = self.begin_teardown(&execution.id);
        let completion = match self.work_db.record_declared_worker_no_op_completion(
            &execution.id,
            declaration_id,
            confirmed_merged_pr.as_deref(),
            detail,
            attention,
        ) {
            Ok(Some(completion)) => completion,
            Ok(None) => {
                return match self.work_db.get_execution(&execution.id) {
                    Ok(current) if current.status.is_live() => StopOutcome::AwaitingInput,
                    Ok(_) => StopOutcome::AlreadyTerminal,
                    Err(_) => StopOutcome::DbError,
                };
            }
            Err(err) if err.is::<crate::work::ProjectPlanMissing>() => {
                return self.stop_for_missing_project_plan(&execution.id, &err).await;
            }
            Err(err) if err.is::<crate::work::ReviewRemediationIncomplete>() => {
                return self.stop_for_missing_review_outcomes(&execution.id, &err).await;
            }
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "no-op completion: failed to record",
                );
                return StopOutcome::DbError;
            }
        };
        // The selected attention item (when needed) was filed in
        // the SAME transaction as the terminal write above, so it is either
        // both true or neither happened — never a record claiming a closure
        // that didn't. Teardown (pane / driver / cube lease) runs next;
        // the frontend event is published only after that attempt, so the
        // interactive surface does not fire while release is still in flight.
        // The record itself does not claim that cube release succeeded —
        // `finish_worker_teardown` logs and continues on failure, leaving
        // a timed-out cube release to TTL reclamation.
        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        on_heap(|| {
            self.finish_worker_teardown(
                &execution.id,
                &completion.execution.work_item_id,
                completion.released_lease_id.as_deref(),
                workspace_path.as_deref().map(std::path::Path::new),
                "no_op",
                teardown,
            )
        })
        .await;
        let work_item_id = completion.execution.work_item_id.clone();
        let product_id = completion.work_item.product_id().to_string();
        let retained_in_review = match &completion.work_item {
            WorkItem::Task(task) | WorkItem::Chore(task) if task.status == boss_protocol::TaskStatus::InReview => {
                Some(task)
            }
            _ => None,
        };
        let event = if retained_in_review.is_some() {
            "worker_completion_refused"
        } else {
            "worker_no_op_completed"
        };
        if let Some(item) = completion.filed_attention_item.clone() {
            self.publisher
                .publish_frontend_event_on_product(&product_id, FrontendEvent::AttentionItemCreated { item })
                .await;
        }
        self.publisher
            .publish(
                &completion.execution.id,
                &work_item_id,
                completion.execution.status.as_str(),
                event,
            )
            .await;
        self.publisher
            .publish_work_item_changed(&product_id, &work_item_id, event)
            .await;
        if let Some(task) = retained_in_review {
            tracing::error!(execution_id = %execution.id, work_item_id = %work_item_id,
                "no-op completion contradicted by a bound PR; retained in review with attention");
            return StopOutcome::PrDetected {
                pr_url: task.pr_url.clone().unwrap_or_default(),
            };
        }
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %work_item_id,
            kind = %execution.kind,
            "no-op completion: task closed as done without a PR (work already done)"
        );
        StopOutcome::NoChangesNeeded { work_item_id }
    }

    /// Attention item and contribution evidence for a revision that
    /// declared `no_changes_needed` through the run-done proposal seam.
    /// Other execution kinds return `(None, None)`.
    ///
    /// Contribution is always [`ContributionEvidence::Indeterminate`]: this
    /// path is the declaration termination and must not call GitHub, so the
    /// record must not describe a measured empty diff.
    ///
    /// Durable sweep recovery intentionally uses the same conservative evidence:
    /// the ready stamp persists validation of the exact proposal, not the
    /// transient head measurement. After restart, a previously ProvenAbsent
    /// result is therefore recorded as Indeterminate. Recovery still rechecks
    /// local command/contribution evidence; a refusal consumes the declaration
    /// even without a new driver event, preventing a contradicted claim from
    /// being retried indefinitely by the sweep.
    pub(super) fn declared_run_done_no_op_inputs(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> (Option<ContributionEvidence>, Option<CreateAttentionItemInput>) {
        if execution.kind != ExecutionKind::RevisionImplementation {
            return (None, None);
        }
        let bound_pr_url = self
            .resolve_bound_pr_url(execution)
            .or_else(|| execution.pr_url.clone().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| "(unresolved parent PR)".to_owned());
        (
            Some(ContributionEvidence::Indeterminate),
            Some(Self::revision_no_op_attention_input(
                &bound_pr_url,
                ContributionEvidence::Indeterminate,
            )),
        )
    }

    /// Build the human-visible record that a `revision_implementation`
    /// closed as a sanctioned no-op without addressing its finding.
    ///
    /// Returns the item to insert rather than inserting it itself: the
    /// Stop-boundary caller threads it into
    /// [`Self::finalize_no_op_completion`], which commits the attention
    /// item and the terminal transition in one transaction so the record
    /// can never assert closure that did not happen. The body does not
    /// claim cube-lease or worker-slot release: those run after the
    /// transaction, and a failed or timed-out cube release is left to
    /// TTL reclamation.
    fn revision_no_op_attention_input(
        bound_pr_url: &str,
        contribution: ContributionEvidence,
    ) -> CreateAttentionItemInput {
        let evidence = match contribution {
            ContributionEvidence::ProvenAbsent => {
                "The bound PR's head SHA is unchanged from the dispatch-time snapshot."
            }
            ContributionEvidence::Indeterminate => {
                "The engine could not establish a head delta (the baseline is unavailable or the GitHub head check was inconclusive). No observed contribution contradicted the worker's claim; absence of a push was not independently verified."
            }
        };
        let body = format!(
            "This revision worker declared that it needed no code change, through the sanctioned \
             `boss propose done --outcome no-changes-needed` declaration. {evidence}\n\n\
             This is the worker's explicit claim that the review finding \
             needs no code change.\n\n\
             The revision has been closed as a declared no-op against {bound_pr_url}. \
             **The finding was declined rather than recorded as fixed.** Read the worker's final message to \
             judge whether declining it was right; re-dispatch the revision if it was not."
        );
        CreateAttentionItemInput {
            kind: REVISION_NO_OP_ATTENTION_KIND.to_owned(),
            title: "Revision closed without addressing its finding".to_owned(),
            body_markdown: body,
            ..Default::default()
        }
    }

    /// Finalize an execution whose driver reported its own terminal turn
    /// boundary as an unrecoverable error (see
    /// [`StopOutcome::DriverTerminalError`]). The worker process that
    /// produced this Stop has already exited — there is nothing left to
    /// nudge, wait on, or reconstruct a decision from. Marks the execution
    /// `failed`, releases its cube lease and pane, and files a human-visible
    /// attention item naming the provider's own diagnostic.
    ///
    /// Deliberately parallel to [`Self::finalize_no_op_completion`]'s
    /// teardown mechanics but with `failed` (not `completed`) status: the
    /// caller — [`crate::stop`]'s early gate in `on_stop_inner`
    /// — runs this BEFORE any kind-specific finalizer (automation triage,
    /// answer-agent, pr_review, the generic nudge loop), so a driver-reported
    /// fatal error can never reach the nudge path that used to re-prompt an
    /// already-dead process.
    ///
    /// Idempotent against an already-finalized execution: the DB write
    /// returns `None` for a non-live row, which maps to `AlreadyTerminal`.
    pub async fn finalize_driver_terminal_error(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
    ) -> StopOutcome {
        let body = format!(
            "The worker's own driver reported its terminal turn boundary as an unrecoverable \
             error, so the engine failed this execution instead of treating a dead process as a \
             clean completion or nudging it for a result it can never produce.\n\n\
             **Driver-reported error:**\n\n{detail}\n\n\
             The execution's cube lease and worker slot have been released."
        );
        let diagnostic = format!("driver reported terminal error: {detail}");
        self.finalize_pane_parked_failure(
            execution,
            &diagnostic,
            PaneParkedFailure::builder()
                .teardown_reason("driver_terminal_error")
                .attention_kind(DRIVER_TERMINAL_ERROR_ATTENTION_KIND)
                .attention_title("Worker failed: driver reported an unrecoverable error")
                .attention_body(body)
                .publish_event("worker_driver_terminal_error")
                .log_label("driver terminal error")
                .outcome(StopOutcome::DriverTerminalError {
                    detail: detail.to_owned(),
                })
                .build(),
        )
        .await
    }

    /// Requeue a provider-limited Stop (quota exhaustion or a short rate
    /// limit) while preserving the provider message and reset on the ended
    /// run. Other fatal errors keep [`Self::finalize_driver_terminal_error`].
    pub(super) async fn finalize_provider_limited(
        &self,
        execution: &crate::work::WorkExecution,
        recovered: &crate::stop::RecoveredFatalDriverDetail,
    ) -> StopOutcome {
        self.finalize_provider_limited_inner(execution, recovered, true).await
    }

    async fn finalize_provider_limited_inner(
        &self,
        execution: &crate::work::WorkExecution,
        recovered: &crate::stop::RecoveredFatalDriverDetail,
        record_driver_exhaustion: bool,
    ) -> StopOutcome {
        let Some(signal) = &recovered.signal else {
            return self.finalize_driver_terminal_error(execution, &recovered.raw).await;
        };
        let Some(driver) = recovered.driver_name.as_deref() else {
            return self.finalize_driver_terminal_error(execution, &recovered.raw).await;
        };
        let reason = format!("{driver} provider limit: {}", recovered.detail);
        if let Some(ended_at) = self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.activity_watermark_for_run(&execution.id))
            && let Err(error) = self
                .work_db
                .settle_provider_stall(&execution.id, Some(&ended_at), false)
        {
            tracing::warn!(execution_id = %execution.id, %error, "could not settle provider stall before requeue");
        }
        let teardown = self.begin_teardown(&execution.id);
        let requeue = if record_driver_exhaustion {
            self.work_db
                .requeue_provider_limit(&execution.id, driver, signal, recovered.now_epoch_s, &reason)
        } else {
            self.work_db.requeue_provider_limit_from_existing_hold(
                &execution.id,
                driver,
                signal,
                recovered.now_epoch_s,
                &reason,
            )
        };
        let exhausted = match requeue {
            Ok(crate::work::ProviderLimitRequeue::Requeued(_))
            | Ok(crate::work::ProviderLimitRequeue::OrphanedForRoleRecovery) => false,
            Ok(crate::work::ProviderLimitRequeue::RetryBudgetExhausted) => true,
            Ok(crate::work::ProviderLimitRequeue::AlreadySettled) => return StopOutcome::AlreadyTerminal,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "could not requeue provider-limited worker");
                return StopOutcome::DbError;
            }
        };
        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        if self
            .feature_flags
            .is_enabled(crate::feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
        {
            let probe_detail = if exhausted {
                "worker stopped by provider limit; retry budget exhausted"
            } else {
                "worker stopped by provider limit; execution requeued"
            };
            self.probe_queuer
                .drop_engine_probes_for_provider_limit(&execution.id, probe_detail);
            self.probe_queuer.clear_pending_probes(&execution.id, probe_detail);
        }
        crate::structured_output::clear_all(&self.structured_output_dir, &execution.id);
        self.finish_worker_teardown(
            &execution.id,
            &execution.work_item_id,
            execution.cube_lease_id.as_deref(),
            execution.workspace_path.as_deref().map(std::path::Path::new),
            if exhausted {
                "provider_limit_exhausted"
            } else {
                "provider_limit_requeued"
            },
            teardown,
        )
        .await;
        self.publisher
            .publish(
                &execution.id,
                &execution.work_item_id,
                if exhausted { "failed" } else { "orphaned" },
                if exhausted {
                    "provider_limit_exhausted"
                } else {
                    "provider_limit_requeued"
                },
            )
            .await;
        self.publisher.kick_scheduler();
        if exhausted {
            StopOutcome::DriverTerminalError {
                detail: format!("Bedrock rate-limit retry budget exhausted: {reason}"),
            }
        } else {
            StopOutcome::ProviderLimitRequeued {
                detail: format!("Requeued after {reason}"),
            }
        }
    }

    /// Classify a live execution as stopped by a provider quota/rate limit
    /// (observed from an interactive limit dialog in its pane, a driver failure
    /// hook, or failed nudge delivery carrying a provider limit signal) and
    /// requeue it through [`Self::finalize_provider_limited`].
    pub async fn try_requeue_live_provider_limited(
        &self,
        execution_id: &str,
        driver_name: &str,
        signal: crate::driver::ProviderLimitSignal,
        now_epoch_s: i64,
    ) -> Option<StopOutcome> {
        self.try_requeue_live_provider_limited_inner(execution_id, driver_name, signal, now_epoch_s, true)
            .await
    }

    /// Same as [`Self::try_requeue_live_provider_limited`], for signals taken
    /// from an existing quota hold rather than a freshly observed refusal.
    /// Preserves the existing exhaustion entry so a later healthy quota
    /// snapshot can still clear a `QuotaRead` hold.
    pub async fn try_requeue_live_provider_limited_from_existing_hold(
        &self,
        execution_id: &str,
        driver_name: &str,
        signal: crate::driver::ProviderLimitSignal,
        now_epoch_s: i64,
    ) -> Option<StopOutcome> {
        self.try_requeue_live_provider_limited_inner(execution_id, driver_name, signal, now_epoch_s, false)
            .await
    }

    async fn try_requeue_live_provider_limited_inner(
        &self,
        execution_id: &str,
        driver_name: &str,
        signal: crate::driver::ProviderLimitSignal,
        now_epoch_s: i64,
        record_driver_exhaustion: bool,
    ) -> Option<StopOutcome> {
        if !self
            .feature_flags
            .is_enabled(crate::feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
        {
            return None;
        }
        if self
            .work_db
            .provider_limit_suppressed(driver_name, &signal)
            .unwrap_or(false)
        {
            return None;
        }
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) if execution.status.is_live() => execution,
            Ok(_) => return Some(StopOutcome::AlreadyTerminal),
            Err(err) => {
                tracing::error!(
                    execution_id,
                    ?err,
                    "could not load execution for provider-limit requeue"
                );
                return Some(StopOutcome::DbError);
            }
        };
        let raw = signal.provider_message.clone();
        let detail = if signal.worker_error_class(now_epoch_s) == crate::driver::WorkerErrorClass::QuotaExhausted {
            crate::driver::format_quota_terminal_detail(driver_name, &signal)
        } else {
            raw.clone()
        };
        if execution.kind == ExecutionKind::Progression {
            if record_driver_exhaustion
                && let Err(err) =
                    self.work_db
                        .record_driver_exhaustion(driver_name, &execution.id, &signal, now_epoch_s)
            {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "could not record driver exhaustion for a provider-limited progression run",
                );
            }
            self.probe_queuer.drop_engine_probes_for_provider_limit(
                &execution.id,
                "worker stopped by provider limit; progression run failed",
            );
            return Some(self.finalize_progression(&execution, Some(&detail)).await);
        }
        let recovered = crate::stop::RecoveredFatalDriverDetail::builder()
            .detail(detail)
            .raw(raw)
            .signal(signal)
            .driver_name(driver_name)
            .now_epoch_s(now_epoch_s)
            .had_diagnostic(true)
            .build();
        Some(
            self.finalize_provider_limited_inner(&execution, &recovered, record_driver_exhaustion)
                .await,
        )
    }

    /// Finalize a completed remote worker whose structured-output artifact
    /// the engine could not pull off its host — [`boss_execution_contracts::CollectOutcome::Failed`]:
    /// positive proof (an invalid descriptor, or a copy that ran and failed)
    /// that the result sitting on the remote host cannot be trusted here.
    /// The worker itself may have finished cleanly; this is an engine-side
    /// retrieval failure, not a driver-reported error, so it gets its own
    /// attention kind/title/body rather than borrowing
    /// [`Self::finalize_driver_terminal_error`]'s language, which would tell
    /// the UI a false causal story ("the driver failed") for a cause that
    /// was actually "the engine couldn't copy the file".
    pub(super) async fn finalize_remote_collection_failure(
        &self,
        execution: &crate::work::WorkExecution,
        host_id: &str,
        reason: &str,
    ) -> StopOutcome {
        let detail = format!("remote structured-output collection failed on host {host_id}: {reason}");
        let body = format!(
            "The worker on remote host `{host_id}` reached its terminal turn boundary, but the \
             engine could not retrieve its structured-output result from that host — the driver \
             itself reported nothing wrong.\n\n\
             **Collection failure:**\n\n{reason}\n\n\
             The execution's cube lease and worker slot have been released."
        );
        self.finalize_pane_parked_failure(
            execution,
            &detail,
            PaneParkedFailure::builder()
                .teardown_reason("remote_collection_failed")
                .attention_kind(REMOTE_COLLECTION_FAILED_ATTENTION_KIND)
                .attention_title("Worker failed: remote result could not be collected")
                .attention_body(body)
                .publish_event("worker_remote_collection_failed")
                .log_label("remote collection failure")
                .outcome(StopOutcome::RemoteCollectionFailed { detail: detail.clone() })
                .build(),
        )
        .await
    }

    /// Shared teardown + fail-and-file-attention body for an execution the
    /// engine must terminalize for a reason that is not the worker's own
    /// driver reporting an error — parameterized by attention kind/title/body
    /// (and the teardown/publish event labels) so each failure class tells
    /// its own true story instead of all borrowing driver-terminal-error's.
    async fn finalize_pane_parked_failure(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        failure: PaneParkedFailure<'_>,
    ) -> StopOutcome {
        // Marked before the terminalizing write — see `super::teardown`.
        let teardown = self.begin_teardown(&execution.id);
        let completion = match self.work_db.fail_pane_parked_execution(&execution.id, detail) {
            Ok(Some(completion)) => completion,
            Ok(None) => return StopOutcome::AlreadyTerminal,
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "{}: failed to record execution failure", failure.log_label,
                );
                return StopOutcome::DbError;
            }
        };
        // The run is definitively over — drop every in-flight cache so
        // nothing lingers for this now-terminal execution.
        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        crate::structured_output::clear_all(&self.structured_output_dir, &execution.id);
        // The driver reported its process already dead, but "already dead"
        // is the driver's claim, not the engine's observation — the pane is
        // still mapped until `release_pane` reaps it. So this path takes the
        // same ordering as every other: pane, then driver state, then lease.
        // Previously it tore driver state down FIRST, which is exactly the
        // window in which a Codex process the driver mis-reported as dead
        // could refresh its auth token after the credential file had been
        // adopted back.
        self.finish_worker_teardown(
            &execution.id,
            &execution.work_item_id,
            execution.cube_lease_id.as_deref(),
            execution.workspace_path.as_deref().map(std::path::Path::new),
            failure.teardown_reason,
            teardown,
        )
        .await;

        if let Err(err) = self
            .file_execution_attention(
                execution,
                failure.attention_kind,
                failure.attention_title,
                failure.attention_body,
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "{}: failed to file attention item", failure.log_label,
            );
        }

        self.publisher
            .publish(
                &completion.id,
                &execution.work_item_id,
                completion.status.as_str(),
                failure.publish_event,
            )
            .await;
        tracing::error!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            kind = %execution.kind,
            detail,
            "{}: execution failed", failure.log_label,
        );
        failure.outcome
    }

    /// File a human-visible attention item recording that a reviewer worker
    /// exhausted its re-prompts without ever producing a readable
    /// `ReviewResult`, so its task stays in Doing pending recovery. Unlike
    /// [`Self::fail_for_unproductive_nudges`], this does NOT change the
    /// execution's terminal handling — the caller still finalises the reviewer
    /// pass — it only surfaces the give-up to the human. Best-effort: a filing
    /// failure is logged and swallowed.
    pub(super) async fn file_review_result_giveup_attention(
        &self,
        execution: &crate::work::WorkExecution,
        nudge_count: u32,
    ) {
        let body = format!(
            "The automated reviewer for this PR stopped {nudge_count} time(s) without writing a \
             valid ReviewResult — neither the structured-output artifact nor the transcript \
             fallback validated. The producing task remains in Doing until a replacement review \
             records a result."
        );
        // Execution-scoped (see `file_execution_attention`): mirrors the
        // nudge-breaker attention so `list_attention_items(&execution.id)`
        // surfaces it.
        if let Err(err) = self
            .file_execution_attention(
                execution,
                REVIEW_RESULT_GIVEUP_ATTENTION_KIND,
                "Reviewer produced no valid ReviewResult",
                body,
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "pr_review finalize: failed to file review-result give-up attention item",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_no_op_probe_lists_five_calls_and_counts_remainder_and_overflow() {
        let calls: Vec<String> = (1..=7).map(|i| format!("call-{i}")).collect();
        let probe = append_unconfirmed_calls(NO_OP_DECLARATION_REFUSED_PROBE.to_owned(), &calls, 0, false);
        for i in 1..=5 {
            assert!(probe.contains(&format!("\n- call-{i}")), "{probe}");
        }
        assert!(!probe.contains("\n- call-6"), "{probe}");
        assert!(probe.ends_with("\n- and 2 more"), "{probe}");

        let capped: Vec<String> = (1..=50).map(|i| format!("call-{i}")).collect();
        let probe = append_unconfirmed_calls(NO_OP_DECLARATION_REFUSED_PROBE.to_owned(), &capped, 7, false);
        assert!(probe.ends_with("\n- and 52 more"), "{probe}");
    }
}
