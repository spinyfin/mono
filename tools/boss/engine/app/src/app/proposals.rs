//! `FrontendRequest` handlers — the mediated worker→engine proposal API.
//!
//! Two verbs: `SubmitProposal` (write) and `ListProposals` (read). Both are
//! attributed from the same verified process identity. Ended executions
//! cannot read context or submit new work, but may replay a persisted
//! proposal with the same idempotency key.
//!
//! ## Attribution is derived, never declared
//!
//! The engine works out *which execution is proposing* from the socket
//! peer's pid, walked up the process tree to a registered worker run
//! ([`boss_engine_runtime::worker_registry`]). The caller's `run_id` — its own
//! `BOSS_RUN_ID` — is a **cross-check, not a credential**: if it disagrees
//! with what the peer resolved to, the call is refused. So a worker cannot
//! file a proposal against another run's work item by passing a different
//! id, and a command copy-pasted between two worker panes fails loudly
//! instead of misattributing.
//!
//! Attribution **fails closed**. A connection with no local peer pid (a
//! remote SSH worker, per design §"Non-goals") or a peer whose ancestry
//! holds no registered worker run is refused with a typed error rather than
//! admitted on trust. The design's open question — "fail closed for writes,
//! open for reads… or strictly closed?" — resolves to strictly closed here,
//! because opening it would let one worker read another's work item. An
//! attribution failure must be corrected before a proposal can be accepted.
//!
//! ## What this module does not do
//!
//! The apply pipeline itself is not here: `WorkDb::submit_worker_proposal`
//! (`boss_work_db::proposals`) runs it, inside the same transaction as the
//! insert, before this handler ever sees the returned row — see
//! `boss_work_db::proposal_apply`. Tier enforcement now exists: worker-classified
//! connections are gated by `worker_verb_decision` before dispatch when
//! `worker_rpc_tier` is on, and `SubmitProposal`/`ListProposals` are on the
//! worker allowlist. Their own peer-pid attribution is what additionally
//! confines a worker to its own work item, independently of the flag.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"Transport and authn" / §"CLI surface".

use super::*;

use boss_engine_proposal_validation::{
    PayloadValidationOptions, ValidatedPayload, select_idempotency_key, validate_payload_with_options,
    validate_project_plan_payload,
};
use boss_protocol::{
    ProposalErrorCode, ProposalFieldError, ProposalKind, ProposalSubmissionError, WaitProposalPayload,
};

use boss_metrics::Registry;
use boss_work_db::{SubmitWorkerProposalInput, SubmitWorkerProposalOutcome, WorkDb};

/// Product topic for publishing live attention events for `work_item_id`.
///
/// Board items resolve directly. A review-guide comparison maps through its
/// series root task. A comment maps through the commented artifact's owner.
fn product_id_for_attention_publish(work_db: &WorkDb, work_item_id: &str) -> anyhow::Result<String> {
    let owning_id = work_db.owning_work_item_id(work_item_id);
    Ok(work_db.get_work_item(&owning_id)?.product_id().to_owned())
}

// `SubmitProposal` counter families (design §"Seam migration map" /
// implementation task 13: "proposal counters registered in the metrics
// framework: submissions by kind, validation failures, rate-limit hits,
// fallback hits per seam"). The fourth family (fallback hits per seam)
// is declared per-seam as each seam migration lands (see
// `completion.rs`'s `worker_proposals.fallback_hit.*` counters); these
// three cover every `SubmitProposal` call regardless of which seam it
// belongs to.
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_ATTENTION,
    "worker_proposals.submitted.attention",
    "SubmitProposal accepted a proposal of kind `attention`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_EFFORT_ESCALATION,
    "worker_proposals.submitted.effort_escalation",
    "SubmitProposal accepted a proposal of kind `effort_escalation`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_BLOCKED,
    "worker_proposals.submitted.blocked",
    "SubmitProposal accepted a proposal of kind `blocked`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_DEFERRED_SCOPE,
    "worker_proposals.submitted.deferred_scope",
    "SubmitProposal accepted a proposal of kind `deferred_scope`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_FOLLOWUP_TASK,
    "worker_proposals.submitted.followup_task",
    "SubmitProposal accepted a proposal of kind `followup_task`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_AUTOMATION_OUTCOME,
    "worker_proposals.submitted.automation_outcome",
    "SubmitProposal accepted a proposal of kind `automation_outcome`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_PR_CREATED,
    "worker_proposals.submitted.pr_created",
    "SubmitProposal accepted a proposal of kind `pr_created`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_PROJECT_PLAN,
    "worker_proposals.submitted.project_plan",
    "SubmitProposal accepted a design worker's validated project plan.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REVIEW_REPORT,
    "worker_proposals.submitted.review_report",
    "SubmitProposal accepted a proposal of kind `review_report`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REVIEW_VERDICT,
    "worker_proposals.submitted.review_verdict",
    "SubmitProposal accepted a proposal of kind `review_verdict`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_FINDING_DISPOSITION,
    "worker_proposals.submitted.finding_disposition",
    "SubmitProposal accepted a proposal of kind `finding_disposition`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_FINDING_DECISION,
    "worker_proposals.submitted.finding_decision",
    "SubmitProposal accepted a proposal of kind `finding_decision`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_MERGE_INTENT_REVIEW,
    "worker_proposals.submitted.merge_intent_review",
    "SubmitProposal accepted a proposal of kind `merge_intent_review`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_RUN_DONE,
    "worker_proposals.submitted.run_done",
    "SubmitProposal accepted a proposal of kind `run_done` — a worker declared its run finished.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_WAIT,
    "worker_proposals.submitted.wait",
    "SubmitProposal accepted a proposal of kind `wait` — a worker declared a time-bounded wait.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_SUPERSEDE_REVISION,
    "worker_proposals.submitted.supersede_revision",
    "Progression replaced an unstarted revision with a rebase revision.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REVISE,
    "worker_proposals.submitted.revise",
    "SubmitProposal accepted a progression verb of kind `revise`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_PRECURSOR,
    "worker_proposals.submitted.precursor",
    "SubmitProposal accepted a progression verb of kind `precursor`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_DEPEND,
    "worker_proposals.submitted.depend",
    "SubmitProposal accepted a progression verb of kind `depend`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_UNDEPEND,
    "worker_proposals.submitted.undepend",
    "SubmitProposal accepted a progression verb of kind `undepend`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REDISPATCH,
    "worker_proposals.submitted.redispatch",
    "SubmitProposal accepted a progression verb of kind `redispatch`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_CLEAR_SIGNAL,
    "worker_proposals.submitted.clear_signal",
    "SubmitProposal accepted a progression verb of kind `clear_signal`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_ARCHIVE_REVISION,
    "worker_proposals.submitted.archive_revision",
    "SubmitProposal accepted a progression verb of kind `archive_revision`.",
);
boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_UNBLOCK,
    "worker_proposals.submitted.unblock",
    "SubmitProposal accepted a progression verb of kind `unblock`.",
);
boss_metrics::register_counter!(
    PROPOSAL_VALIDATION_FAILED,
    "worker_proposals.validation_failed",
    "SubmitProposal rejected a submission for ProposalErrorCode::ValidationFailed (payload schema).",
);
boss_metrics::register_counter!(
    PROPOSAL_RATE_LIMITED,
    "worker_proposals.rate_limited",
    "SubmitProposal rejected a submission for ProposalErrorCode::RateLimited (per-execution cap exhausted).",
);

boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REVIEW_GUIDE,
    "worker_proposals.submitted.review_guide",
    "SubmitProposal accepted a review-guide submission.",
);

/// Register every `SubmitProposal` counter handle with `registry`. Called
/// from [`crate::metrics_init::init_all`] at engine startup.
pub fn register_metrics(registry: &Registry) {
    registry.register_counter(&PROPOSAL_SUBMITTED_ATTENTION);
    registry.register_counter(&PROPOSAL_SUBMITTED_EFFORT_ESCALATION);
    registry.register_counter(&PROPOSAL_SUBMITTED_BLOCKED);
    registry.register_counter(&PROPOSAL_SUBMITTED_DEFERRED_SCOPE);
    registry.register_counter(&PROPOSAL_SUBMITTED_FOLLOWUP_TASK);
    registry.register_counter(&PROPOSAL_SUBMITTED_AUTOMATION_OUTCOME);
    registry.register_counter(&PROPOSAL_SUBMITTED_PR_CREATED);
    registry.register_counter(&PROPOSAL_SUBMITTED_PROJECT_PLAN);
    registry.register_counter(&PROPOSAL_SUBMITTED_REVIEW_GUIDE);
    registry.register_counter(&PROPOSAL_SUBMITTED_REVIEW_REPORT);
    registry.register_counter(&PROPOSAL_SUBMITTED_REVIEW_VERDICT);
    registry.register_counter(&PROPOSAL_SUBMITTED_FINDING_DISPOSITION);
    registry.register_counter(&PROPOSAL_SUBMITTED_FINDING_DECISION);
    registry.register_counter(&PROPOSAL_SUBMITTED_MERGE_INTENT_REVIEW);
    registry.register_counter(&PROPOSAL_SUBMITTED_REVIEW_OUTCOMES);
    registry.register_counter(&PROPOSAL_SUBMITTED_RUN_DONE);
    registry.register_counter(&PROPOSAL_SUBMITTED_WAIT);
    registry.register_counter(&PROPOSAL_SUBMITTED_REVISE);
    registry.register_counter(&PROPOSAL_SUBMITTED_SUPERSEDE_REVISION);
    registry.register_counter(&PROPOSAL_SUBMITTED_PRECURSOR);
    registry.register_counter(&PROPOSAL_SUBMITTED_DEPEND);
    registry.register_counter(&PROPOSAL_SUBMITTED_UNDEPEND);
    registry.register_counter(&PROPOSAL_SUBMITTED_REDISPATCH);
    registry.register_counter(&PROPOSAL_SUBMITTED_CLEAR_SIGNAL);
    registry.register_counter(&PROPOSAL_SUBMITTED_ARCHIVE_REVISION);
    registry.register_counter(&PROPOSAL_SUBMITTED_UNBLOCK);
    registry.register_counter(&PROPOSAL_VALIDATION_FAILED);
    registry.register_counter(&PROPOSAL_RATE_LIMITED);
}

boss_metrics::register_counter!(
    PROPOSAL_SUBMITTED_REVIEW_OUTCOMES,
    "worker_proposals.submitted.review_outcomes",
    "Structured review-finding outcome submissions.",
);

/// Increment the `worker_proposals.submitted.<kind>` counter for `kind`.
fn record_proposal_submitted(metrics: &Registry, kind: ProposalKind) {
    match kind {
        ProposalKind::Attention => PROPOSAL_SUBMITTED_ATTENTION.inc(metrics),
        ProposalKind::EffortEscalation => PROPOSAL_SUBMITTED_EFFORT_ESCALATION.inc(metrics),
        ProposalKind::Blocked => PROPOSAL_SUBMITTED_BLOCKED.inc(metrics),
        ProposalKind::DeferredScope => PROPOSAL_SUBMITTED_DEFERRED_SCOPE.inc(metrics),
        ProposalKind::FollowupTask => PROPOSAL_SUBMITTED_FOLLOWUP_TASK.inc(metrics),
        ProposalKind::AutomationOutcome => PROPOSAL_SUBMITTED_AUTOMATION_OUTCOME.inc(metrics),
        ProposalKind::PrCreated => PROPOSAL_SUBMITTED_PR_CREATED.inc(metrics),
        ProposalKind::ProjectPlan => PROPOSAL_SUBMITTED_PROJECT_PLAN.inc(metrics),
        ProposalKind::ReviewGuide => PROPOSAL_SUBMITTED_REVIEW_GUIDE.inc(metrics),
        ProposalKind::ReviewReport => PROPOSAL_SUBMITTED_REVIEW_REPORT.inc(metrics),
        ProposalKind::ReviewVerdict => PROPOSAL_SUBMITTED_REVIEW_VERDICT.inc(metrics),
        ProposalKind::FindingDisposition => PROPOSAL_SUBMITTED_FINDING_DISPOSITION.inc(metrics),
        ProposalKind::FindingDecision => PROPOSAL_SUBMITTED_FINDING_DECISION.inc(metrics),
        ProposalKind::MergeIntentReview => PROPOSAL_SUBMITTED_MERGE_INTENT_REVIEW.inc(metrics),
        ProposalKind::ReviewOutcomes => PROPOSAL_SUBMITTED_REVIEW_OUTCOMES.inc(metrics),
        ProposalKind::RunDone => PROPOSAL_SUBMITTED_RUN_DONE.inc(metrics),
        ProposalKind::Wait => PROPOSAL_SUBMITTED_WAIT.inc(metrics),
        ProposalKind::Revise => PROPOSAL_SUBMITTED_REVISE.inc(metrics),
        ProposalKind::SupersedeRevision => PROPOSAL_SUBMITTED_SUPERSEDE_REVISION.inc(metrics),
        ProposalKind::Precursor => PROPOSAL_SUBMITTED_PRECURSOR.inc(metrics),
        ProposalKind::Depend => PROPOSAL_SUBMITTED_DEPEND.inc(metrics),
        ProposalKind::Undepend => PROPOSAL_SUBMITTED_UNDEPEND.inc(metrics),
        ProposalKind::Redispatch => PROPOSAL_SUBMITTED_REDISPATCH.inc(metrics),
        ProposalKind::ClearSignal => PROPOSAL_SUBMITTED_CLEAR_SIGNAL.inc(metrics),
        ProposalKind::ArchiveRevision => PROPOSAL_SUBMITTED_ARCHIVE_REVISION.inc(metrics),
        ProposalKind::Unblock => PROPOSAL_SUBMITTED_UNBLOCK.inc(metrics),
    }
}

/// The execution a proposal call was attributed to, plus the work item it
/// is thereby scoped to.
///
/// `pub(super)`: [`attribute_caller`] is reused by `app::context` for
/// `GetWorkerContext`, which is attributed identically and refuses the same
/// way (see that module's doc comment).
pub(super) struct AttributedCaller {
    pub(super) execution_id: String,
    pub(super) work_item_id: String,
}

/// Resolve the calling connection to a specific execution.
///
/// The chain is: local peer pid → registered worker run (== execution id) →
/// cross-check against the caller's `BOSS_RUN_ID` → execution row → work
/// item. Any break in that chain is a typed refusal naming which link
/// failed, because the remediations differ: a remote worker cannot fix
/// anything, a mismatched env var can be corrected, and a pruned execution
/// means the run is over.
pub(super) fn attribute_caller(
    server_state: &ServerState,
    work_db: &WorkDb,
    peer_pid: Option<libc::pid_t>,
    claimed_run_id: &str,
) -> std::result::Result<AttributedCaller, ProposalSubmissionError> {
    attribute_peer(server_state, work_db, peer_pid, claimed_run_id, false)
}

// Submission may identify an ended peer only for a durable replay lookup.
fn attribute_peer(
    server_state: &ServerState,
    work_db: &WorkDb,
    peer_pid: Option<libc::pid_t>,
    claimed_run_id: &str,
    allow_replay_lookup: bool,
) -> std::result::Result<AttributedCaller, ProposalSubmissionError> {
    let Some(peer_pid) = peer_pid else {
        tracing::warn!(
            claimed_run_id,
            chain = "(empty)",
            "proposal attribution rejected: no local peer"
        );
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::NoLocalPeer,
            "this connection has no local socket peer, so the engine cannot verify which \
             execution is proposing. The proposal API is scoped to local workers in v1; a \
             remote worker must submit through its configured worker gateway or restore a local worker connection and retry. Printed text is not a proposal.",
        ));
    };

    // Log the whole walked chain whatever the outcome, so a rejection can be
    // diagnosed from the log alone (which pid matched, what each level was).
    let resolution = server_state.worker_registry.resolve_ancestry(peer_pid);
    let chain = resolution.describe_chain();
    let Some((matched_pid, resolved_run_id)) = resolution.matched else {
        tracing::warn!(
            peer_pid,
            claimed_run_id,
            %chain,
            "proposal attribution rejected: no registered worker run in the peer's process ancestry",
        );
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::AttributionUnresolved,
            format!(
                "no registered worker run was found in the process ancestry of peer pid \
                 {peer_pid}, so this call cannot be attributed to an execution. Proposals are \
                 accepted only from a live worker session."
            ),
        ));
    };

    // The cross-check. `BOSS_RUN_ID` never *grants* anything — it only has
    // the power to make a call fail — so a worker cannot reach another run's
    // work item by supplying its id.
    if claimed_run_id != resolved_run_id {
        tracing::warn!(
            peer_pid,
            claimed_run_id,
            matched_pid,
            resolved_run_id = %resolved_run_id,
            %chain,
            "proposal attribution rejected: BOSS_RUN_ID does not match the run the peer resolves to",
        );
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::AttributionMismatch,
            format!(
                "BOSS_RUN_ID is `{claimed_run_id}` but this connection resolves to run \
                 `{resolved_run_id}`. Proposals are attributed from the socket peer, not from \
                 the supplied id — check that the command is running in its own worker session \
                 and that BOSS_RUN_ID matches it."
            ),
        ));
    }

    if let Some(work_item_id) = server_state.propose_runs.work_item_for_run(&resolved_run_id) {
        tracing::info!(
            peer_pid,
            claimed_run_id,
            matched_pid,
            resolved_run_id = %resolved_run_id,
            %chain,
            "short propose-agent attribution resolved",
        );
        return Ok(AttributedCaller {
            execution_id: resolved_run_id,
            work_item_id,
        });
    }

    match work_db.work_item_for_execution(&resolved_run_id) {
        Ok(Some(work_item_id)) => {
            let execution = work_db.get_execution(&resolved_run_id).map_err(|err| {
                tracing::warn!(peer_pid, matched_pid, %resolved_run_id, %chain, ?err,
                    "proposal attribution rejected: failed to read execution status");
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read execution: {err}"))
            })?;
            if execution.status.is_terminal() && !allow_replay_lookup {
                tracing::warn!(peer_pid, matched_pid, %resolved_run_id, %chain,
                    "proposal attribution rejected: execution has ended");
                return Err(ProposalSubmissionError::new(
                    ProposalErrorCode::AttributionUnresolved,
                    format!("execution `{resolved_run_id}` has ended and can no longer propose"),
                ));
            }

            tracing::info!(
                peer_pid,
                claimed_run_id,
                matched_pid,
                resolved_run_id = %resolved_run_id,
                %chain,
                "proposal attribution resolved",
            );
            Ok(AttributedCaller {
                execution_id: resolved_run_id,
                work_item_id,
            })
        }
        // The registry still holds a pid for an execution the DB no longer
        // has — a pruned row, or a stale entry for a run that ended. Not the
        // caller's fault and not fixable by it, so it gets its own code
        // rather than being folded into the attribution failures above.
        Ok(None) => {
            tracing::warn!(peer_pid, matched_pid, %resolved_run_id, %chain,
                "proposal attribution rejected: unknown execution");
            Err(ProposalSubmissionError::new(
                ProposalErrorCode::UnknownExecution,
                format!(
                    "this connection resolves to run `{resolved_run_id}`, but no such execution \
                 exists — the run may have been pruned."
                ),
            ))
        }
        Err(err) => {
            tracing::warn!(
                run_id = %resolved_run_id,
                peer_pid,
                matched_pid,
                %chain,
                ?err,
                "proposal attribution: failed to read the execution row",
            );
            Err(ProposalSubmissionError::new(
                ProposalErrorCode::Internal,
                format!("failed to read execution `{resolved_run_id}`: {err}"),
            ))
        }
    }
}

/// `pub(super)`: reused by `app::context` to render an attribution failure
/// the same way `SubmitProposal`/`ListProposals` do.
pub(super) fn send_rejection(sink: &SessionSink, request_id: &str, error: ProposalSubmissionError) {
    send_response(sink, request_id, FrontendEvent::ProposalRejected { error });
}

pub(super) async fn handle_submit_proposal(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::SubmitProposal {
        run_id,
        kind,
        payload,
        idempotency_key,
    } = req
    else {
        unreachable!()
    };

    let caller = match attribute_peer(&server_state, &work_db, peer_pid, &run_id, true) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                peer_pid = ?peer_pid,
                code = %error.code,
                "submit_proposal rejected: attribution failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    // Attribution first, then payload. A caller that cannot be attributed
    // has nothing to fix in its payload, and the derived idempotency key
    // needs the execution id anyway. A submission that is wrong on both
    // counts therefore costs two round trips — acceptable, since an
    // attribution failure means the session itself is misconfigured, which
    // is both rarer and more urgent than a typo'd field.
    let classified_routing = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG);
    let mechanical_bypass = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG);
    let validated = match validate_submission_for_execution(
        &work_db,
        &caller.execution_id,
        kind,
        &payload,
        classified_routing,
        mechanical_bypass,
    ) {
        Ok(validated) => validated,
        Err(field_errors) => {
            let error = ProposalSubmissionError::validation(field_errors);
            PROPOSAL_VALIDATION_FAILED.inc(&server_state.metrics);
            tracing::debug!(
                execution_id = %caller.execution_id,
                kind = %kind,
                fields = ?error.field_errors.iter().map(|e| e.field.as_str()).collect::<Vec<_>>(),
                "submit_proposal rejected: payload validation failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    if let Some(short_result) = server_state
        .propose_runs
        .submit(&caller.execution_id, kind, &validated.canonical_json)
    {
        match short_result {
            Ok(proposal) => {
                record_proposal_submitted(&server_state.metrics, kind);
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::ProposalSubmitted {
                        proposal,
                        already_submitted: false,
                    },
                );
            }
            Err(error) => {
                if error.code == ProposalErrorCode::ValidationFailed {
                    PROPOSAL_VALIDATION_FAILED.inc(&server_state.metrics);
                }
                send_rejection(&sink, &request_id, error);
            }
        }
        return;
    }

    // Key policy (blank-as-absent, fresh identity for a keyless wait so
    // re-running renews, content-derived otherwise) is shared with the
    // spoke-local gateway.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let idempotency_key = match select_idempotency_key(
        &caller.execution_id,
        kind,
        &validated.canonical_json,
        idempotency_key.as_deref(),
        nanos,
    ) {
        Ok(key) => key,
        Err(field_error) => {
            let error = ProposalSubmissionError::validation(vec![field_error]);
            tracing::debug!(
                execution_id = %caller.execution_id,
                kind = %kind,
                "submit_proposal rejected: idempotency_key invalid",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    match submit_for_caller(
        &server_state,
        &work_db,
        &caller,
        kind,
        &validated.canonical_json,
        &idempotency_key,
    )
    .await
    {
        Err(error) => send_rejection(&sink, &request_id, error),
        Ok(Submission::Replayed(proposal)) => send_response(
            &sink,
            &request_id,
            FrontendEvent::ProposalSubmitted {
                proposal,
                already_submitted: true,
            },
        ),
        Ok(Submission::Accepted(accepted)) => {
            let delivery = super::handler_helpers::send_response_awaiting_delivery(
                &sink,
                &request_id,
                FrontendEvent::ProposalSubmitted {
                    proposal: accepted.proposal.clone(),
                    already_submitted: accepted.already_submitted,
                },
            );
            accepted.finish(delivery).await;
        }
    }
}

/// Validate a submission using the common per-kind schema, plus the
/// engine-owned context a project plan needs. Shared by the socket handler
/// and the hub's spoke projection so both paths enforce the same contract.
pub(super) fn validate_submission_for_execution(
    work_db: &WorkDb,
    execution_id: &str,
    kind: ProposalKind,
    payload: &serde_json::Value,
    deferred_scope_classified_routing: bool,
    allow_mechanical_refactor_file_count_bypass: bool,
) -> Result<ValidatedPayload, Vec<ProposalFieldError>> {
    if kind != ProposalKind::ProjectPlan {
        return validate_payload_with_options(
            kind,
            payload,
            PayloadValidationOptions {
                deferred_scope_classified_routing,
            },
        );
    }
    let context = work_db
        .project_plan_validation_context(execution_id)
        .map_err(|err| vec![ProposalFieldError::new("payload", err.to_string())])?;
    validate_project_plan_payload(
        payload,
        &context,
        execution_id,
        allow_mechanical_refactor_file_count_bypass,
    )
}

/// How a transport-independent submission ended, short of a refusal.
pub(super) enum Submission {
    /// An ended execution's earlier acceptance, answered from storage with no
    /// side effect.
    Replayed(boss_protocol::WorkerProposal),
    /// Accepted, fresh or by replay. Acknowledge the submitter, then call
    /// [`Accepted::finish`]: teardown must not outrun the acknowledgement.
    Accepted(Accepted),
}

/// An accepted submission whose acknowledgement has not been sent.
pub(super) struct Accepted {
    pub(super) proposal: boss_protocol::WorkerProposal,
    pub(super) already_submitted: bool,
    after: AfterAck,
}

/// What an accepted submission still owes once its acknowledgement is out.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct AfterAck {
    server_state: Arc<ServerState>,
    work_db: Arc<WorkDb>,
    execution_id: String,
    canonical_json: String,
    finalize_guide: bool,
    finalize_reporting_member: bool,
    finalize_run_done_declaration: bool,
    finalize_effort_escalation: bool,
    apply_proposal_id: Option<String>,
}

fn review_outcomes_include_fixed(canonical_json: &str) -> bool {
    serde_json::from_str::<boss_protocol::ReviewOutcomesProposalPayload>(canonical_json)
        .ok()
        .is_some_and(|payload| {
            payload
                .outcomes
                .iter()
                .any(|outcome| outcome.outcome == boss_protocol::ReviewFindingDisposition::Fixed)
        })
}

/// The canonical project-plan payload, rebound to the design doc PR's head as
/// GitHub reports it now. A PR that cannot be read refuses the submission: its
/// review could not read the document either. A plan with no PR is left for the
/// apply step to refuse.
async fn with_live_design_doc_head(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    caller: &AttributedCaller,
    canonical_json: &str,
    idempotency_key: &str,
) -> std::result::Result<String, ProposalSubmissionError> {
    let internal = |error: String| ProposalSubmissionError::new(ProposalErrorCode::Internal, error);
    // A replay is answered from storage, so it must not depend on GitHub.
    let replay = work_db
        .find_worker_proposal_by_idempotency_key(&caller.execution_id, idempotency_key)
        .map_err(|error| internal(error.to_string()))?;
    let mut payload: boss_protocol::ProjectPlanProposalPayload =
        serde_json::from_str(canonical_json).map_err(|error| internal(error.to_string()))?;
    let Some(pr_url) = payload.pr_url.clone().filter(|_| replay.is_none()) else {
        return Ok(canonical_json.to_owned());
    };
    let inspected = boss_work_db::bounded_inspect(
        Arc::clone(&server_state.pr_state_checker),
        &pr_url,
        boss_work_db::PR_QUERY_TIMEOUT,
    )
    .await
    .map_err(|error| {
        ProposalSubmissionError::validation(vec![ProposalFieldError::new(
            "pr_url",
            format!(
                "could not read the design doc PR {pr_url}, so the plan was not submitted and no review \
                 round was used; push the doc, check the PR, then resubmit: {error:#}"
            ),
        )])
    })?;
    if let Some(head) = inspected.head_sha {
        payload.pr_head_sha = Some(head);
    }
    serde_json::to_string(&payload).map_err(|error| internal(error.to_string()))
}

/// Submit a validated proposal for an attributed caller: everything a
/// `SubmitProposal` does except attribute the caller and send the answer.
///
/// Shared by the socket handler below and by the hub's projection of a spoke's
/// queued proposals, which attribute differently (the spoke attributed locally
/// and the stream authenticated its host) but must then be validated, applied
/// and finalized identically. Returns the typed refusal the caller reports.
pub(super) async fn submit_for_caller(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    caller: &AttributedCaller,
    kind: ProposalKind,
    canonical_json: &str,
    idempotency_key: &str,
) -> std::result::Result<Submission, ProposalSubmissionError> {
    // Ended peers may recover an acknowledgement, but cannot create new work.
    match work_db.get_execution(&caller.execution_id) {
        Ok(execution) if execution.status.is_terminal() => {
            match work_db.find_worker_proposal_by_idempotency_key(&caller.execution_id, idempotency_key) {
                Ok(Some(proposal)) if proposal.kind == kind => {
                    return Ok(Submission::Replayed(proposal));
                }
                Ok(Some(existing)) => {
                    tracing::warn!(
                        execution_id = %caller.execution_id,
                        kind = %kind,
                        idempotency_key = %idempotency_key,
                        existing_kind = %existing.kind,
                        "submit_proposal rejected: ended execution reused an idempotency_key across kinds",
                    );
                    return Err(ProposalSubmissionError::idempotency_key_kind_mismatch(
                        idempotency_key,
                        &existing,
                    ));
                }
                Ok(None) => {
                    tracing::warn!(
                        execution_id = %caller.execution_id,
                        kind = %kind,
                        idempotency_key = %idempotency_key,
                        "submit_proposal rejected: execution has ended and only replays are accepted",
                    );
                    return Err(ProposalSubmissionError::new(
                        ProposalErrorCode::AttributionUnresolved,
                        "execution has ended and can only replay existing proposals",
                    ));
                }
                Err(error) => {
                    return Err(ProposalSubmissionError::new(
                        ProposalErrorCode::Internal,
                        format!("failed to look up proposal replay: {error}"),
                    ));
                }
            }
        }
        Ok(_) => {}
        Err(error) => {
            return Err(ProposalSubmissionError::new(
                ProposalErrorCode::Internal,
                format!("failed to read execution: {error}"),
            ));
        }
    }

    // Serialise wait and PR-created submissions per execution (replay lookup,
    // budget check, DB acceptance, grant commit) so concurrent declarations
    // cannot both pass the budget check and leave an accepted row with no
    // grant. Held until the end of the handler's wait handling.
    let wait_lock = matches!(kind, ProposalKind::Wait | ProposalKind::PrCreated)
        .then(|| server_state.wait_registry.submit_lock(&caller.execution_id));
    let _wait_guard = match &wait_lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    if kind == ProposalKind::PrCreated {
        match work_db.find_worker_proposal_by_idempotency_key(&caller.execution_id, idempotency_key) {
            Ok(Some(proposal)) if proposal.kind == kind => return Ok(Submission::Replayed(proposal)),
            Ok(Some(existing)) => {
                return Err(ProposalSubmissionError::idempotency_key_kind_mismatch(
                    idempotency_key,
                    &existing,
                ));
            }
            Ok(None) => {}
            Err(err) => {
                return Err(ProposalSubmissionError::new(
                    ProposalErrorCode::Internal,
                    err.to_string(),
                ));
            }
        }
        let payload: boss_protocol::PrCreatedProposalPayload = serde_json::from_str(canonical_json)
            .map_err(|err| ProposalSubmissionError::new(ProposalErrorCode::Internal, err.to_string()))?;
        let verdict = boss_work_db::bounded_base_verdict(
            Arc::clone(&server_state.pr_state_checker),
            &payload.pr_url,
            boss_work_db::PR_QUERY_TIMEOUT,
        )
        .await
        .map_err(|err| {
            ProposalSubmissionError::validation(vec![ProposalFieldError::new(
                "pr_url",
                format!("PR base could not be verified; try again shortly: {err}"),
            )])
        })?;
        if let boss_work_db::PrBaseVerdict::Refused(reason) = verdict {
            return Err(ProposalSubmissionError::validation(vec![ProposalFieldError::new(
                "pr_url",
                format!("PR binding refused: {reason}"),
            )]));
        }
    }

    if kind == ProposalKind::ReviewOutcomes
        && review_outcomes_include_fixed(canonical_json)
        && work_db
            .review_remediation_needs_pr(&caller.execution_id)
            .map_err(|err| ProposalSubmissionError::new(ProposalErrorCode::Internal, err.to_string()))?
        && let Err(err) = server_state
            .completion_handler
            .bind_published_pr_before_outcomes(&caller.execution_id)
            .await
    {
        tracing::warn!(
            execution_id = %caller.execution_id,
            error = %err,
            "publication recovery before review outcomes failed; continuing with outcome validation"
        );
    }

    // Validate the wait read-only first so a duration/cap refusal never
    // leaves an `applied` audit row. The grant itself is committed only after
    // the row is freshly accepted (below). The budget check applies only to
    // fresh declarations: a keyed replay of an accepted wait must resolve to
    // the original row even when the budget is now spent.
    let wait_payload = if kind == ProposalKind::Wait {
        match serde_json::from_str::<WaitProposalPayload>(canonical_json) {
            Ok(payload) => {
                let is_replay = matches!(
                    work_db.find_worker_proposal_by_idempotency_key(&caller.execution_id, idempotency_key),
                    Ok(Some(_))
                );
                if !is_replay
                    && let Err(err) = server_state
                        .wait_registry
                        .check(&caller.execution_id, payload.duration_secs)
                {
                    let error = ProposalSubmissionError::validation(vec![ProposalFieldError::new(
                        "duration_secs",
                        err.to_string(),
                    )]);
                    tracing::info!(
                        execution_id = %caller.execution_id,
                        %err,
                        "submit_proposal rejected: worker wait cap or duration refused"
                    );
                    return Err(error);
                }
                Some(payload)
            }
            Err(err) => {
                tracing::error!(
                    execution_id = %caller.execution_id,
                    ?err,
                    "submit_proposal: wait payload failed to deserialize after validation"
                );
                return Err(ProposalSubmissionError::new(
                    ProposalErrorCode::ValidationFailed,
                    format!("validated wait payload could not be deserialized: {err}"),
                ));
            }
        }
    } else {
        None
    };

    let is_fresh_run_done = kind == ProposalKind::RunDone
        && !matches!(
            work_db.find_worker_proposal_by_idempotency_key(&caller.execution_id, idempotency_key),
            Ok(Some(_))
        );
    if is_fresh_run_done
        && let Ok(run_done_payload) = serde_json::from_str::<boss_protocol::RunDoneProposalPayload>(canonical_json)
        && let Some(reason) = server_state
            .completion_handler
            .delivered_without_pr_report_refusal(&caller.execution_id, run_done_payload.outcome)
    {
        tracing::info!(
            execution_id = %caller.execution_id,
            "submit_proposal rejected: delivered declaration has no applied pr-created proposal",
        );
        return Err(ProposalSubmissionError::new(ProposalErrorCode::NotAccepted, reason));
    }

    let ci_probe = if is_fresh_run_done {
        work_db
            .prepare_queue_ci_success(
                &caller.execution_id,
                canonical_json,
                &boss_github::gh_runner::CommandGhRunner,
                &boss_engine_merge_poller::queue_ci_contract::ProviderFetcher,
                server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::QUEUE_CI_UNKEYED_JOB_RESOLUTION_FLAG),
            )
            .await
    } else {
        Ok(None)
    };
    let (verified_ci, ci_probe_error) = match ci_probe {
        Ok(proof) => (proof, None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };

    let project_plan_submission_gate = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PROJECT_PLAN_SUBMISSION_GATE_FLAG);
    let plan_at_live_head = if kind == ProposalKind::ProjectPlan
        && project_plan_submission_gate
        && server_state.feature_flags.is_enabled("background_coordinator")
    {
        Some(with_live_design_doc_head(server_state, work_db, caller, canonical_json, idempotency_key).await?)
    } else {
        None
    };
    let submission = SubmitWorkerProposalInput {
        execution_id: &caller.execution_id,
        work_item_id: &caller.work_item_id,
        kind,
        payload_json: plan_at_live_head.as_deref().unwrap_or(canonical_json),
        idempotency_key,
    };
    // Only `apply_pr_created` reads this; every other kind ignores it.
    // Composed the same way the prompt-composition call site does
    // (the shared terminal policy, or the legacy master AND seam on rollback) — see
    // `work::proposal_apply::apply_pr_created`'s doc for why gating this
    // unconditionally-hardened behaviour on the flag matters.
    let pr_created_proposals_seam_enabled = server_state.feature_flags.worker_terminal_policy().pr_created;
    let background_coordinator_enabled = server_state.feature_flags.is_enabled("background_coordinator");
    let bg_coordinator_followup_triage_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG);
    let auto_apply_effort_escalation_enabled = server_state.feature_flags.is_enabled("auto_apply_effort_escalation");
    let file_count_small_overage_allowance_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::FILE_COUNT_SMALL_OVERAGE_ALLOWANCE_FLAG);
    let major_deferred_scope_owner_gate_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG);
    let check_policy = boss_review_guide::ConciseCheckPolicy::from_concise_enabled(
        server_state
            .feature_flags
            .is_enabled(boss_feature_flags::REVIEW_GUIDE_CONCISE_FORMAT_FLAG),
    );
    // A progression verb mutates the taxonomy, so it never takes the generic
    // auto-apply route: it is scope-checked and applied in its own transaction,
    // and only a live progression run may submit one (a worker's identical
    // submission is refused there, whether or not the worker tier is enforced).
    let outcome = if kind.is_progression_verb() {
        work_db.submit_progression_verb(submission, server_state.pr_state_checker.as_ref())
    } else {
        boss_engine_runtime::review_guide_validation::submit_worker_proposal_with_verified_ci(
            work_db,
            submission,
            boss_work_db::ProposalApplyFlags {
                candidate_tasks: server_state.feature_flags.is_enabled("candidate_tasks"),
                pr_created_proposals_seam: pr_created_proposals_seam_enabled,
                background_coordinator: background_coordinator_enabled,
                bg_coordinator_followup_triage: bg_coordinator_followup_triage_enabled,
                auto_apply_effort_escalation: auto_apply_effort_escalation_enabled,
                file_count_small_overage_allowance: file_count_small_overage_allowance_enabled,
                major_deferred_scope_owner_gate: major_deferred_scope_owner_gate_enabled,
                design_plan_completion_gate: server_state.feature_flags.is_enabled("design_plan_completion_gate"),
                project_plan_submission_gate,
                deferred_scope_classified_routing: server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG),
                planner_mechanical_refactor_file_count_bypass: server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG),
                post_merge_pr_metadata_followup_completion: server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG),
                review_required_change_accounting: server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::REVIEW_REQUIRED_CHANGE_ACCOUNTING_FLAG),
            },
            check_policy,
            verified_ci.as_ref(),
            ci_probe_error.as_deref(),
        )
    };

    match outcome {
        Ok(Ok(SubmitWorkerProposalOutcome {
            proposal,
            already_submitted,
            staged_followup,
            review_batch_quorum_outcome,
            signal_retirement,
            preserved_attentions,
            effort_escalation_applied,
        })) => {
            record_proposal_submitted(&server_state.metrics, kind);
            if kind.is_progression_verb() && !already_submitted {
                // A revision, a precursor or a restart may have minted a ready execution.
                server_state.publisher.kick_scheduler();
            }
            if !already_submitted
                && kind == ProposalKind::ProjectPlan
                && proposal.state == boss_protocol::ProposalState::Applied
                && background_coordinator_enabled
                && server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG)
            {
                server_state.wake_bg_coordinator();
            }
            if !already_submitted && let Some(retirement) = signal_retirement {
                let candidate = boss_work_db::PendingMergeCheck {
                    work_item_id: retirement.work_item_id.clone(),
                    product_id: retirement.product_id.clone(),
                    pr_url: retirement.pr_url.clone(),
                };
                boss_engine_merge_poller::ci_watch::apply_retired_signal(
                    work_db,
                    server_state.publisher.as_ref(),
                    Some(server_state.cube_client.as_ref()),
                    &candidate,
                    retirement,
                )
                .await;
            }
            if let Some(payload) = wait_payload
                && !already_submitted
            {
                let durable_wait = work_db
                    .list_durable_waits_for_execution(&caller.execution_id)
                    .map_err(|err| ProposalSubmissionError::new(ProposalErrorCode::Internal, err.to_string()))?
                    .into_iter()
                    .find(|wait| wait.proposal_id.as_deref() == Some(proposal.id.as_str()))
                    .ok_or_else(|| {
                        ProposalSubmissionError::new(ProposalErrorCode::Internal, "accepted wait has no durable record")
                    })?;
                let now = durable_wait.declared_at;
                // Order the wait against the hook stream so the snapshot
                // cannot use an earlier Stop to hide a current input prompt.
                let declared_after_seq = Some(server_state.accepted_hook_seq.load(Ordering::SeqCst));
                match server_state.wait_registry.declare_with(
                    boss_engine_completion::wait_registry::DeclareWaitInput::builder()
                        .execution_id(&caller.execution_id)
                        .reason(payload.reason)
                        .maybe_waiting_on(payload.waiting_on)
                        .duration_secs(payload.duration_secs)
                        .now_epoch_secs(now)
                        .maybe_declared_after_seq(declared_after_seq)
                        .proposal_id(&proposal.id)
                        .build(),
                ) {
                    Ok(record) => {
                        server_state.broadcast_live_worker_states().await;
                        // Expiry is observed lazily, and an
                        // idle worker fires no hooks, so push one more
                        // snapshot just after the deadline to clear the app's
                        // "Waiting" caption.
                        let state = server_state.clone();
                        let delay = (record.expires_at_epoch - now).max(0) as u64 + 1;
                        boss_work_db::db_diagnostics::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                            state.broadcast_live_worker_states().await;
                        });
                    }
                    Err(err) => {
                        // Unreachable under the per-execution submit lock
                        // (the check above covered this exact budget), but
                        // never acknowledge a wait that holds nothing.
                        tracing::error!(
                            execution_id = %caller.execution_id,
                            %err,
                            "submit_proposal: wait row accepted but the registry refused the grant"
                        );
                        return Err(ProposalSubmissionError::new(
                            ProposalErrorCode::Internal,
                            format!("wait was recorded but could not be granted: {err}"),
                        ));
                    }
                }
            }
            tracing::info!(
                proposal_id = %proposal.id,
                execution_id = %caller.execution_id,
                work_item_id = %caller.work_item_id,
                kind = %kind,
                already_submitted,
                "worker proposal submitted",
            );
            // A freshly staged `followup_task` member is not yet visible
            // anywhere else — publish the same `AttentionCreated` event every
            // other attention-creating path publishes
            // (`app/attentions.rs:381`, `completion.rs`, `populator.rs`), so
            // the Notifications window renders the card live instead of
            // waiting for an unrelated refresh. Design: "no gated kind is
            // invisible while pending".
            if let Some((attention, group)) = staged_followup {
                let product_id = group.product_id.clone();
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &product_id,
                        FrontendEvent::AttentionCreated { attention, group },
                    )
                    .await;
                if background_coordinator_enabled && bg_coordinator_followup_triage_enabled {
                    server_state.wake_bg_coordinator();
                }
            }
            for (attention, group) in preserved_attentions {
                let product_id = group.product_id.clone();
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &product_id,
                        FrontendEvent::AttentionCreated { attention, group },
                    )
                    .await;
            }
            // This report/verdict acceptance dispatched the supervisor and
            // inserted its `Ready` execution inside the same transaction
            // that just committed, but that path has no publisher of its
            // own to kick the scheduler with — mirror
            // `finalize_passes.rs`'s member-failure dispatch, which does,
            // so the supervisor execution does not sit `Ready` until the
            // scheduler's own heartbeat happens to re-kick it.
            if review_batch_quorum_outcome == Some(boss_work_db::ReviewBatchQuorumOutcome::SupervisorDispatched) {
                server_state.publisher.kick_scheduler();
            }
            // A review report's or review verdict's acceptance is itself the
            // completion signal for its batch member (leaf or consolidating
            // supervisor alike): both mark the member `reported` synchronously
            // in the same submission transaction that already committed. Do
            // not wait for another, driver-specific turn boundary — that
            // boundary may never arrive after the worker has delivered its
            // report/verdict. The batch finalizer owns both the execution
            // terminal row and pane/lease teardown.
            //
            // No `!already_submitted` guard: the finalizer is idempotent (it
            // no-ops on an execution that is already terminal), so a replay —
            // including one that lands after a crash between apply and the
            // teardown below — must still reach it rather than silently
            // skipping the only path that releases the pane.
            let finalize_reporting_member = reporting_member_accepted(kind, proposal.state);
            // A `delivered`/`blocked` `run_done` declaration's acceptance is
            // itself the completion signal for the WHOLE execution, not just
            // a batch member the way a review report/verdict is. This
            // mirrors the block above for exactly the reason its comment
            // gives: do not wait for another, driver-specific turn boundary
            // that may never arrive after the worker has delivered its
            // declaration. A `no-changes-needed` declaration is the
            // exception: it is accepted or refused only at the driver's
            // Stop boundary. Evidence checks stay in
            // place, but move off this path entirely (never a network call
            // here — see `completion::run_done_declaration`'s module doc).
            //
            // No `!already_submitted` guard, for the same reason
            // `finalize_reporting_member` has none: the finalize is
            // idempotent (every underlying write re-checks liveness), so a
            // replay — including one landing after a crash between apply and
            // the finalize call below — must still reach it rather than
            // silently leaving the slot held.
            // Gated on the same `worker_proposals` master flag +
            // `run_done_proposals_seam` pair every other read site for this
            // seam checks (`metadata_gate.rs`, `worker_signals.rs`,
            // `pane_spawn.rs`): with the seam off, a `run_done` proposal
            // still applies (the durable stamp `apply_run_done` writes is
            // unconditional — see its doc comment) but must not tear the
            // worker down or advance task state synchronously here. It
            // falls back to the pre-existing health-alone read of the stamp
            // inside the Stop-boundary satisfied-deliverable gate instead,
            // exactly as it did before this seam's synchronous finalize
            // existed.
            let finalize_run_done_declaration =
                run_done_declaration_accepted(server_state, kind, proposal.state, &proposal.payload_json);
            // Mirror completion.rs's legacy marker-detector paths
            // (`file_worker_signal_attention` / `record_deferred_scope_item`):
            // both publish `AttentionItemCreated` on the work item's product
            // right after writing the row, which is what the macOS app's
            // deferred-scope badge and Notifications window key their
            // live-update off of. A fresh (not replayed) auto-applied
            // `attention`/`effort_escalation`/`blocked`/`deferred_scope`
            // proposal produces the exact same row through a different
            // write path, so it must publish the exact same event.
            if !already_submitted
                && proposal.state == boss_protocol::ProposalState::Applied
                && let Some(applied_ref) = proposal.applied_ref.as_deref()
                && applied_ref.starts_with("attn_")
            {
                match work_db.get_attention_item(applied_ref) {
                    Ok(item) => match product_id_for_attention_publish(work_db, &caller.work_item_id) {
                        Ok(product_id) => {
                            server_state
                                .publisher
                                .publish_frontend_event_on_product(
                                    &product_id,
                                    FrontendEvent::AttentionItemCreated { item },
                                )
                                .await;
                        }
                        Err(err) => {
                            tracing::warn!(
                                work_item_id = %caller.work_item_id,
                                ?err,
                                "submit_proposal: applied attention item created, but failed to resolve \
                                 its product to publish AttentionItemCreated (non-fatal)",
                            );
                        }
                    },
                    Err(err) => {
                        tracing::warn!(
                            applied_ref,
                            ?err,
                            "submit_proposal: failed to read the just-applied attention item to publish \
                             AttentionItemCreated (non-fatal)",
                        );
                    }
                }
            }
            if !already_submitted
                && kind == ProposalKind::DeferredScope
                && proposal.state == boss_protocol::ProposalState::Applied
                && let Some(applied_ref) = proposal.applied_ref.as_deref()
                && applied_ref.starts_with("oq_")
                && let Ok(questions) = work_db.list_operator_questions(applied_ref)
                && let Some(record) = questions.into_iter().next()
                && let Ok(product_id) = product_id_for_attention_publish(work_db, &record.work_item_id)
            {
                server_state
                    .publisher
                    .publish_work_item_changed(&product_id, &record.work_item_id, "major_deferred_scope_owner_gate")
                    .await;
            }
            if !already_submitted && let Some(applied) = effort_escalation_applied {
                // Audit is staged transactionally in work-db (`push_audit`);
                // the app layer only publishes UI follow-up (max notice,
                // work-item changed). A second `record_event` here would
                // double-emit once ENGINE_AUDIT_SINK is installed.
                if let Some(notice_id) = applied.max_notice_id.as_deref() {
                    tracing::warn!(
                        execution_id = %caller.execution_id,
                        work_item_id = %applied.work_item_id,
                        escalation_id = %applied.escalation_id,
                        notice_id,
                        reason = %applied.reason,
                        "worker escalated effort to `max` (human-reserved for planning); honoured, applied, and surfaced prominently",
                    );
                    match work_db.get_attention_item(notice_id) {
                        Ok(notice) => {
                            server_state
                                .publisher
                                .publish_frontend_event_on_product(
                                    &applied.product_id,
                                    FrontendEvent::AttentionItemCreated { item: notice },
                                )
                                .await;
                        }
                        Err(err) => {
                            tracing::warn!(
                                notice_id,
                                ?err,
                                "submit_proposal: failed to read max-escalation notice to publish AttentionItemCreated (non-fatal)",
                            );
                        }
                    }
                }
                server_state
                    .publisher
                    .publish_work_item_changed(&applied.product_id, &applied.work_item_id, "effort_escalation_applied")
                    .await;
            }
            let apply_after_submit = !already_submitted
                && kind == ProposalKind::ReviewVerdict
                && proposal.state == boss_protocol::ProposalState::Proposed;
            let apply_proposal_id = apply_after_submit.then(|| proposal.id.clone());
            let finalize_guide = guide_accepted(kind, proposal.state);
            let finalize_effort_escalation =
                effort_escalation_run_release_owed(kind, proposal.state, proposal.applied_ref.as_deref());
            let stored_payload_json = proposal.payload_json.clone();
            Ok(Submission::Accepted(Accepted {
                proposal,
                already_submitted,
                after: AfterAck::builder()
                    .server_state(Arc::clone(server_state))
                    .work_db(Arc::clone(work_db))
                    .execution_id(&caller.execution_id)
                    .canonical_json(stored_payload_json)
                    .finalize_guide(finalize_guide)
                    .finalize_reporting_member(finalize_reporting_member)
                    .finalize_run_done_declaration(finalize_run_done_declaration)
                    .finalize_effort_escalation(finalize_effort_escalation)
                    .maybe_apply_proposal_id(apply_proposal_id)
                    .build(),
            }))
        }
        Ok(Err(refusal)) => {
            if refusal.code == ProposalErrorCode::RateLimited {
                PROPOSAL_RATE_LIMITED.inc(&server_state.metrics);
            }
            tracing::warn!(
                execution_id = %caller.execution_id,
                kind = %kind,
                "submit_proposal rejected: {}",
                refusal.message,
            );
            Err(refusal)
        }
        Err(err) => {
            tracing::error!(
                execution_id = %caller.execution_id,
                kind = %kind,
                ?err,
                "submit_proposal failed to persist",
            );
            Err(ProposalSubmissionError::new(
                ProposalErrorCode::Internal,
                format!("failed to persist the proposal: {err}"),
            ))
        }
    }
}

fn reporting_member_accepted(kind: ProposalKind, state: boss_protocol::ProposalState) -> bool {
    match kind {
        ProposalKind::ReviewReport => state == boss_protocol::ProposalState::Applied,
        // `ReviewVerdict` applies asynchronously (GitHub probes, possible
        // remediation creation), so its proposal is still `Proposed` right
        // after submission; it only reaches `Applied` once the reconciler
        // finishes. Either state means the member itself was already accepted
        // as `reported`.
        ProposalKind::ReviewVerdict => matches!(
            state,
            boss_protocol::ProposalState::Proposed | boss_protocol::ProposalState::Applied
        ),
        _ => false,
    }
}

fn run_done_declaration_accepted(
    server_state: &ServerState,
    kind: ProposalKind,
    state: boss_protocol::ProposalState,
    canonical_json: &str,
) -> bool {
    if kind != ProposalKind::RunDone
        || state != boss_protocol::ProposalState::Applied
        || !server_state.feature_flags.worker_terminal_policy().run_done
    {
        return false;
    }
    // A small-overage acknowledgement is applied so the worker receives the
    // recorded allowance and exact bypass directive, but it is deliberately
    // not a terminal declaration: the worker must still push and then declare
    // `delivered`. The marker is an engine-managed side key written only by
    // proposal apply after it has recorded the allowance, so an off-path
    // replay cannot be mistaken for a terminal blocked declaration.
    serde_json::from_str::<serde_json::Value>(canonical_json)
        .ok()
        .and_then(|value| value.get(boss_protocol::RUN_DONE_FILE_COUNT_ALLOWANCE_KEY).cloned())
        .is_none()
}

fn guide_accepted(kind: ProposalKind, state: boss_protocol::ProposalState) -> bool {
    kind == ProposalKind::ReviewGuide && state == boss_protocol::ProposalState::Applied
}

/// Whether this accepted proposal actually applied an effort change and
/// therefore still owes a run release. Discriminated by the durable
/// `applied_ref` prefix (`esc_` from the `effort_escalations` row), not
/// the live `auto_apply_effort_escalation` flag: a flag-off attention-only
/// submit stores `attn_…`, and replaying that key after the flag is turned
/// on must not cancel the worker.
fn effort_escalation_run_release_owed(
    kind: ProposalKind,
    state: boss_protocol::ProposalState,
    applied_ref: Option<&str>,
) -> bool {
    kind == ProposalKind::EffortEscalation
        && state == boss_protocol::ProposalState::Applied
        && applied_ref.is_some_and(|applied_ref| applied_ref.starts_with("esc_"))
}

impl Accepted {
    /// Whether finalization waits for the submitter's acknowledgement to be
    /// delivered: a reporting member is torn down only after its ack, and when
    /// the ack is never delivered a sweep raises an attention item instead.
    /// Guide, run-done, and effort-escalation finalization are idempotent and
    /// run either way.
    pub(super) fn needs_delivered_ack(&self) -> bool {
        !self.after.finalize_guide && self.after.finalize_reporting_member
    }

    /// Rebuild the obligation an accepted proposal still owes from its stored
    /// row, for a process that no longer holds the in-memory submission (a
    /// restart between acceptance and the ack settling). `None` when the row
    /// is not one that owes finalization.
    pub(super) fn rederive(
        server_state: &Arc<ServerState>,
        work_db: &Arc<WorkDb>,
        proposal: boss_protocol::WorkerProposal,
    ) -> Option<Self> {
        let finalize_guide = guide_accepted(proposal.kind, proposal.state);
        let finalize_reporting_member = reporting_member_accepted(proposal.kind, proposal.state);
        let finalize_run_done_declaration =
            run_done_declaration_accepted(server_state, proposal.kind, proposal.state, &proposal.payload_json);
        let finalize_effort_escalation =
            effort_escalation_run_release_owed(proposal.kind, proposal.state, proposal.applied_ref.as_deref());
        if !(finalize_guide || finalize_reporting_member || finalize_run_done_declaration || finalize_effort_escalation)
        {
            return None;
        }
        Some(Self {
            after: AfterAck::builder()
                .server_state(Arc::clone(server_state))
                .work_db(Arc::clone(work_db))
                .execution_id(&proposal.execution_id)
                .canonical_json(&proposal.payload_json)
                .finalize_guide(finalize_guide)
                .finalize_reporting_member(finalize_reporting_member)
                .finalize_run_done_declaration(finalize_run_done_declaration)
                .finalize_effort_escalation(finalize_effort_escalation)
                .build(),
            already_submitted: true,
            proposal,
        })
    }
}

impl Accepted {
    /// The work that must follow the acknowledgement: finalizing a completed
    /// run, review member or guide, and applying a review verdict.
    /// `response_delivery` resolves once the submitter has been answered; one
    /// with no connection to wait on passes an already-resolved receiver.
    pub(super) async fn finish(self, response_delivery: oneshot::Receiver<bool>) {
        let AfterAck {
            server_state,
            work_db,
            execution_id,
            canonical_json,
            finalize_guide,
            finalize_reporting_member,
            finalize_run_done_declaration,
            finalize_effort_escalation,
            apply_proposal_id,
        } = self.after;
        let canonical_json = canonical_json.as_str();
        // Deliver the RPC acknowledgement before initiating teardown. The production
        // pane releaser reaps the reporting member's whole worker process
        // tree, which can include the very `boss propose` client still
        // waiting on the response above — tearing down first can kill
        // that client before it ever observes the ack it is blocked on.
        if finalize_guide {
            let delivery = tokio::time::timeout(std::time::Duration::from_secs(10), response_delivery).await;
            if !matches!(delivery, Ok(Ok(true))) {
                tracing::warn!(execution_id = %execution_id, "guide acknowledgement was not delivered; finalizing the durable submission");
            }
            let outcome = Box::pin(
                server_state
                    .completion_handler
                    .finalize_submitted_review_guide(&execution_id),
            )
            .await;
            tracing::info!(execution_id = %execution_id, ?outcome, "submitted review guide finalized");
        } else if finalize_reporting_member {
            match tokio::time::timeout(std::time::Duration::from_secs(10), response_delivery).await {
                Ok(Ok(true)) => match server_state
                    .completion_handler
                    .finalize_accepted_review_batch_member(&execution_id)
                    .await
                {
                    Some(boss_engine_completion::StopOutcome::ReviewPassCompleted { .. })
                    | Some(boss_engine_completion::StopOutcome::AlreadyTerminal) => {}
                    Some(outcome) => tracing::error!(
                        execution_id = %execution_id,
                        ?outcome,
                        "accepted review report/verdict did not cleanly finalize its batch member",
                    ),
                    None => tracing::error!(
                        execution_id = %execution_id,
                        "accepted review report/verdict has no live batch member to finalize",
                    ),
                },
                Ok(Ok(false)) | Ok(Err(_)) => tracing::error!(
                    execution_id = %execution_id,
                    "accepted review report/verdict response was not delivered; teardown skipped, \
                     the reported-plus-live sweep will raise an attention item",
                ),
                Err(_) => tracing::error!(
                    execution_id = %execution_id,
                    "timed out waiting for accepted review report/verdict response delivery; teardown skipped, \
                     the reported-plus-live sweep will raise an attention item",
                ),
            }
        } else if finalize_run_done_declaration {
            match serde_json::from_str::<boss_protocol::RunDoneProposalPayload>(canonical_json) {
                Ok(run_done_payload) => {
                    // `apply_run_done` already committed the durable
                    // stamp before this code runs; `finalize_declared_run_done`
                    // re-checks liveness itself and is idempotent, so it
                    // must run regardless of whether the ack below was
                    // delivered. A disconnected/backpressured client
                    // after a successful commit previously left the
                    // declaration applied but never finalized — the
                    // exact stranded-live-execution failure mode this
                    // seam exists to close. Submission is the primary
                    // path; recheck can recover a delivered staged URL,
                    // while blocked and no-PR deliveries have no poller
                    // recovery. No-op acceptance waits for the driver's
                    // terminal boundary and its complete command evidence.
                    let delivery_outcome =
                        tokio::time::timeout(std::time::Duration::from_secs(10), response_delivery).await;
                    match &delivery_outcome {
                        Ok(Ok(true)) => {}
                        Ok(Ok(false)) | Ok(Err(_)) => tracing::warn!(
                            execution_id = %execution_id,
                            "accepted run_done proposal response was not delivered; finalizing anyway — \
                             the declaration's write is already durable and finalize is idempotent",
                        ),
                        Err(_) => tracing::warn!(
                            execution_id = %execution_id,
                            "timed out waiting for accepted run_done proposal response delivery; finalizing \
                             anyway — the declaration's write is already durable and finalize is idempotent",
                        ),
                    }
                    // Heap-allocate this call's future rather than awaiting it
                    // inline. `finalize_declared_run_done` fans out into a long,
                    // multi-await chain (`completion::run_done_declaration`);
                    // holding its generated state inline here makes it the
                    // largest branch of this function's own state machine,
                    // which in turn is the largest variant of the top-level
                    // per-request dispatch match in `app.rs` — the same
                    // class of bug that match's own `Box::pin` was added for
                    // (see the comment there): `control_verbs_test` aborted
                    // with a Linux-CI stack overflow once this branch grew
                    // large enough to tip an unrelated test's thread over.
                    let stop_outcome = Box::pin(
                        server_state
                            .completion_handler
                            .finalize_declared_run_done(&execution_id, run_done_payload.outcome),
                    )
                    .await;
                    if matches!(&stop_outcome, boss_engine_completion::StopOutcome::PrBaseRefused { .. }) {
                        tracing::info!(
                            execution_id = %execution_id,
                            outcome = %run_done_payload.outcome,
                            delivered = matches!(delivery_outcome, Ok(Ok(true))),
                            ?stop_outcome,
                            "run_done proposal accepted: delivery parked — PR must be retargeted to the default branch",
                        );
                    } else if boss_engine_completion::finalize_resolved(&stop_outcome)
                        || run_done_payload.outcome == boss_protocol::RunDoneOutcome::NoChangesNeeded
                    {
                        tracing::info!(
                            execution_id = %execution_id,
                            outcome = %run_done_payload.outcome,
                            delivered = matches!(delivery_outcome, Ok(Ok(true))),
                            ?stop_outcome,
                            "run_done proposal accepted: delivered/blocked finalized synchronously at submit \
                             (no-changes-needed waits for Stop)",
                        );
                    } else {
                        // The proposal is `applied` and the ack above already went out
                        // (it must precede teardown), but the finalize did NOT commit:
                        // the durable stamp is the pending-finalize record, the
                        // execution is still live, and the retry below plus the
                        // `run_done_finalize_sweep` own it until a terminal write.
                        tracing::warn!(
                            execution_id = %execution_id,
                            outcome = %run_done_payload.outcome,
                            delivered = matches!(delivery_outcome, Ok(Ok(true))),
                            ?stop_outcome,
                            "run_done proposal accepted but its finalize is PENDING (not committed): \
                             background retry started; the execution stays live until it commits",
                        );
                        let handler = Arc::clone(&server_state.completion_handler);
                        let execution_id = execution_id.clone();
                        let outcome = run_done_payload.outcome;
                        boss_work_db::db_diagnostics::spawn(async move {
                            let resolved = handler
                                .finalize_declared_run_done_until_resolved(&execution_id, outcome)
                                .await;
                            tracing::info!(%execution_id, ?resolved, "run_done finalize resolved after retry");
                        });
                    }
                }
                Err(err) => tracing::error!(
                    execution_id = %execution_id,
                    ?err,
                    "run_done proposal applied but its own canonical payload_json did not deserialize; \
                     finalize skipped — this should be unreachable since the payload already validated \
                     at submission",
                ),
            }
        } else if finalize_effort_escalation {
            let delivery_outcome = tokio::time::timeout(std::time::Duration::from_secs(10), response_delivery).await;
            if !matches!(delivery_outcome, Ok(Ok(true))) {
                tracing::warn!(
                    execution_id = %execution_id,
                    "accepted effort_escalation proposal response was not delivered; releasing run anyway — \
                     the effort update is already durable and release is idempotent",
                );
            }
            let detail = serde_json::from_str::<boss_protocol::EffortEscalationProposalPayload>(canonical_json)
                .map(|payload| {
                    format!(
                        "Effort escalated to `{}` by worker proposal: {}",
                        payload.requested_level, payload.reason
                    )
                })
                .unwrap_or_else(|_| "Effort escalated by worker proposal".to_owned());
            let outcome = Box::pin(
                server_state
                    .completion_handler
                    .finalize_effort_escalation(&execution_id, &detail),
            )
            .await;
            tracing::info!(
                execution_id = %execution_id,
                delivered = matches!(delivery_outcome, Ok(Ok(true))),
                ?outcome,
                "auto-applied effort_escalation proposal finalized",
            );
        }
        // Apply after the worker has the `proposed` ack so GitHub probes
        // and remediation creation cannot stall the submission socket.
        // The periodic sweep is the crash-recovery path for the same work.
        if let Some(proposal_id) = apply_proposal_id {
            let work_db = Arc::clone(&work_db);
            let publisher = server_state.publisher.clone();
            let experiments = boss_engine_runtime::review_verdict_apply_sweep::ReviewVerdictExperiments::new(
                server_state.feature_flags.clone(),
            )
            .with_max_review_cycles(server_state.max_review_cycles);
            boss_work_db::db_diagnostics::spawn(async move {
                let created = boss_work_db::db_diagnostics::spawn_blocking(move || {
                    boss_engine_runtime::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
                        &work_db,
                        &proposal_id,
                        &boss_work_db::GhPrStateChecker,
                        &boss_engine_runtime::review_verdict_apply_sweep::observe_merge_parent_deletions,
                        &experiments,
                    )
                })
                .await;
                match created {
                    Ok(Ok(applied)) => {
                        publisher.publish_attention_batch(&applied.attentions).await;
                        if let Some(candidate) = &applied.changed_pr {
                            boss_engine_runtime::review_verdict_apply_sweep::notify_review_readiness_changed(
                                publisher.as_ref(),
                                candidate,
                            )
                            .await;
                        }
                        if applied.remediation_id.is_some() {
                            publisher.kick_scheduler();
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(?error, "submit_proposal: review-verdict apply failed; sweep will retry",)
                    }
                    Err(error) => tracing::warn!(
                        ?error,
                        "submit_proposal: review-verdict apply task joined with error; sweep will retry",
                    ),
                }
            });
        }
    }
}

pub(super) async fn handle_list_proposals(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::ListProposals { run_id, kind, state } = req else {
        unreachable!()
    };

    let caller = match attribute_caller(&server_state, &work_db, peer_pid, &run_id) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                peer_pid = ?peer_pid,
                code = %error.code,
                "list_proposals rejected: attribution failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    match work_db.list_worker_proposals_for_work_item(&caller.work_item_id, kind, state) {
        Ok(proposals) => send_response(
            &sink,
            &request_id,
            FrontendEvent::ProposalsList {
                work_item_id: caller.work_item_id,
                proposals,
            },
        ),
        Err(err) => {
            tracing::error!(
                work_item_id = %caller.work_item_id,
                ?err,
                "list_proposals failed to read",
            );
            send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to list proposals: {err}")),
            );
        }
    }
}

#[cfg(test)]
mod effort_escalation_release_owed_tests {
    use super::*;

    #[test]
    fn esc_applied_ref_owes_release() {
        assert!(effort_escalation_run_release_owed(
            ProposalKind::EffortEscalation,
            boss_protocol::ProposalState::Applied,
            Some("esc_abc"),
        ));
    }

    #[test]
    fn attention_applied_ref_does_not_owe_release() {
        assert!(!effort_escalation_run_release_owed(
            ProposalKind::EffortEscalation,
            boss_protocol::ProposalState::Applied,
            Some("attn_abc"),
        ));
    }

    #[test]
    fn missing_applied_ref_does_not_owe_release() {
        assert!(!effort_escalation_run_release_owed(
            ProposalKind::EffortEscalation,
            boss_protocol::ProposalState::Applied,
            None,
        ));
    }
}
