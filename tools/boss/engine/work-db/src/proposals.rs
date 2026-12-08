//! `worker_proposals` accessors — the ingress ledger behind the mediated
//! worker→engine proposal API.
//!
//! Two operations, matching the two v1 verbs:
//!
//! - [`WorkDb::submit_worker_proposal`] — the write side of `SubmitProposal`.
//!   Replay lookup, rate-cap counting, and insert all happen inside one
//!   `Immediate` transaction so two concurrent `boss propose` calls from the
//!   same run cannot both observe "under the cap" and both insert.
//! - [`WorkDb::list_worker_proposals_for_work_item`] — the read side of
//!   `ListProposals`, scoped to a **work item** rather than an execution so a
//!   resumed or successor run sees prior executions' dispositions.
//!
//! [`WorkDb::submit_worker_proposal`] also runs the apply pipeline
//! ([`crate::proposal_apply`]) for auto-apply kinds, inside the same
//! transaction as the insert: `state`/`applied_ref`/`decided_by`/
//! `decided_at` are stamped on the row from the moment it is written, not
//! patched in afterward. Gated kinds (no applier yet, or gated by design —
//! see [`crate::proposal_apply::apply_policy`]) land in `state =
//! 'proposed'` exactly as before.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"Data model".

use super::*;
use crate::event_publish::{PendingEvents, commit_and_publish};
use boss_engine_proposal_validation::{ProposalCounts, check_rate_caps};
use boss_protocol::{
    Attention, AttentionGroup, OperatorAnswerType, OperatorQuestionView, ProposalDecider, ProposalErrorCode,
    ProposalKind, ProposalState, ProposalSubmissionError, WorkerProposal,
};

// ---- input types ----

/// One `SubmitProposal` write, after the handler has validated the payload
/// and resolved attribution. Every field is already engine-derived or
/// engine-checked — this type is deliberately not constructible from
/// worker-supplied strings alone.
pub struct SubmitWorkerProposalInput<'a> {
    /// The execution the socket peer resolved to. Never a caller-supplied
    /// value.
    pub execution_id: &'a str,
    /// The execution's work item, denormalised onto the row so
    /// [`WorkDb::list_worker_proposals_for_work_item`] needs no join.
    pub work_item_id: &'a str,
    pub kind: ProposalKind,
    /// The canonicalised payload from the validation layer, ready to store.
    pub payload_json: &'a str,
    /// Caller-supplied or engine-derived; one half of the UNIQUE replay key.
    pub idempotency_key: &'a str,
}

/// What [`WorkDb::submit_worker_proposal`] did.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct SubmitWorkerProposalOutcome {
    pub proposal: WorkerProposal,
    /// `true` when an identical submission already existed and this call
    /// returned it untouched instead of inserting. A success either way —
    /// replay safety is the point of the idempotency key.
    pub already_submitted: bool,
    /// The member + group [`proposal_apply::stage_followup_task_in_transaction`]
    /// staged, when `kind == FollowupTask` and this was a fresh (not
    /// replayed) submission. `None` for every other kind, and for a replay
    /// (nothing was staged this call — the group already reflects the prior
    /// submission). The caller (`app::proposals::handle_submit_proposal`)
    /// publishes `FrontendEvent::AttentionCreated` from this so the followup
    /// card is live in the Notifications window from the moment of
    /// submission, mirroring every other attention-creating path
    /// (`app/attentions.rs`, `completion.rs`, `populator.rs`) — see the
    /// design's "no gated kind is invisible while pending".
    pub staged_followup: Option<(Attention, AttentionGroup)>,
    /// What the quorum advance decided when this was a fresh `review_report`
    /// or `review_verdict` submission that accepted into a review batch.
    /// `None` for every other kind, for a replay, or when the best-effort
    /// quorum advance itself failed (already logged there). The caller
    /// (`app::proposals::handle_submit_proposal`) kicks the scheduler on
    /// `SupervisorDispatched` — this dispatch path commits inside the
    /// submission's own transaction and has no publisher of its own, unlike
    /// `finalize_passes.rs`'s member-failure dispatch, which does.
    pub review_batch_quorum_outcome: Option<super::ReviewBatchQuorumOutcome>,
    /// Present only for a fresh progression `clear-signal` that retired a
    /// CI or conflict attempt. The caller runs the shared post-commit
    /// retirement handler after this transaction commits. `None` on replay
    /// and on every other kind.
    pub signal_retirement: Option<super::SignalRetirement>,
    /// Fallback worker-question attentions created while superseding another
    /// execution's active gatekeeper evaluation in this transaction. Threaded
    /// out so `app::proposals::handle_submit_proposal` publishes
    /// `FrontendEvent::AttentionCreated` only after the transaction commits.
    #[builder(default)]
    pub preserved_attentions: Vec<(Attention, AttentionGroup)>,
    /// Present only for a fresh `effort_escalation` proposal that was
    /// synchronously auto-applied (`auto_apply_effort_escalation` enabled).
    /// The `engine-audit.log` record is already staged inside work-db when the
    /// escalation applies, so callers must not write a second one. Threaded
    /// out so `app::proposals::handle_submit_proposal` can publish
    /// `WorkItemUpdated` and any prominent `max`-escalation notice, and
    /// trigger the release of the current run after delivering the proposal
    /// ack.
    pub effort_escalation_applied: Option<AppliedEffortEscalation>,
}

/// Summary of an auto-applied `effort_escalation` proposal, returned from
/// storage after the commit so the app layer can emit audit/frontend events.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AppliedEffortEscalation {
    pub escalation_id: String,
    pub product_id: String,
    pub work_item_id: String,
    pub original_level: boss_protocol::EffortLevel,
    pub new_level: boss_protocol::EffortLevel,
    pub reason: String,
    /// Prominent coordinator/app notice id filed when `new_level == max`.
    pub max_notice_id: Option<String>,
}

mod flags;
pub use flags::ProposalApplyFlags;

// ---- mapper ----

pub(super) const SELECT_WORKER_PROPOSAL: &str = "SELECT id, execution_id, work_item_id, kind, payload_json,
            idempotency_key, state, decided_by, decision_reason, applied_ref,
            created_at, decided_at
     FROM worker_proposals";

/// Map a `worker_proposals` row, per the DB-mapper convention: every column
/// is read positionally from the `SELECT` above, so adding a column without
/// mapping it is a compile error rather than a silent omission.
///
/// `kind` / `state` / `decided_by` are stored as TEXT with no `CHECK`
/// constraint (matching every sibling table's enum-as-TEXT convention), so
/// an unparseable value is a corrupt row rather than a normal case. Failing
/// the read is deliberate: silently coercing an unknown kind to a default
/// would mean the apply pipeline later acts on a proposal that says
/// something else.
pub(super) fn map_worker_proposal(row: &Row<'_>) -> rusqlite::Result<WorkerProposal> {
    fn parse_column<T: std::str::FromStr<Err = String>>(raw: &str, index: usize) -> rusqlite::Result<T> {
        raw.parse::<T>()
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, err.into()))
    }

    let kind_raw: String = row.get(3)?;
    let state_raw: String = row.get(6)?;
    let decided_by_raw: Option<String> = row.get(7)?;

    Ok(WorkerProposal {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        kind: parse_column(&kind_raw, 3)?,
        payload_json: row.get(4)?,
        idempotency_key: row.get(5)?,
        state: parse_column(&state_raw, 6)?,
        decided_by: decided_by_raw.map(|raw| parse_column(&raw, 7)).transpose()?,
        decision_reason: row.get(8)?,
        applied_ref: row.get(9)?,
        created_at: row.get(10)?,
        decided_at: row.get(11)?,
    })
}

/// Fetch the row for `(execution_id, idempotency_key)` — the replay lookup.
pub(super) fn find_by_idempotency_key(
    conn: &Connection,
    execution_id: &str,
    idempotency_key: &str,
) -> Result<Option<WorkerProposal>> {
    let sql = format!("{SELECT_WORKER_PROPOSAL} WHERE execution_id = ?1 AND idempotency_key = ?2");
    conn.query_row(&sql, params![execution_id, idempotency_key], map_worker_proposal)
        .optional()
        .map_err(Into::into)
}

/// Fetch a single `worker_proposals` row by primary key. Shared by any
/// caller that needs one proposal by id rather than a filtered listing —
/// e.g. `review_verdict_apply`'s async applier.
pub(super) fn find_worker_proposal_by_id(conn: &Connection, id: &str) -> Result<Option<WorkerProposal>> {
    let sql = format!("{SELECT_WORKER_PROPOSAL} WHERE id = ?1");
    conn.query_row(&sql, params![id], map_worker_proposal)
        .optional()
        .map_err(Into::into)
}

/// Undecided proposals of one kind, oldest first. `state = 'proposed'` is a
/// literal so the partial index `worker_proposals_undecided_idx` serves the
/// statement and supplies its order: the read costs what is undecided, not
/// what the ledger has accumulated.
pub(super) fn list_undecided_proposals(conn: &Connection, kind: ProposalKind) -> Result<Vec<WorkerProposal>> {
    let sql = format!(
        "{SELECT_WORKER_PROPOSAL}
         WHERE state = 'proposed' AND kind = ?1
         ORDER BY created_at ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![kind.as_str()], map_worker_proposal)?;
    rows.map(|r| r.map_err(Into::into)).collect()
}

// ---- WorkDb accessors ----

#[work_db_boundary::instrument]
impl WorkDb {
    /// Remove disposable worker messages after 90 days. Both the decision and
    /// terminal execution must be older than the cutoff. Review and attention
    /// pointers retain their payloads indefinitely; pending/unknown states and
    /// missing timestamps fail closed. Freed pages remain available for reuse.
    pub fn prune_decided_worker_proposals(&self, now_epoch: i64) -> Result<usize> {
        let cutoff = now_epoch.saturating_sub(90 * 24 * 60 * 60);
        let terminal = super::recurring_read_indexes::terminal_execution_statuses_sql();
        let conn = self.connect()?;
        // Materialize references once instead of scanning report and attention
        // history for each candidate. One statement makes checking and deleting
        // atomic with respect to new references.
        Ok(conn.execute(
            &format!(
                "DELETE FROM worker_proposals
                 WHERE state IN ('applied', 'rejected', 'superseded', 'expired')
                   AND CAST(decided_at AS INTEGER) > 0
                   AND CAST(decided_at AS INTEGER) < ?1
                   AND execution_id IN (
                       SELECT id FROM work_executions WHERE status IN ({terminal})
                         AND CAST(finished_at AS INTEGER) > 0
                         AND CAST(finished_at AS INTEGER) < ?1)
                   AND id NOT IN (
                       SELECT proposal_id FROM pr_review_verdicts WHERE proposal_id IS NOT NULL
                       UNION SELECT report_proposal_id FROM pr_review_batch_members
                           WHERE report_proposal_id IS NOT NULL
                       UNION SELECT final_verdict_proposal_id FROM pr_review_batches
                           WHERE final_verdict_proposal_id IS NOT NULL
                       UNION SELECT source_proposal_id FROM attentions
                           WHERE source_proposal_id IS NOT NULL
                       UNION SELECT proposal_id FROM operator_questions
                           WHERE proposal_id IS NOT NULL
                       UNION SELECT proposal_id FROM progression_actions
                       UNION SELECT proposal_id FROM pr_review_finding_dispositions)"
            ),
            params![cutoff],
        )?)
    }

    /// Append `line` verbatim to the work item's description.
    ///
    /// The engine's audit trail (`[deferred-scope]`,
    /// `[doc-detector]`, …) is written into the description so the reason the engine acted
    /// stays visible on the card. Services format the line and own the
    /// marker vocabulary. A single SQL update appends to the current value
    /// under the write lock, preserving concurrent edits and other appends.
    /// Call it after any enclosing transaction has committed.
    pub fn append_work_item_description_line(&self, work_item_id: &str, line: &str) -> Result<()> {
        let table = match classify_id(work_item_id)? {
            ItemKind::Product => "products",
            ItemKind::Project => "projects",
            ItemKind::Task => "tasks",
            ItemKind::Comment | ItemKind::Comparison => bail!("not a work item: {work_item_id}"),
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if table == "tasks" {
            let task = query_task(&tx, work_item_id).require("task", work_item_id)?;
            if task.deleted_at.is_some() {
                bail!("cannot update a deleted task: {work_item_id}");
            }
        }
        let changed = tx.execute(
            &format!("UPDATE {table} SET description = description || ?2, updated_at = ?3 WHERE id = ?1"),
            params![work_item_id, line, now_string()],
        )?;
        if changed == 0 {
            bail!("unknown work item: {work_item_id}");
        }
        tx.commit()?;
        Ok(())
    }

    /// Read-only replay lookup for `(execution_id, idempotency_key)`, so a
    /// caller can tell a replay from a fresh submission before applying
    /// checks that must only gate fresh ones.
    pub fn find_worker_proposal_by_idempotency_key(
        &self,
        execution_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<WorkerProposal>> {
        let conn = self.connect()?;
        find_by_idempotency_key(&conn, execution_id, idempotency_key)
    }

    /// Insert a proposal row, or return the existing one when this
    /// `(execution_id, idempotency_key)` has already been submitted.
    ///
    /// Ordering inside the transaction is load-bearing:
    ///
    /// 1. **Replay lookup first.** A resubmission returns the stored row and
    ///    is *not* charged against the rate caps. Charging it would let a
    ///    worker whose connection dropped mid-reply retry itself out of its
    ///    own budget for work it already did.
    /// 2. **Then the caps**, counted from this execution's committed rows.
    /// 3. **Then the insert.**
    ///
    /// `Immediate` behaviour takes the write lock up front, so two
    /// concurrent submissions from the same run serialise rather than both
    /// reading a pre-insert count and both landing over the cap.
    ///
    /// Returns `Err` for a genuine storage failure and
    /// `Ok(Err(ProposalSubmissionError))` for a rate-cap refusal, or for a
    /// review guide the engine declined (no running attempt, comparison
    /// moved, body invalid — [`ProposalErrorCode::NotAccepted`]) — each a
    /// normal, typed outcome the worker is meant to see, not an engine
    /// fault, and none of them stores a row.
    ///
    /// Because a refused review guide stores no row, it is not counted by the
    /// per-execution rate caps: those count stored rows. That exemption is
    /// deliberate — the refusal is a state judgement about a single running
    /// attempt (one per execution), and persisting refusals to count them is
    /// the very replay behaviour the refusal avoids.
    ///
    /// A [`ProposalKind::ReviewGuide`] needs its body validated against the
    /// pinned workspace, which spawns `git` and so happens above storage; use
    /// [`Self::submit_worker_proposal_with_guide`] for that kind. Submitting
    /// one here is an error and stores nothing.
    ///
    /// Equivalent to [`Self::submit_worker_proposal_with_flags`] with
    /// `pr_created_proposals_seam_enabled: false` — the pre-migration apply
    /// behaviour (see [`proposal_apply::apply_pr_created`]'s doc). Test-only
    /// convenience; production submits go through the guide+liveness variant
    /// with the live flag value.
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-support"))]
    pub fn submit_worker_proposal(
        &self,
        input: SubmitWorkerProposalInput<'_>,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_flags(input, false)
    }

    /// See [`Self::submit_worker_proposal`]. `pr_created_proposals_seam_enabled`
    /// is the caller's already-composed `worker_proposals && pr_created_proposals_seam`
    /// value; only [`proposal_apply::apply_pr_created`] reads it, and every
    /// other proposal kind ignores it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn submit_worker_proposal_with_flags(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        pr_created_proposals_seam_enabled: bool,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_apply_flags(
            input,
            ProposalApplyFlags {
                pr_created_proposals_seam: pr_created_proposals_seam_enabled,
                ..ProposalApplyFlags::default()
            },
        )
    }

    /// Test convenience passing full [`ProposalApplyFlags`] (including
    /// `background_coordinator`) without needing a review-guide or host-pid probe.
    #[cfg(any(test, feature = "test-support"))]
    pub fn submit_worker_proposal_with_apply_flags(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        flags: ProposalApplyFlags,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_guide_liveness_and_flags(input, None, &|_| false, flags)
    }

    /// Submit a non-guide proposal with an injected worker-liveness observation.
    pub fn submit_worker_proposal_with_liveness(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_guide_liveness_and_flags(
            input,
            None,
            pid_is_alive,
            ProposalApplyFlags::default(),
        )
    }

    /// [`Self::submit_worker_proposal`] for a submission whose review-guide
    /// body the caller has already validated
    /// ([`Self::load_review_guide_for_validation`] →
    /// [`super::review_guide_submission::GuideForValidation::validated`]).
    /// `guide` is only consulted for [`ProposalKind::ReviewGuide`], where it is
    /// required; the validation verdict is judged inside the transaction after
    /// the attempt-state checks, so an attempt-state refusal takes precedence over
    /// a validation failure.
    #[cfg(test)]
    pub(crate) fn submit_worker_proposal_with_guide(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_guide_liveness_and_flags(
            input,
            guide,
            &|_| false,
            ProposalApplyFlags::default(),
        )
    }

    /// Observe question-worker liveness before applying a validated submission.
    /// `pr_created_proposals_seam_enabled` is the caller's composed
    /// `worker_proposals && pr_created_proposals_seam` value; only
    /// [`proposal_apply::apply_pr_created`] reads it.
    pub fn submit_worker_proposal_with_guide_and_liveness(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
        pr_created_proposals_seam_enabled: bool,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_guide_liveness_and_flags(
            input,
            guide,
            pid_is_alive,
            ProposalApplyFlags {
                pr_created_proposals_seam: pr_created_proposals_seam_enabled,
                ..ProposalApplyFlags::default()
            },
        )
    }

    /// Full submission entry point accepting review-guide validation,
    /// host-pid liveness observation, and [`ProposalApplyFlags`].
    pub fn submit_worker_proposal_with_guide_liveness_and_flags(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
        flags: ProposalApplyFlags,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_with_verified_ci(input, guide, pid_is_alive, flags, Ok(None))
    }

    /// Prepared review-outcome submissions skip the generic apply path.
    pub(crate) fn submit_worker_proposal_prepared(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
        outcomes: Option<&super::review_outcomes::PreparedOutcomes>,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_inner(
            input,
            guide,
            pid_is_alive,
            ProposalApplyFlags::default(),
            Ok(None),
            outcomes,
        )
    }

    /// Submit with an engine-observed CI result, obtained before opening a transaction.
    pub fn submit_worker_proposal_with_verified_ci(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
        flags: ProposalApplyFlags,
        ci_probe: std::result::Result<Option<&super::queue_ci_success::VerifiedQueueCi>, &str>,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        self.submit_worker_proposal_inner(input, guide, pid_is_alive, flags, ci_probe, None)
    }

    fn submit_worker_proposal_inner(
        &self,
        input: SubmitWorkerProposalInput<'_>,
        guide: Option<&Result<super::review_guide_submission::PreparedGuide>>,
        pid_is_alive: &dyn Fn(Option<i64>) -> bool,
        flags: ProposalApplyFlags,
        ci_probe: std::result::Result<Option<&super::queue_ci_success::VerifiedQueueCi>, &str>,
        outcomes: Option<&super::review_outcomes::PreparedOutcomes>,
    ) -> Result<std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError>> {
        let (verified_ci, ci_probe_error) = match ci_probe {
            Ok(proof) => (proof, None),
            Err(error) => (None, Some(error)),
        };
        let question_worker = if input.kind == ProposalKind::RunDone {
            let payload: boss_protocol::RunDoneProposalPayload = serde_json::from_str(input.payload_json)?;
            if payload.question.is_some() {
                super::stuck_report::observe_question_worker(self, input.execution_id, pid_is_alive)?
            } else {
                None
            }
        } else {
            None
        };
        anyhow::ensure!(
            input.kind != ProposalKind::ReviewGuide || guide.is_some(),
            "a review-guide submission must be validated before it reaches storage"
        );
        // Progression verbs mutate the taxonomy, so they have their own scoped,
        // transactional path; none may arrive through the generic pipeline.
        anyhow::ensure!(
            !input.kind.is_progression_verb(),
            "`{}` is a progression verb; submit it through `submit_progression_verb`",
            input.kind
        );
        let mut payload_json = input.payload_json.to_owned();
        // The transaction-holding half. Scoped to a block so the `conn`
        // guard (a lock over `WorkDb`'s single shared connection — see
        // `WorkDb::connect`'s docs) is dropped before the post-commit
        // best-effort audit-line append below, which goes through `self`
        // and would otherwise deadlock trying to re-lock it.
        let (
            id,
            now,
            stored_idempotency_key,
            state,
            applied_ref,
            decided_by,
            decision_reason,
            decided_at,
            post_commit_audit_line,
            staged_followup,
            review_batch_quorum_outcome,
            preserved_attentions,
            effort_escalation_applied,
        ) = {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut pending = PendingEvents::new();
            let mut preserved_attentions = Vec::new();

            if let Some(existing) = find_by_idempotency_key(&tx, input.execution_id, input.idempotency_key)? {
                // The key matched, but the row it found is a different `kind` —
                // an explicit key reused across kinds, not a genuine replay. A
                // caller that submitted `pr_created` must not silently get back
                // an unrelated `blocked` row with `already_submitted: true`.
                if existing.kind != input.kind {
                    return Ok(Err(ProposalSubmissionError::idempotency_key_kind_mismatch(
                        input.idempotency_key,
                        &existing,
                    )));
                }
                return Ok(Ok(SubmitWorkerProposalOutcome {
                    proposal: existing,
                    already_submitted: true,
                    staged_followup: None,
                    review_batch_quorum_outcome: None,
                    signal_retirement: None,
                    preserved_attentions: Vec::new(),
                    effort_escalation_applied: None,
                }));
            }

            let counts = count_proposals_in_tx(&tx, input.execution_id, input.kind)?;
            if let Err(refusal) = check_rate_caps(input.kind, counts) {
                return Ok(Err(refusal));
            }

            let id = next_id("prp");
            let now = now_string();

            // `followup_task` is Gated (task creation always waits for the
            // human batch-accept gesture) but its group *membership* is not:
            // the design requires the member to be visible in the
            // Notifications window from the moment of submission, so this
            // runs unconditionally alongside (not through) the
            // AutoApply/Gated dispatch below. The proposal row itself stays
            // `proposed` either way — nothing is "applied" until a human
            // acts on the group. The staged (member, group) is threaded back
            // out to the caller so it can publish `AttentionCreated` once the
            // transaction commits (see `SubmitWorkerProposalOutcome::staged_followup`).
            let staged_followup = if input.kind == ProposalKind::FollowupTask && !flags.candidate_tasks {
                Some(proposal_apply::stage_followup_task_in_transaction(
                    &tx,
                    input.work_item_id,
                    &id,
                    input.payload_json,
                )?)
            } else {
                None
            };

            // Apply-before-insert: for an AutoApply kind, the produced row
            // and the `worker_proposals` row it is `applied_ref`-linked from
            // land in the same `INSERT`, so a reader can never observe one
            // without the other.
            let apply_decision = if input.kind == ProposalKind::FollowupTask && flags.candidate_tasks {
                Some(crate::candidate_tasks::stage_proposal(
                    &tx,
                    input.work_item_id,
                    &id,
                    input.payload_json,
                    input.execution_id,
                    flags.background_coordinator,
                )?)
            } else if input.kind == ProposalKind::ReviewOutcomes {
                Some(super::review_outcomes::accept(
                    &tx,
                    &input,
                    outcomes,
                    &mut payload_json,
                )?)
            } else {
                match apply_policy(input.kind) {
                    ProposalApplyPolicy::AutoApply | ProposalApplyPolicy::Async => Some(apply_in_transaction(
                        &tx,
                        input.execution_id,
                        &mut payload_json,
                        input.kind,
                        &id,
                        crate::proposal_apply::ApplyTransactionContext {
                            verified_ci,
                            prepared_guide: guide,
                            question_worker: question_worker.as_ref(),
                            flags,
                            preserved_attentions: &mut preserved_attentions,
                        },
                    )?),
                    ProposalApplyPolicy::Gated => None,
                    // Refused above before the transaction opened.
                    ProposalApplyPolicy::Scoped => anyhow::bail!("`{}` is a progression verb", input.kind),
                }
            };
            // A review guide is accepted atomically or not at all. Its
            // refusals are state judgements (the attempt is not running, the
            // comparison moved, the body failed validation) that are only
            // true at this instant; storing them as a `rejected` row would
            // make every later retry with the same body a replay of this
            // refusal (`already_submitted: true`), orphaning a finished guide
            // behind an error the worker already acted on. Return the refusal
            // before the insert so nothing is stored and the transaction rolls
            // back; the worker's retry is then judged on the engine's state at
            // that moment.
            if matches!(
                input.kind,
                ProposalKind::ReviewGuide
                    | ProposalKind::FindingDisposition
                    | ProposalKind::ReviewOutcomes
                    | ProposalKind::EffortEscalation
            ) && let Some(ApplyDecision::Rejected(reason)) = &apply_decision
            {
                return Ok(Err(ProposalSubmissionError::new(
                    ProposalErrorCode::NotAccepted,
                    reason.clone(),
                )));
            }
            let (
                state,
                applied_ref,
                decided_by,
                decision_reason,
                decided_at,
                post_commit_audit_line,
                review_batch_quorum_outcome,
                effort_escalation_applied,
            ) = match apply_decision {
                Some(ApplyDecision::Applied(outcome)) => {
                    pending.append(outcome.pending_events);
                    (
                        ProposalState::Applied,
                        outcome.applied_ref,
                        Some(ProposalDecider::Policy),
                        outcome.decision_reason,
                        Some(now.clone()),
                        outcome.post_commit_audit_line,
                        outcome.review_batch_quorum_outcome,
                        outcome.effort_escalation_applied,
                    )
                }
                Some(ApplyDecision::Rejected(reason)) => (
                    ProposalState::Rejected,
                    None,
                    Some(ProposalDecider::Policy),
                    Some(match ci_probe_error {
                        Some(error) => format!("{reason}\nQueue CI could not be verified: {error}"),
                        None => reason,
                    }),
                    Some(now.clone()),
                    None,
                    None,
                    None,
                ),
                Some(ApplyDecision::Staged(outcome)) => {
                    pending.append(outcome.pending_events);
                    (
                        ProposalState::Proposed,
                        None,
                        None,
                        None,
                        None,
                        outcome.post_commit_audit_line,
                        outcome.review_batch_quorum_outcome,
                        None,
                    )
                }
                None => (ProposalState::Proposed, None, None, None, None, None, None, None),
            };

            // A failed CI probe (pending CI, provider outage, timeout) depends on
            // live external state rather than the payload alone. Keep the rejected
            // audit row, but retire its idempotency key (matching
            // `clear_no_changes_needed_declaration`) so retrying the identical
            // `propose done` command once CI is green or the provider recovers
            // probes CI again instead of replaying the stale rejection.
            let stored_idempotency_key = if input.kind == ProposalKind::RunDone
                && state == ProposalState::Rejected
                && ci_probe_error.is_some()
            {
                format!("{}#refused-{id}", input.idempotency_key)
            } else {
                input.idempotency_key.to_owned()
            };

            tx.execute(
                "INSERT INTO worker_proposals
                     (id, execution_id, work_item_id, kind, payload_json,
                      idempotency_key, state, applied_ref, decided_by, decision_reason, decided_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    id,
                    input.execution_id,
                    input.work_item_id,
                    input.kind.as_str(),
                    &payload_json,
                    &stored_idempotency_key,
                    state.as_str(),
                    applied_ref,
                    decided_by.map(ProposalDecider::as_str),
                    decision_reason,
                    decided_at,
                    now,
                ],
            )?;
            if input.kind == ProposalKind::RunDone && state == ProposalState::Applied {
                record_supersede_close_authorization(&tx, &id, input.execution_id, &payload_json)?;
            }
            if flags.background_coordinator
                && flags.bg_coordinator_followup_triage
                && let Some((_, ref group)) = staged_followup
            {
                let _ = crate::gatekeeper::ingress_followup_proposals_in_tx(&tx, &group.id, Some(input.execution_id))?;
            }
            commit_and_publish(tx, pending, &self.event_bus)?;

            (
                id,
                now,
                stored_idempotency_key,
                state,
                applied_ref,
                decided_by,
                decision_reason,
                decided_at,
                post_commit_audit_line,
                staged_followup,
                review_batch_quorum_outcome,
                preserved_attentions,
                effort_escalation_applied,
            )
        };

        if let Some(audit_line) = post_commit_audit_line
            && let Err(err) = self.append_work_item_description_line(input.work_item_id, &audit_line)
        {
            tracing::warn!(
                execution_id = %input.execution_id,
                work_item_id = %input.work_item_id,
                ?err,
                "deferred_scope proposal: failed to append audit line to description (non-fatal)",
            );
        }

        Ok(Ok(SubmitWorkerProposalOutcome {
            proposal: WorkerProposal::builder()
                .id(id)
                .execution_id(input.execution_id)
                .created_at(now)
                .idempotency_key(stored_idempotency_key)
                .kind(input.kind)
                .payload_json(payload_json)
                .state(state)
                .work_item_id(input.work_item_id)
                .maybe_applied_ref(applied_ref)
                .maybe_decided_by(decided_by)
                .maybe_decision_reason(decision_reason)
                .maybe_decided_at(decided_at)
                .build(),
            already_submitted: false,
            staged_followup,
            review_batch_quorum_outcome,
            signal_retirement: None,
            preserved_attentions,
            effort_escalation_applied,
        }))
    }

    /// Every proposal filed against `work_item_id`, across **all** its
    /// executions, newest first.
    ///
    /// Work-item scope (not execution scope) is the whole point: a resumed
    /// or successor run must see that a prior execution's followup proposal
    /// came back `rejected: duplicate of an existing task`, so it adjusts
    /// instead of re-proposing (dispositions must be visible across
    /// executions, not just in-run — see
    /// `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`).
    /// `state` is unfiltered by default for the same reason — the
    /// `rejected` and `expired` history *is* the useful part.
    pub fn list_worker_proposals_for_work_item(
        &self,
        work_item_id: &str,
        kind: Option<ProposalKind>,
        state: Option<ProposalState>,
    ) -> Result<Vec<WorkerProposal>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_WORKER_PROPOSAL}
             WHERE work_item_id = ?1
               AND (?2 IS NULL OR kind = ?2)
               AND (?3 IS NULL OR state = ?3)
             ORDER BY created_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![work_item_id, kind.map(|k| k.as_str()), state.map(|s| s.as_str())],
            map_worker_proposal,
        )?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// The work item `execution_id` belongs to, or `None` when no such
    /// execution row exists.
    ///
    /// The attribution step needs exactly this one column, and it needs
    /// "row is gone" to be distinguishable from "the read failed" — a
    /// pruned execution and a broken database call for different typed
    /// errors. [`WorkDb::get_execution`] collapses both into `Err`, so this
    /// is the narrow optional-returning read the proposal verbs use.
    pub fn work_item_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT work_item_id FROM work_executions WHERE id = ?1",
            params![execution_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Proposal counts for `execution_id` — total and for `kind`.
    ///
    /// Exposed for the rate-cap surface (and for tests to assert the caps
    /// without reaching into SQL); the submission path counts inside its own
    /// transaction rather than calling this, so the count and the insert
    /// cannot be split by a concurrent writer.
    pub fn count_worker_proposals_for_execution(
        &self,
        execution_id: &str,
        kind: ProposalKind,
    ) -> Result<ProposalCounts> {
        let conn = self.connect()?;
        count_proposals_in_tx(&conn, execution_id, kind)
    }

    /// Every proposal of `kind` filed against `execution_id` specifically
    /// (not the whole work item — see [`Self::list_worker_proposals_for_work_item`]
    /// for that), newest first.
    pub fn list_worker_proposals_for_execution(
        &self,
        execution_id: &str,
        kind: ProposalKind,
    ) -> Result<Vec<WorkerProposal>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_WORKER_PROPOSAL}
             WHERE execution_id = ?1
               AND kind = ?2
             ORDER BY created_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![execution_id, kind.as_str()], map_worker_proposal)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Coordinator-facing read: every `worker_proposals` row across the
    /// whole ledger, optionally narrowed by any combination of
    /// `execution_id` / `work_item_id` / `kind` / `state`, newest first and
    /// bounded by `limit` (`None` → unlimited). Unlike
    /// [`Self::list_worker_proposals_for_work_item`] (worker-tier, scoped to
    /// the caller's own work item) this has no implicit scope — it backs
    /// `bossctl work proposals list`, which per the design's §"UI visibility and
    /// provenance" is where the full ledger (including `rejected`/`expired`
    /// history) is CLI-inspectable.
    pub fn list_worker_proposals(
        &self,
        execution_id: Option<&str>,
        work_item_id: Option<&str>,
        kind: Option<ProposalKind>,
        state: Option<ProposalState>,
        limit: Option<usize>,
    ) -> Result<Vec<WorkerProposal>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_WORKER_PROPOSAL}
             WHERE (?1 IS NULL OR execution_id = ?1)
               AND (?2 IS NULL OR work_item_id = ?2)
               AND (?3 IS NULL OR kind = ?3)
               AND (?4 IS NULL OR state = ?4)
             ORDER BY created_at DESC, id DESC
             LIMIT ?5"
        );
        // `LIMIT` needs a concrete bound in every call, so "unlimited" is
        // spelled as the largest value SQLite's `LIMIT` will accept rather
        // than making the clause itself conditional.
        let limit_value = limit.map(|n| n as i64).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                execution_id,
                work_item_id,
                kind.map(|k| k.as_str()),
                state.map(|s| s.as_str()),
                limit_value,
            ],
            map_worker_proposal,
        )?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Look up one `worker_proposals` row by id, returning `Ok(None)` when no
    /// row exists. Callers that treat a missing id as an error should use
    /// [`Self::get_worker_proposal`].
    pub fn find_worker_proposal(&self, id: &str) -> Result<Option<WorkerProposal>> {
        let conn = self.connect()?;
        find_worker_proposal_by_id(&conn, id)
    }

    /// Coordinator-facing read: one `worker_proposals` row by id — the full
    /// stored record (payload, disposition, decision reason) behind
    /// `bossctl work proposals show`. Errs when no such proposal exists, matching
    /// sibling single-item getters (`get_work_item`, `get_attention_item`).
    pub fn get_worker_proposal(&self, id: &str) -> Result<WorkerProposal> {
        let conn = self.connect()?;
        find_worker_proposal_by_id(&conn, id).require("proposal", id)
    }

    /// Expire undecided (`state = 'proposed'`) proposals of an in-flight-only
    /// kind whose owning execution has reached a terminal status. Called by
    /// the periodic `boss_engine::proposal_expiry_sweep`. Returns the number of
    /// rows expired.
    ///
    /// [`IN_FLIGHT_ONLY_PROPOSAL_KINDS`] is exactly `effort_escalation` and
    /// `blocked` per the design's state semantics (`ProposalState::Expired`'s
    /// doc comment): their sole effect (a worker-signal attention + nudge
    /// pause on the *live* run) is meaningless once the execution is over.
    /// `followup_task` is never touched — a pending followup proposal
    /// outlives its execution by design, sitting in the `followup` attention
    /// group until the human batch-accept gesture decides it. Neither is
    /// `run_done`: a terminal declaration is *about* the execution reaching
    /// its end, so expiring it when the execution goes terminal would erase
    /// the record precisely when it becomes the answer to "did this run
    /// finish, or did the backstop end it?".
    ///
    /// In today's policy both in-flight-only kinds auto-apply synchronously
    /// at submission ([`proposal_apply::apply_policy`]), so a `proposed` row
    /// of either kind normally does not exist and this sweep has nothing to
    /// find in production. It exists as the durable backstop the design's
    /// state semantics call for regardless — a `proposed` row of these kinds
    /// becomes reachable the moment either kind's policy is ever flipped to
    /// `Gated` (a one-line change per that module's own doc), and this sweep
    /// is exercised directly against hand-crafted `proposed` rows in tests.
    pub fn expire_stale_in_flight_proposals(&self) -> Result<usize> {
        let conn = self.connect()?;
        let now = now_string();
        let placeholders = IN_FLIGHT_ONLY_PROPOSAL_KINDS
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE worker_proposals
                SET state = 'expired', decided_by = 'policy', decided_at = ?,
                    decision_reason = 'execution reached a terminal state while this proposal was still undecided'
              WHERE state = 'proposed'
                AND kind IN ({placeholders})
                AND execution_id IN (
                    SELECT id FROM work_executions
                     WHERE status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                )"
        );
        let kind_strs: Vec<&str> = IN_FLIGHT_ONLY_PROPOSAL_KINDS.iter().map(|k| k.as_str()).collect();
        let mut sql_params: Vec<&dyn rusqlite::ToSql> = vec![&now];
        for kind in &kind_strs {
            sql_params.push(kind);
        }
        Ok(conn.execute(&sql, sql_params.as_slice())?)
    }
}

/// See [`WorkDb::expire_stale_in_flight_proposals`].
const IN_FLIGHT_ONLY_PROPOSAL_KINDS: [ProposalKind; 2] = [ProposalKind::EffortEscalation, ProposalKind::Blocked];

/// Count this execution's committed proposals, total and for one kind.
///
/// Counts every row regardless of `state`: the cap bounds how much a run can
/// *submit*, so a proposal that was later rejected or expired still consumed
/// a slot. Anything else would let a loop that keeps getting rejected keep
/// proposing forever — exactly the runaway the cap exists to bound.
pub(super) fn count_proposals_in_tx(
    conn: &Connection,
    execution_id: &str,
    kind: ProposalKind,
) -> Result<ProposalCounts> {
    let (total, for_kind): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(kind = ?2), 0)
         FROM worker_proposals WHERE execution_id = ?1
           AND NOT (kind = 'project_plan' AND state = 'superseded')",
        params![execution_id, kind.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(ProposalCounts {
        total: total.max(0) as usize,
        for_kind: for_kind.max(0) as usize,
    })
}

/// Stamp a human decision on the `worker_proposals` row a `followup_task`
/// group member was staged from (`Attention::source_proposal_id`), inside
/// `tx`. Called from [`crate::attentions::action_attention_group`]'s
/// followup-group path when a human accepts (creates a task from) or
/// skips/dismisses a member — the counterpart to
/// [`crate::proposal_apply::apply_automation_outcome`]'s
/// `Applied`/`Rejected` stamping, except decided by a human
/// ([`boss_protocol::ProposalDecider::Human`]) rather than policy. Without
/// this, a `followup_task` proposal stays `state = 'proposed'` forever even
/// after the human has created or rejected the task it staged — see the
/// design's per-proposal disposition vocabulary.
///
/// A member with no `source_proposal_id` (created by any path other than
/// `boss propose followup-task` — a detector, a manifest, the plain
/// `CreateAttention` RPC) is a no-op: there is no proposal row to update.
pub(crate) fn mark_followup_proposal_decided_in_tx(
    conn: &Connection,
    source_proposal_id: Option<&str>,
    applied_ref: Option<&str>,
    decision_reason: &str,
    decided_by: ProposalDecider,
) -> Result<()> {
    let Some(proposal_id) = source_proposal_id else {
        return Ok(());
    };
    let now = now_string();
    let state = if applied_ref.is_some() {
        ProposalState::Applied
    } else {
        ProposalState::Rejected
    };
    conn.execute(
        "UPDATE worker_proposals
         SET state = ?2, decided_by = ?3, decision_reason = ?4, applied_ref = ?5, decided_at = ?6
         WHERE id = ?1 AND kind = 'followup_task' AND state = 'proposed'",
        params![
            proposal_id,
            state.as_str(),
            decided_by.as_str(),
            decision_reason,
            applied_ref,
            now,
        ],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read this execution's terminal `run_done` declaration, if the worker has made one.
    pub fn execution_run_done_outcome(&self, execution_id: &str) -> Result<Option<boss_protocol::RunDoneOutcome>> {
        let conn = self.connect()?;
        let stored: Option<String> = conn
            .query_row(
                "SELECT run_done_outcome FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(stored) = stored.filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        match stored.parse::<boss_protocol::RunDoneOutcome>() {
            Ok(outcome) => Ok(Some(outcome)),
            Err(err) => {
                tracing::warn!(execution_id, stored_outcome = %stored, %err, "run_done: stored declaration outcome did not parse; treating the run as undeclared");
                Ok(None)
            }
        }
    }

    /// Exact failed command retained with the accepted terminal declaration.
    pub fn execution_blocked_command_evidence(
        &self,
        execution_id: &str,
    ) -> Result<Option<boss_protocol::BlockedCommandEvidence>> {
        let conn = self.connect()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT json_extract(payload_json, '$.blocked_command_evidence')
             FROM worker_proposals WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
             ORDER BY rowid DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        value
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    /// One-line summary from this execution's latest applied `run_done` proposal.
    pub fn execution_run_done_summary(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let payload_json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals
                 WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
                 ORDER BY rowid DESC LIMIT 1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload_json) = payload_json else {
            return Ok(None);
        };
        let payload: boss_protocol::RunDoneProposalPayload = match serde_json::from_str(&payload_json) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(execution_id, %err, "run_done: applied payload_json did not parse for summary");
                return Ok(None);
            }
        };
        Ok(Some(payload.summary).filter(|s| !s.trim().is_empty()))
    }

    /// Read the `superseded_by` PR reference from this execution's latest
    /// applied `run_done` proposal, if any.
    pub fn execution_run_done_superseded_by(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let payload_json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals
                 WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
                 ORDER BY rowid DESC LIMIT 1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload_json) = payload_json else {
            return Ok(None);
        };
        let payload: boss_protocol::RunDoneProposalPayload = match serde_json::from_str(&payload_json) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(execution_id, %err, "run_done: applied payload_json did not parse for superseded_by");
                return Ok(None);
            }
        };
        Ok(payload.superseded_by.filter(|s| !s.trim().is_empty()))
    }

    /// Live executions carrying a stamped `run_done`
    /// declaration made at or before `declared_at_or_before` (epoch seconds).
    /// The stamp is the durable pending-finalize record: a live execution
    /// that still has one has not yet reached its terminal write.
    /// A no-op is eligible only after its exact applied proposal passed the
    /// driver's terminal-boundary validation. Idle activity is not authority.
    pub fn live_executions_with_pending_run_done(
        &self,
        declared_at_or_before: i64,
    ) -> Result<Vec<(String, boss_protocol::RunDoneOutcome)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT e.id, e.run_done_outcome FROM work_executions e
             WHERE e.status IN ('running', 'waiting_human')
               AND (e.run_done_outcome IN ('delivered', 'blocked')
                    OR (e.run_done_outcome = 'no_changes_needed' AND EXISTS (
                        SELECT 1 FROM worker_proposals p WHERE p.execution_id = e.id
                        AND p.kind = 'run_done' AND p.state = 'applied' AND p.no_op_completion_ready = 1)))
               AND run_done_declared_at IS NOT NULL
               AND CAST(run_done_declared_at AS INTEGER) <= ?1
             ORDER BY id",
        )?;
        let rows = stmt.query_map([declared_at_or_before], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut pending = Vec::new();
        for row in rows {
            let (id, outcome) = row?;
            if let Ok(outcome) = outcome.parse::<boss_protocol::RunDoneOutcome>() {
                pending.push((id, outcome));
            }
        }
        Ok(pending)
    }

    /// Persist terminal validation before attempting the no-op completion
    /// transaction. Scoping this to the applied proposal prevents a replacement
    /// declaration from inheriting an earlier turn's validation.
    pub fn mark_no_op_completion_ready(&self, execution_id: &str, proposal_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE worker_proposals SET no_op_completion_ready = 1
             WHERE id = ?2 AND execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
               AND EXISTS (SELECT 1 FROM work_executions WHERE id = ?1
                   AND status IN ('running', 'waiting_human') AND run_done_outcome = 'no_changes_needed')",
            params![execution_id, proposal_id],
        )? > 0)
    }

    /// The exact current no-op that passed terminal-boundary validation.
    /// Recovery must carry this identity through every asynchronous check.
    pub fn ready_no_op_declaration_id(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT p.id FROM worker_proposals p JOIN work_executions e ON e.id = p.execution_id
             WHERE e.id = ?1 AND e.run_done_outcome = 'no_changes_needed'
               AND p.kind = 'run_done' AND p.state = 'applied' AND p.no_op_completion_ready = 1
             ORDER BY p.rowid DESC LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Identify the applied declaration that currently authorizes a no-op.
    /// Callers must revalidate this id in the terminal write transaction.
    pub fn current_no_op_declaration_id(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT p.id FROM worker_proposals p JOIN work_executions e ON e.id = p.execution_id
             WHERE e.id = ?1 AND e.run_done_outcome = 'no_changes_needed'
               AND p.kind = 'run_done' AND p.state = 'applied'
             ORDER BY p.rowid DESC LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Consume a refused `no-changes-needed` declaration: clear the durable
    /// stamp so a later Stop boundary cannot re-accept it without the worker
    /// declaring again, and supersede the applied `run_done` proposal that
    /// made it. Superseding also renames the proposal's idempotency key, so
    /// a fresh declaration with an identical payload is a new submission
    /// that re-stamps, not a replay that returns the dead row. Only a
    /// `no_changes_needed` stamp is touched — a `delivered`/`blocked`
    /// declaration never is. Returns whether a stamp was cleared.
    pub fn clear_no_changes_needed_declaration(&self, execution_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cleared = tx.execute(
            "UPDATE work_executions SET run_done_declared_at = NULL, run_done_outcome = NULL \
             WHERE id = ?1 AND run_done_outcome = ?2",
            params![execution_id, boss_protocol::RunDoneOutcome::NoChangesNeeded.as_str()],
        )? > 0;
        if cleared {
            tx.execute(
                "UPDATE worker_proposals
                 SET state = ?2, decided_by = ?3, decided_at = ?4,
                     decision_reason = 'no-changes-needed declaration refused by the no-op guard; declare again',
                     idempotency_key = idempotency_key || '#refused-' || id
                 WHERE id = (SELECT id FROM worker_proposals
                             WHERE execution_id = ?1 AND kind = ?5 AND state = ?6
                             ORDER BY rowid DESC LIMIT 1)",
                params![
                    execution_id,
                    ProposalState::Superseded.as_str(),
                    boss_protocol::ProposalDecider::Policy.as_str(),
                    now_string(),
                    ProposalKind::RunDone.as_str(),
                    ProposalState::Applied.as_str(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(cleared)
    }

    /// Stamp the backstop's "this run ended without ever declaring" marker.
    pub fn mark_execution_run_undeclared(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET run_undeclared_at = ?2 WHERE id = ?1 AND (run_undeclared_at IS NULL OR run_undeclared_at = '')",
            params![execution_id, now_string()],
        )?;
        if affected == 0 {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_executions WHERE id = ?1)",
                params![execution_id],
                |row| row.get(0),
            )?;
            if !exists {
                bail!("unknown execution: {execution_id}");
            }
        }
        Ok(())
    }

    /// Clear the undeclared-run stamp after a late declaration or after a
    /// human lifts the park. Idempotent when the stamp is already empty.
    pub fn clear_execution_run_undeclared(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET run_undeclared_at = NULL WHERE id = ?1",
            params![execution_id],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Whether the backstop stamped this execution as ending undeclared.
    pub fn execution_run_undeclared(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let at: Option<String> = conn
            .query_row(
                "SELECT run_undeclared_at FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(at.is_some_and(|s| !s.is_empty()))
    }
}

fn record_supersede_close_authorization(
    conn: &Connection,
    proposal_id: &str,
    execution_id: &str,
    payload_json: &str,
) -> Result<()> {
    let Ok(payload) = serde_json::from_str::<boss_protocol::RunDoneProposalPayload>(payload_json) else {
        return Ok(());
    };
    let Some(question) = payload.question.as_ref() else {
        return Ok(());
    };
    if !matches!(question.answer_type, boss_protocol::OperatorAnswerType::YesNo) {
        return Ok(());
    }
    let Some(raw_superseded_by) = payload.superseded_by.as_deref() else {
        return Ok(());
    };
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(());
    };
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(());
    };
    let closed_pr = execution
        .pr_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .or_else(|| task.pr_url.as_deref().filter(|url| !url.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            get_chain_root_task(conn, &task.id)
                .ok()
                .flatten()
                .and_then(|root| root.pr_url)
                .filter(|url| !url.is_empty())
        });
    let Some(closed) = closed_pr else {
        return Ok(());
    };
    let canonical_closed = boss_github::pr_url::canonical_pr_url(&closed).unwrap_or(closed);
    let Ok(resolved) = boss_github::pr_url::resolve_pr_reference(raw_superseded_by, &execution.repo_remote_url) else {
        return Ok(());
    };
    if boss_github::pr_url::same_pr(&resolved, &canonical_closed) {
        return Ok(());
    }
    let auth_json = serde_json::to_string(&boss_protocol::SupersedeCloseAuthorization {
        closed_pr: canonical_closed,
        superseding_pr: resolved,
    })?;
    conn.execute(
        "UPDATE operator_questions SET supersede_close_json = ?2 WHERE proposal_id = ?1",
        params![proposal_id, auth_json],
    )?;
    Ok(())
}

/// No on a plain yes-no or ordinary prerequisite question: record the
/// declined path and grant nothing, matching [`choice_block`].
pub(super) fn declined_block(question: &OperatorQuestionView, timestamp: &str) -> String {
    let no_label = question.answer_type.option_labels().map(|labels| labels.no.as_str());
    let mut lines = format!(
        "\n\n---\n\n## Recorded answer ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** {}\n",
        question.text,
        no_label.unwrap_or("No")
    );
    let no_heading = format!("{}:", no_label.unwrap_or("No"));
    if let Some(no_path) = boss_protocol::explanation_section(&question.explanation, &no_heading) {
        lines.push_str(&format!(
            "- **The worker's {} path:** {no_path}\n",
            no_label.unwrap_or("No")
        ));
    }
    lines.push_str(&format!(
        "- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner recorded this decline on the kanban. Proceed with the declined path named above. It grants no authorization: it does not authorize bypassing any check or exceeding any limit.\n",
        question.explanation, question.execution_id
    ));
    lines
}

/// The brief addendum for a multiple-choice answer: the chosen option,
/// verbatim, plus any structured per-option addendum. Unlike
/// [`authorization_block`] it grants nothing beyond the decision itself.
pub(super) fn choice_block(question: &OperatorQuestionView, choice: &str, timestamp: &str) -> String {
    let addendum_line = question
        .answer_type
        .choice_option(choice)
        .and_then(|option| option.addendum.as_deref())
        .map_or_else(String::new, |addendum| format!("- **Option addendum:** {addendum}\n"));
    format!(
        "\n\n---\n\n## Recorded answer ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Options offered:** {}\n\
- **Operator chose:** {choice}\n\
{addendum_line}\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The operator recorded this choice on the kanban. Proceed with the chosen option. It decides exactly the question above and nothing broader: it does not authorize bypassing any check or exceeding any limit.\n",
        question.text,
        match &question.answer_type {
            OperatorAnswerType::MultipleChoice { choices, .. } | OperatorAnswerType::PerItemChoice { choices, .. } => {
                choices.join(" / ")
            }
            _ => String::new(),
        },
        question.explanation,
        question.execution_id
    )
}

pub(super) fn authorization_block(question: &OperatorQuestionView, timestamp: &str) -> String {
    format!(
        "\n\n---\n\n## Repo owner approval ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** Yes\n\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner recorded this answer. It is explicit, human-granted approval for exactly what the question asks and nothing broader. Treat it as the authorization the worker rules require before relaxing a check or exceeding a limit for this task; state in the PR body that this was approved by the repo owner on the date above. It does not authorize bypassing any other check, and it does not change what the repository's checks enforce.\n",
        question.text, question.explanation, question.execution_id
    )
}

/// The bypass answer to a split-vs-file-count-bypass question: keep this change
/// in one PR, recording the approved file count separately from the free-form
/// bypass reason.
pub(super) fn file_count_bypass_authorization_block(
    question: &OperatorQuestionView,
    spec: &boss_protocol::FileCountBypassSpec,
    timestamp: &str,
) -> String {
    // Split / Bypass limit records the No option. No-coherent-split records Yes
    // (keep one PR). A question asked before options were named records "No".
    let answer = if question.answer_type.no_coherent_split().is_some() {
        "Yes"
    } else {
        question
            .answer_type
            .option_labels()
            .map_or("No", |labels| labels.no.as_str())
    };
    format!(
        "\n\n---\n\n## Repo owner approval ({timestamp})\n\n\
- **Question the previous worker asked:** {}\n\
- **Answer:** {answer} — keep this change in one PR\n\
- **Authorized exception:** change/file-count for this PR only, up to {} files (repository limit {})\n\
- **The worker's explanation:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner recorded this answer. It is explicit, human-granted approval to finish this change as a single PR by declaring `BYPASS_CHANGE_FILE_COUNT=Split-vs-bypass question answered {answer} by the repo owner on {timestamp}; one-PR exception for this PR only` in the commit description. Checkleft does not enforce the approved count. Before pushing, compare the non-deleted file count from `jj diff --stat` against the PR base with the approved bound above and ask again if it is over. It does not authorize bypassing any other check, raising any other limit, or using the exception on a different PR. State in the PR body that this file-count exception was approved by the repo owner on the date above.\n",
        question.text, spec.files, spec.limit, question.explanation, question.execution_id
    )
}

// ---- tests ----

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_protocol::{PROPOSAL_CAP_PER_KIND_PER_EXECUTION, PROPOSAL_CAP_TOTAL_PER_EXECUTION, ProposalErrorCode};

    #[test]
    fn proposal_retention_keeps_pending_recent_live_and_referenced_payloads() {
        let (_dir, db) = open_db();
        let (execution, task) = execution_for_new_chore(&db, "Retention");
        let (live, _) = execution_for_new_chore(&db, "Live");
        let (recent, _) = execution_for_new_chore(&db, "Recently finished");
        let now = 2_000_000_000_i64;
        let cutoff = now - 90 * 24 * 60 * 60;
        let old = (cutoff - 1).to_string();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
            params![execution, old],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
            params![recent, cutoff.to_string()],
        )
        .unwrap();
        for (id, state, owner, decided) in [
            ("applied", "applied", &execution, Some(old.clone())),
            ("rejected", "rejected", &execution, Some(old.clone())),
            ("superseded", "superseded", &execution, Some(old.clone())),
            ("expired", "expired", &execution, Some(old.clone())),
            ("pending", "proposed", &execution, Some(old.clone())),
            ("unknown", "future-state", &execution, Some(old.clone())),
            ("missing", "applied", &execution, None),
            ("boundary", "applied", &execution, Some(cutoff.to_string())),
            ("live", "applied", &live, Some(old.clone())),
            ("recent", "applied", &recent, Some(old.clone())),
            ("attention", "applied", &execution, Some(old.clone())),
            ("question", "applied", &execution, Some(old.clone())),
            ("action", "applied", &execution, Some(old.clone())),
            ("report", "applied", &execution, Some(old.clone())),
            ("final", "applied", &execution, Some(old.clone())),
            ("verdict", "applied", &execution, Some(old.clone())),
        ] {
            conn.execute(
                "INSERT INTO worker_proposals
                 (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at, decided_at)
                 VALUES (?1, ?2, ?3, 'review_report', 'preserved body', ?1, ?4, ?5, ?6)",
                params![id, owner, task, state, old, decided],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO pr_review_batches
             (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number,
              pr_url, status, target_sha, updated_at, final_verdict_proposal_id)
             VALUES ('retention', ?1, 'base', '{}', ?2, 'pre_merge', 1,
                     'https://github.com/test/repo/pull/1', 'completed', 'head', ?2, 'final')",
            params![task, old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attention_groups
             (id, product_id, kind, association_task_id, source_kind, grouping_key, created_at)
             SELECT 'retention', product_id, 'followup', id, 'worker', 'retention', ?2 FROM tasks WHERE id = ?1",
            params![task, old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attentions (id, group_id, ordinal, created_at, source_proposal_id)
             VALUES ('retention', 'retention', 1, ?1, 'attention')",
            [&old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
             (id, batch_id, attempt, created_at, provider_effort, requested_driver,
              resolved_model, role, status, updated_at, execution_id, report_proposal_id)
             VALUES ('member', 'retention', 1, ?1, 'medium', 'codex',
                     'test-model', 'codex_reviewer', 'reported', ?1, ?2, 'report')",
            params![old, execution],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts
             (id, execution_id, work_item_id, gate_outcome, created_at, proposal_id)
             VALUES ('verdict', ?1, ?2, 'passed', ?3, 'verdict')",
            params![execution, task, old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('question', ?1, ?2, 'question', '{}', 'open', ?3)",
            params![task, execution, old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO progression_actions
             (id, work_item_id, execution_id, proposal_id, fingerprint, stuck_kind, verb, created_at)
             VALUES ('action', ?1, ?2, 'action', 'fingerprint', 'stuck', 'retry', ?3)",
            params![task, execution, old],
        )
        .unwrap();
        drop(conn);
        assert_eq!(db.prune_decided_worker_proposals(now).unwrap(), 4);
        assert_eq!(db.prune_decided_worker_proposals(now).unwrap(), 0);
        for id in [
            "pending",
            "unknown",
            "missing",
            "boundary",
            "live",
            "recent",
            "attention",
            "question",
            "action",
            "report",
            "final",
            "verdict",
        ] {
            let body: String = db
                .connect()
                .unwrap()
                .query_row("SELECT payload_json FROM worker_proposals WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(body, "preserved body", "{id}");
        }
    }

    #[test]
    fn no_op_validation_upgrade_preserves_applied_proposals_without_authorizing_completion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work.db");
        let db = WorkDb::open(path.clone()).unwrap();
        let (execution_id, work_item_id) = execution_for_new_chore(&db, "No-op upgrade");
        let proposal = submit(
            &db,
            &execution_id,
            &work_item_id,
            ProposalKind::RunDone,
            r#"{"outcome":"no_changes_needed","summary":"Already fixed"}"#,
            "no-op-upgrade",
        )
        .unwrap()
        .proposal;
        db.connect()
            .unwrap()
            .execute_batch(
                "ALTER TABLE worker_proposals DROP COLUMN no_op_completion_ready;
             DELETE FROM schema_migrations WHERE id = '20261117_0212_no_op_completion_ready';",
            )
            .unwrap();
        drop(db);
        let upgraded = WorkDb::open(path).unwrap();
        assert_eq!(upgraded.get_worker_proposal(&proposal.id).unwrap(), proposal);
        assert!(upgraded.ready_no_op_declaration_id(&execution_id).unwrap().is_none());
        assert!(
            upgraded
                .live_executions_with_pending_run_done(i64::MAX)
                .unwrap()
                .is_empty()
        );
    }

    /// A product, chore, and `ready` execution — the minimum context a
    /// proposal needs, since `execution_id` is a hard FK.
    fn execution_for_new_chore(db: &WorkDb, chore_name: &str) -> (String, String) {
        let product = create_test_product(db);
        let chore = create_test_chore(db, product.id, chore_name);
        let execution = create_ready_chore_execution(db, chore.id.clone());
        (execution.id, chore.id)
    }

    fn submit(
        db: &WorkDb,
        execution_id: &str,
        work_item_id: &str,
        kind: ProposalKind,
        payload_json: &str,
        idempotency_key: &str,
    ) -> std::result::Result<SubmitWorkerProposalOutcome, ProposalSubmissionError> {
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind,
            payload_json,
            idempotency_key,
        })
        .unwrap()
    }

    /// A `kind`-appropriate valid `payload_json`, varied by `i` so repeated
    /// calls produce distinct content. This module calls
    /// `WorkDb::submit_worker_proposal` directly, bypassing the
    /// `SubmitProposal` RPC handler's `validate_payload` step — so unlike
    /// the RPC-level tests (`app::tests::proposals`), a wrong-shaped payload
    /// here isn't caught by validation. It IS caught by the apply
    /// pipeline's `serde_json` deserialization for auto-apply kinds
    /// (`crate::proposal_apply`), so every kind needs its real shape.
    fn payload_json_for(kind: ProposalKind, i: usize) -> String {
        match kind {
            ProposalKind::Attention => format!(r#"{{"title":"T{i}","body_markdown":"B{i}"}}"#),
            ProposalKind::EffortEscalation => format!(r#"{{"requested_level":"large","reason":"n{i}"}}"#),
            ProposalKind::Blocked => format!(r#"{{"reason":"n{i}"}}"#),
            ProposalKind::DeferredScope => {
                format!(r#"{{"category":"later","summary":"Deferred item {i}","reason":"n{i}"}}"#)
            }
            ProposalKind::FollowupTask => {
                format!(r#"{{"proposed_name":"N{i}","proposed_description":"D{i}","rationale":"R{i}"}}"#)
            }
            ProposalKind::AutomationOutcome => format!(r#"{{"outcome":"skip","reason":"n{i}"}}"#),
            // `spinyfin/mono` matches `TEST_REPO_REMOTE_URL`, the repo every
            // `create_test_product` call in this module uses, so this
            // auto-applies rather than being rejected on a repo-slug
            // mismatch.
            ProposalKind::PrCreated => format!(r#"{{"pr_url":"https://github.com/spinyfin/mono/pull/{}"}}"#, i + 1),
            ProposalKind::ProjectPlan => serde_json::json!({
                "design_task_id": "task_design", "submitted_execution_id": "exec_design",
                "plan": {"entries": [{
                    "title": format!("Project plan entry {i}"), "kind": "project_task",
                    "deliverables": ["Ship the plan."], "likely_changed_files": ["src/lib.rs"],
                    "estimated_changed_files": 1, "estimated_changed_lines": 100,
                    "effort": "small", "reasoning": "One reviewable unit.", "description": "Implement the unit.",
                }], "edges": []}
            })
            .to_string(),
            ProposalKind::ReviewGuide => format!(r#"{{"body_markdown":"Guide {i}"}}"#),
            ProposalKind::ReviewReport => {
                format!(
                    r#"{{"batch_id":"rvb_missing","target_sha":"head_missing","report":{{"batch_id":"rvb_missing","pr_url":"https://github.com/spinyfin/mono/pull/1","target_sha":"head_missing","phase":"pre_merge","summary":"Clean {i}.","coverage":{{"files_inspected":[],"files_omitted":[],"limitations":[]}},"findings":[]}}}}"#
                )
            }
            ProposalKind::ReviewOutcomes => r#"{"outcomes":[]}"#.into(),
            ProposalKind::ReviewVerdict => {
                format!(r#"{{"batch_id":"rvb_missing","verdict":{{"outcome":"approved_{i}"}}}}"#)
            }
            ProposalKind::FindingDisposition => {
                format!(r#"{{"finding_id":"f_{i}","disposition":"rejected_premise","evidence":"src/lib.rs:42"}}"#)
            }
            ProposalKind::RunDone => format!(r#"{{"outcome":"delivered","summary":"S{i}"}}"#),
            ProposalKind::Wait => format!(r#"{{"reason":"wait {i}","duration_secs":60}}"#),
            // Applied by `submit_progression_verb`, which has its own tests.
            ProposalKind::Revise
            | ProposalKind::SupersedeRevision
            | ProposalKind::Precursor
            | ProposalKind::Depend
            | ProposalKind::Undepend
            | ProposalKind::Redispatch
            | ProposalKind::ClearSignal
            | ProposalKind::ArchiveRevision
            | ProposalKind::Unblock => unreachable!("progression verbs do not use the generic pipeline"),
        }
    }

    /// Submit `n` distinct proposals of `kind`, asserting each is accepted.
    /// Distinct keys, so none of them collapses onto a replay.
    fn fill(db: &WorkDb, execution_id: &str, work_item_id: &str, kind: ProposalKind, n: usize) {
        for i in 0..n {
            submit(
                db,
                execution_id,
                work_item_id,
                kind,
                &payload_json_for(kind, i),
                &format!("key-{kind}-{i}"),
            )
            .unwrap_or_else(|err| panic!("submission {i} of {n} should be under the cap, got {err}"));
        }
    }

    /// `followup_task` is Gated (the human batch-accept gesture decides it,
    /// per design) — a fresh submission must land untouched in `proposed`
    /// with no disposition stamped.
    #[test]
    fn fresh_submission_of_a_gated_kind_lands_in_proposed_with_a_prp_id() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"n","proposed_description":"d","rationale":"r"}"#,
            "key-1",
        )
        .unwrap();

        assert!(!outcome.already_submitted);
        assert!(outcome.proposal.id.starts_with("prp_"), "{}", outcome.proposal.id);
        assert_eq!(outcome.proposal.state, ProposalState::Proposed);
        assert_eq!(outcome.proposal.execution_id, execution_id);
        assert_eq!(outcome.proposal.work_item_id.as_deref(), Some(chore_id.as_str()));
        assert_eq!(outcome.proposal.kind, ProposalKind::FollowupTask);
        assert_eq!(outcome.proposal.decided_by, None);
        assert_eq!(outcome.proposal.decided_at, None);
        assert_eq!(outcome.proposal.applied_ref, None);
    }

    // ---- apply pipeline: one test per auto-apply kind ----

    /// `attention` auto-applies straight to a `work_attention_items` row,
    /// carrying the worker-supplied `attention_kind` through verbatim.
    #[test]
    fn auto_apply_attention_creates_an_attention_item_with_the_supplied_kind() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Attention,
            r#"{"title":"Heads up","body_markdown":"details","attention_kind":"question"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(
            outcome.proposal.decided_by,
            Some(boss_protocol::ProposalDecider::Policy)
        );
        assert!(outcome.proposal.decided_at.is_some());
        let applied_ref = outcome.proposal.applied_ref.clone().expect("applied_ref must be set");
        assert!(applied_ref.starts_with("attn_"), "{applied_ref}");

        let items = db.list_attention_items(&execution_id).unwrap();
        let item = items
            .iter()
            .find(|i| i.id == applied_ref)
            .expect("attention item must exist");
        assert_eq!(item.kind, "question");
        assert_eq!(item.title, "Heads up");
        assert_eq!(item.body_markdown, "details");
        assert_eq!(item.status, "open");
    }

    /// `attention` with no `attention_kind` falls back to the engine
    /// default rather than an empty/invalid `work_attention_items.kind`.
    #[test]
    fn auto_apply_attention_defaults_the_kind_when_unspecified() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Attention,
            r#"{"title":"Heads up","body_markdown":"details"}"#,
            "key-1",
        )
        .unwrap();

        let applied_ref = outcome.proposal.applied_ref.unwrap();
        let items = db.list_attention_items(&execution_id).unwrap();
        let item = items.iter().find(|i| i.id == applied_ref).unwrap();
        assert_eq!(item.kind, proposal_apply::ATTENTION_PROPOSAL_DEFAULT_KIND);
    }

    mod effort_tests;

    /// `blocked` auto-applies the same as the legacy `[blocked]` marker: a
    /// `worker_blocked`-kind attention item, pausing the auto-nudge loop the
    /// same reactive way `effort_escalation` does.
    #[test]
    fn auto_apply_blocked_files_a_worker_blocked_attention() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"bazel E0583 survives clean --expunge"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let applied_ref = outcome.proposal.applied_ref.unwrap();

        let items = db.list_attention_items(&execution_id).unwrap();
        let item = items.iter().find(|i| i.id == applied_ref).unwrap();
        assert_eq!(
            item.kind,
            boss_engine_storage_values::attention_kinds::WORKER_BLOCKED_ATTENTION_KIND
        );
        assert_eq!(item.status, "open");
        assert!(item.body_markdown.contains("bazel E0583"));
    }

    /// Historical follow-ups do not require a classified marker.
    #[test]
    fn historical_followup_has_no_classification_parse_warning() {
        let (_dir, db) = open_db();
        let (execution_id, _) = execution_for_new_chore(&db, "Verify historical followup");
        let conn = db.connect().unwrap();
        let task = crate::deferred_scope::create_followup_in_tx(
            &conn,
            None,
            &execution_id,
            "historical-proposal",
            "[deferred-scope] summary=\"Additional verification\" reason=\"Needs access\"",
        )
        .unwrap();
        assert!(task.description.contains("Additional verification"));
        assert!(!task.description.contains("Parse warning"), "{}", task.description);
    }

    #[test]
    fn auto_apply_deferred_scope_later_creates_candidate_and_appends_audit_line_without_creating_task() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let product_id = match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.product_id,
            other => panic!("expected chore/task, got {other:?}"),
        };

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::DeferredScope,
            r#"{"category":"later","summary":"third data source wiring","reason":"needs a new ingestion pipeline"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let applied_ref = outcome.proposal.applied_ref.unwrap();
        let candidate = db
            .get_candidate(&applied_ref)
            .unwrap()
            .expect("later deferred_scope must create a stored candidate");
        assert_eq!(candidate.state, "unreviewed");
        assert!(candidate.name.contains("third data source wiring"));
        assert!(candidate.rationale.contains("needs a new ingestion pipeline"));
        assert_eq!(
            db.list_tasks(&product_id, None, None, false).unwrap().len(),
            1,
            "deferred_scope must never auto-create a task"
        );

        let work_item = db.get_work_item(&chore_id).unwrap();
        let description = match &work_item {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.description.clone(),
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert!(description.contains("[deferred-scope] epoch"), "{description}");
        assert!(description.contains(r#"category="later""#), "{description}");
        assert!(
            description.contains(r#"summary="third data source wiring""#),
            "{description}"
        );
    }

    #[test]
    fn a_failed_post_commit_audit_append_leaves_the_committed_proposal_standing() {
        let (_dir, db) = open_db();
        let (execution_id, _chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            "task_that_does_not_exist",
            ProposalKind::DeferredScope,
            r#"{"category":"later","summary":"third data source wiring","reason":"needs a new ingestion pipeline"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let applied_ref = outcome.proposal.applied_ref.unwrap();
        assert!(
            db.get_candidate(&applied_ref).unwrap().is_some(),
            "the candidate committed with the proposal row"
        );
        assert!(
            db.find_worker_proposal_by_idempotency_key(&execution_id, "key-1")
                .unwrap()
                .is_some(),
            "the proposal row is durable"
        );
    }

    /// Storage owns description-trail appends:
    /// it adds the line verbatim after the existing text.
    #[test]
    fn append_work_item_description_line_adds_the_line_verbatim_to_the_description() {
        let (_dir, db) = open_db();
        let (_execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let description = |db: &WorkDb| match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.description,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        let before = description(&db);

        db.append_work_item_description_line(&chore_id, "\n[doc-detector] first line")
            .unwrap();
        db.append_work_item_description_line(&chore_id, "\n[doc-detector] second line")
            .unwrap();

        assert_eq!(
            description(&db),
            format!("{before}\n[doc-detector] first line\n[doc-detector] second line")
        );
        assert!(
            db.append_work_item_description_line("task_that_does_not_exist", "\nx")
                .is_err()
        );
    }

    #[test]
    fn concurrent_description_appends_preserve_every_line() {
        let (_dir, db) = open_db();
        let (_execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let db = &db;
                let chore_id = &chore_id;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for line in 0..10 {
                        db.append_work_item_description_line(chore_id, &format!("\nwriter {writer} line {line}"))
                            .unwrap();
                    }
                });
            }
        });
        let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
            panic!("expected a chore");
        };
        for writer in 0..8 {
            for line in 0..10 {
                let expected = format!("writer {writer} line {line}");
                assert_eq!(task.description.lines().filter(|text| *text == expected).count(), 1);
            }
        }
    }

    #[test]
    fn auto_apply_deferred_scope_blocked_records_origin_gap_without_creating_task_or_candidate() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let product_id = match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.product_id,
            other => panic!("expected chore/task, got {other:?}"),
        };

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::DeferredScope,
            r#"{"category":"blocked","blocker_kind":"access","unblock_condition":"Grant Buildkite read access","summary":"live pipeline verification","reason":"worker has no Buildkite credentials"}"#,
            "key-blocked-1",
        )
        .unwrap();
        let gap_id = outcome.proposal.applied_ref.unwrap();
        let gap = db.origin_gap(&gap_id).unwrap().expect("origin gap recorded");
        assert_eq!(gap.blocker_kind, crate::origin_gaps::BlockerKind::Access);
        assert_eq!(gap.unblock_condition, "Grant Buildkite read access");
        assert!(db.list_candidates(&product_id).unwrap().is_empty());
        assert_eq!(db.list_tasks(&product_id, None, None, false).unwrap().len(), 1);
    }

    /// The returned row must be what a later read sees, not an optimistic
    /// reconstruction that drifts from storage.
    #[test]
    fn returned_row_matches_the_stored_row() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();

        let listed = db.list_worker_proposals_for_work_item(&chore_id, None, None).unwrap();
        assert_eq!(listed, vec![outcome.proposal]);
    }

    #[test]
    fn resubmitting_the_same_key_returns_the_existing_row() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let first = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();
        let replay = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();

        assert!(replay.already_submitted);
        assert_eq!(replay.proposal, first.proposal);
        assert_eq!(
            db.list_worker_proposals_for_work_item(&chore_id, None, None)
                .unwrap()
                .len(),
            1,
            "a replay must not insert a second row"
        );
    }

    /// The same key under a *different* execution is a different proposal:
    /// the UNIQUE constraint is `(execution_id, idempotency_key)`, so a
    /// successor run replaying its predecessor's command still files its own
    /// row and is attributable to itself.
    #[test]
    fn same_key_under_another_execution_is_a_distinct_row() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Cleanup");
        let first = create_ready_chore_execution(&db, chore.id.clone());
        let second = create_ready_chore_execution(&db, chore.id.clone());

        let a = submit(
            &db,
            &first.id,
            &chore.id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();
        let b = submit(
            &db,
            &second.id,
            &chore.id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();

        assert!(!b.already_submitted);
        assert_ne!(a.proposal.id, b.proposal.id);
        assert_eq!(
            db.list_worker_proposals_for_work_item(&chore.id, None, None)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn per_kind_cap_refuses_the_submission_past_the_limit() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        fill(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
        );

        let refusal = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"one too many"}"#,
            "key-over",
        )
        .unwrap_err();
        assert_eq!(refusal.code, ProposalErrorCode::RateLimited);

        // Only this kind is exhausted — a different kind still goes through.
        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::DeferredScope,
            r#"{"category":"later","summary":"s","reason":"r"}"#,
            "key-other-kind",
        )
        .expect("a different kind has its own budget");
    }

    #[test]
    fn total_cap_refuses_once_the_whole_budget_is_spent() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        // Spread across kinds so the per-kind cap never fires first.
        let mut submitted = 0usize;
        for &kind in ProposalKind::ALL.iter().filter(|kind| !kind.is_progression_verb()) {
            let room = PROPOSAL_CAP_TOTAL_PER_EXECUTION - submitted;
            let take = room.min(PROPOSAL_CAP_PER_KIND_PER_EXECUTION);
            fill(&db, &execution_id, &chore_id, kind, take);
            submitted += take;
            if submitted == PROPOSAL_CAP_TOTAL_PER_EXECUTION {
                break;
            }
        }
        assert_eq!(submitted, PROPOSAL_CAP_TOTAL_PER_EXECUTION);

        let refusal = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Attention,
            r#"{"title":"t","body_markdown":"b"}"#,
            "key-over-total",
        )
        .unwrap_err();
        assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
        assert!(refusal.message.contains("across all kinds"), "{}", refusal.message);
    }

    /// A replay at the cap must still succeed. Otherwise a worker that
    /// spends its budget and then retries any earlier command — a dropped
    /// reply, a resumed run re-running its script — gets a spurious
    /// rate-limit for work it already did.
    #[test]
    fn replay_is_not_charged_against_an_exhausted_cap() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        fill(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
        );

        let replay = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"n0"}"#,
            "key-blocked-0",
        )
        .expect("a replay of an already-stored proposal must not be rate-limited");
        assert!(replay.already_submitted);
    }

    /// Caps are per execution, so a fresh execution on the same work item
    /// starts with a full budget — the cap bounds one runaway run, not the
    /// work item's whole lifetime.
    #[test]
    fn caps_reset_for_a_new_execution_on_the_same_work_item() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Cleanup");
        let first = create_ready_chore_execution(&db, chore.id.clone());
        fill(
            &db,
            &first.id,
            &chore.id,
            ProposalKind::Blocked,
            PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
        );

        let second = create_ready_chore_execution(&db, chore.id.clone());
        submit(
            &db,
            &second.id,
            &chore.id,
            ProposalKind::Blocked,
            r#"{"reason":"fresh run"}"#,
            "key-fresh",
        )
        .expect("a new execution starts with a full budget");
    }

    /// The read a successor run depends on: proposals from every execution
    /// of the work item, with the prior run's disposition attached.
    #[test]
    fn listing_spans_executions_and_carries_dispositions() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Cleanup");
        let first = create_ready_chore_execution(&db, chore.id.clone());
        let second = create_ready_chore_execution(&db, chore.id.clone());

        let old = submit(
            &db,
            &first.id,
            &chore.id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"n","proposed_description":"d","rationale":"r"}"#,
            "key-old",
        )
        .unwrap();
        submit(
            &db,
            &second.id,
            &chore.id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-new",
        )
        .unwrap();

        // Stamp the predecessor's disposition the way the apply pipeline
        // eventually will, so the successor's read carries the reason.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE worker_proposals
                 SET state = 'rejected', decided_by = 'human',
                     decision_reason = 'duplicate of an existing task', decided_at = '1747000000'
                 WHERE id = ?1",
                params![old.proposal.id],
            )
            .unwrap();

        let all = db.list_worker_proposals_for_work_item(&chore.id, None, None).unwrap();
        assert_eq!(all.len(), 2, "listing must span both executions");

        let rejected = all.iter().find(|p| p.id == old.proposal.id).unwrap();
        assert_eq!(rejected.state, ProposalState::Rejected);
        assert_eq!(
            rejected.decision_reason.as_deref(),
            Some("duplicate of an existing task")
        );
        assert_eq!(rejected.decided_by, Some(boss_protocol::ProposalDecider::Human));
    }

    #[test]
    fn listing_filters_by_kind_and_state() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        // AutoApply — lands `applied`.
        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-b",
        )
        .unwrap();
        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::DeferredScope,
            r#"{"category":"later","summary":"s","reason":"r"}"#,
            "key-d",
        )
        .unwrap();
        // Gated — stays `proposed`.
        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"n","proposed_description":"d","rationale":"r"}"#,
            "key-f",
        )
        .unwrap();

        let blocked = db
            .list_worker_proposals_for_work_item(&chore_id, Some(ProposalKind::Blocked), None)
            .unwrap();
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].kind, ProposalKind::Blocked);

        assert_eq!(
            db.list_worker_proposals_for_work_item(&chore_id, None, Some(ProposalState::Applied))
                .unwrap()
                .len(),
            2,
            "blocked + deferred_scope auto-applied"
        );
        assert_eq!(
            db.list_worker_proposals_for_work_item(&chore_id, None, Some(ProposalState::Proposed))
                .unwrap()
                .len(),
            1,
            "followup_task is gated"
        );
    }

    /// Another work item's proposals must never leak into this one's
    /// listing — the scope is the caller's own work item, by construction.
    #[test]
    fn listing_excludes_other_work_items() {
        let (_dir, db) = open_db();
        let (mine, my_chore) = execution_for_new_chore(&db, "Mine");
        let (theirs, their_chore) = execution_for_new_chore(&db, "Theirs");

        submit(
            &db,
            &mine,
            &my_chore,
            ProposalKind::Blocked,
            r#"{"reason":"mine"}"#,
            "key-1",
        )
        .unwrap();
        submit(
            &db,
            &theirs,
            &their_chore,
            ProposalKind::Blocked,
            r#"{"reason":"theirs"}"#,
            "key-1",
        )
        .unwrap();

        let listed = db.list_worker_proposals_for_work_item(&my_chore, None, None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].execution_id, mine);
    }

    /// [`WorkDb::list_worker_proposals`] is the unscoped, coordinator-facing
    /// read behind `bossctl work proposals list` — unlike
    /// `list_worker_proposals_for_work_item`, it has no implicit scope and
    /// every filter (execution/work-item/kind/state) is optional and
    /// independently applicable.
    #[test]
    fn list_worker_proposals_supports_every_filter_combination() {
        let (_dir, db) = open_db();
        let (mine, my_chore) = execution_for_new_chore(&db, "Mine");
        let (theirs, their_chore) = execution_for_new_chore(&db, "Theirs");

        submit(
            &db,
            &mine,
            &my_chore,
            ProposalKind::Blocked,
            r#"{"reason":"mine"}"#,
            "key-1",
        )
        .unwrap();
        submit(
            &db,
            &mine,
            &my_chore,
            ProposalKind::EffortEscalation,
            r#"{"reason":"mine-2","requested_level":"large"}"#,
            "key-2",
        )
        .unwrap();
        submit(
            &db,
            &theirs,
            &their_chore,
            ProposalKind::Blocked,
            r#"{"reason":"theirs"}"#,
            "key-1",
        )
        .unwrap();

        // No filters: every proposal in the ledger.
        assert_eq!(db.list_worker_proposals(None, None, None, None, None).unwrap().len(), 3);

        // execution_id filter.
        let by_execution = db.list_worker_proposals(Some(&mine), None, None, None, None).unwrap();
        assert_eq!(by_execution.len(), 2);
        assert!(by_execution.iter().all(|p| p.execution_id == mine));

        // work_item_id filter.
        let by_work_item = db
            .list_worker_proposals(None, Some(&their_chore), None, None, None)
            .unwrap();
        assert_eq!(by_work_item.len(), 1);
        assert_eq!(by_work_item[0].execution_id, theirs);

        // kind filter, applied across both work items.
        let by_kind = db
            .list_worker_proposals(None, None, Some(ProposalKind::Blocked), None, None)
            .unwrap();
        assert_eq!(by_kind.len(), 2);

        // Combined execution_id + kind filter.
        let combined = db
            .list_worker_proposals(Some(&mine), None, Some(ProposalKind::EffortEscalation), None, None)
            .unwrap();
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].idempotency_key, "key-2");

        // state filter: every seeded proposal here auto-applies (Blocked /
        // EffortEscalation are both AutoApply kinds), so filtering to
        // `Proposed` should find none.
        let none_proposed = db
            .list_worker_proposals(None, None, None, Some(ProposalState::Proposed), None)
            .unwrap();
        assert!(none_proposed.is_empty());
        let all_applied = db
            .list_worker_proposals(None, None, None, Some(ProposalState::Applied), None)
            .unwrap();
        assert_eq!(all_applied.len(), 3);
    }

    /// `limit` bounds the result count and keeps the newest-first rows —
    /// the coordinator-facing surface must not return an unbounded set.
    #[test]
    fn list_worker_proposals_limit_bounds_and_keeps_newest_first() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        fill(&db, &execution_id, &chore_id, ProposalKind::Blocked, 3);

        let unlimited = db.list_worker_proposals(None, None, None, None, None).unwrap();
        assert_eq!(unlimited.len(), 3);

        let limited = db.list_worker_proposals(None, None, None, None, Some(2)).unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited, unlimited[..2]);
    }

    /// [`WorkDb::get_worker_proposal`] is the coordinator-facing single-row
    /// read behind `bossctl proposals show`: it returns the full record for
    /// a known id and errs (rather than returning `None`) for an unknown
    /// one, matching sibling single-item getters.
    #[test]
    fn get_worker_proposal_returns_the_full_row_or_errs_on_unknown_id() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::Blocked,
            r#"{"reason":"stuck"}"#,
            "key-1",
        )
        .unwrap();

        let fetched = db.get_worker_proposal(&outcome.proposal.id).unwrap();
        assert_eq!(fetched, outcome.proposal);

        let err = db.get_worker_proposal("prp_does_not_exist").unwrap_err();
        assert!(err.to_string().contains("prp_does_not_exist"), "{err}");
    }

    #[test]
    fn counts_are_scoped_to_the_execution_and_kind() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        fill(&db, &execution_id, &chore_id, ProposalKind::Blocked, 3);
        fill(&db, &execution_id, &chore_id, ProposalKind::Attention, 2);

        let counts = db
            .count_worker_proposals_for_execution(&execution_id, ProposalKind::Blocked)
            .unwrap();
        assert_eq!(counts.total, 5);
        assert_eq!(counts.for_kind, 3);
    }

    #[test]
    fn counting_an_execution_with_no_proposals_is_zero_not_an_error() {
        let (_dir, db) = open_db();
        let (execution_id, _) = execution_for_new_chore(&db, "Cleanup");
        let counts = db
            .count_worker_proposals_for_execution(&execution_id, ProposalKind::Blocked)
            .unwrap();
        assert_eq!(counts, ProposalCounts { total: 0, for_kind: 0 });
    }

    // ---- task 6: followup_task staging (gated, but the group member is
    // written synchronously at submission) ----

    /// A `followup_task` submission stays `proposed` (task creation still
    /// needs the human batch-accept gesture) but its member is written into
    /// the originating task's `followup` attention group immediately, with
    /// `source_proposal_id` stamped for provenance.
    #[test]
    fn followup_task_stages_a_group_member_with_source_proposal_id() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"Add retries","proposed_description":"d","rationale":"r","proposed_effort":"small"}"#,
            "key-1",
        )
        .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Proposed);
        assert_eq!(outcome.proposal.applied_ref, None);

        let all_open = db
            .list_attention_groups(
                &chore_product_id(&db, &chore_id),
                None,
                Some(&chore_id),
                Some("followup"),
                None,
            )
            .unwrap();
        assert_eq!(all_open.len(), 1);
        let group = &all_open[0];
        assert_eq!(group.association_task_id.as_deref(), Some(chore_id.as_str()));

        let members = db.list_attentions_for_group(&group.id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].proposed_name.as_deref(), Some("Add retries"));
        assert_eq!(members[0].proposed_effort.as_deref(), Some("small"));
        assert_eq!(members[0].confidence_source, "structured");
        assert_eq!(
            members[0].source_proposal_id.as_deref(),
            Some(outcome.proposal.id.as_str())
        );
        assert_eq!(members[0].answer_state, "open");
    }

    fn chore_product_id(db: &WorkDb, chore_id: &str) -> String {
        match db.get_work_item(chore_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.product_id,
            other => panic!("expected a task/chore work item, got {other:?}"),
        }
    }

    /// A second `followup_task` submission for the same originating task
    /// joins the same group as a second member — the group reconciliation
    /// path (`resolve_or_create_group`) is shared with the structured-output
    /// follow-ups artifact path, so both land in one card.
    #[test]
    fn a_second_followup_task_for_the_same_origin_joins_the_same_group() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"First","proposed_description":"d","rationale":"r"}"#,
            "key-1",
        )
        .unwrap();
        submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::FollowupTask,
            r#"{"proposed_name":"Second","proposed_description":"d","rationale":"r"}"#,
            "key-2",
        )
        .unwrap();

        let groups = db
            .list_attention_groups(
                &chore_product_id(&db, &chore_id),
                None,
                Some(&chore_id),
                Some("followup"),
                None,
            )
            .unwrap();
        assert_eq!(groups.len(), 1, "both submissions must reconcile into one group");
        let members = db.list_attentions_for_group(&groups[0].id).unwrap();
        assert_eq!(members.len(), 2);
    }

    // ---- task 6: automation_outcome (auto-apply with provenance check) ----

    fn automation_triage_execution(db: &WorkDb, product_id: &str) -> (boss_protocol::Automation, String) {
        let automation = seed_daily_automation(db, product_id);
        let execution = db
            .create_automation_triage_execution(&automation.id, TEST_REPO_REMOTE_URL)
            .unwrap();
        (automation, execution.id)
    }

    /// `produced_task` applies when the named task exists and carries this
    /// automation's provenance — the same check
    /// `finalize_automation_triage`'s legacy marker path performs today
    /// (`completion.rs:2414`).
    #[test]
    fn automation_outcome_produced_task_applies_when_provenance_matches() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let (automation, execution_id) = automation_triage_execution(&db, &product.id);
        let task = db
            .create_automation_task(&automation.id, "Fix it", None, &[], &[])
            .unwrap();

        let outcome = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            &format!(r#"{{"outcome":"produced_task","task_id":"{}"}}"#, task.id),
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(task.id.as_str()));
        assert_eq!(
            outcome.proposal.decided_by,
            Some(boss_protocol::ProposalDecider::Policy)
        );
    }

    /// `skip` carries no task to check and always applies, with no
    /// `applied_ref` (there is nothing produced to point at).
    #[test]
    fn automation_outcome_skip_always_applies_with_no_applied_ref() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let (automation, execution_id) = automation_triage_execution(&db, &product.id);

        let outcome = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            r#"{"outcome":"skip","reason":"repo is clean"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(outcome.proposal.applied_ref, None);
    }

    /// A `produced_task` naming a task that does not exist is rejected with
    /// a readable reason, not an engine error.
    #[test]
    fn automation_outcome_produced_task_rejects_a_nonexistent_task() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let (automation, execution_id) = automation_triage_execution(&db, &product.id);

        let outcome = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            r#"{"outcome":"produced_task","task_id":"task_does_not_exist"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        assert_eq!(
            outcome.proposal.decided_by,
            Some(boss_protocol::ProposalDecider::Policy)
        );
        let reason = outcome.proposal.decision_reason.expect("rejection must carry a reason");
        assert!(reason.contains("task_does_not_exist"), "{reason}");
    }

    /// A `produced_task` naming a real task with the *wrong* provenance
    /// (some other automation's task, or a manually-created one) is rejected
    /// — a triage run cannot claim credit for work it did not produce.
    #[test]
    fn automation_outcome_produced_task_rejects_a_provenance_mismatch() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let (automation, execution_id) = automation_triage_execution(&db, &product.id);
        let unrelated = create_test_chore(&db, product.id, "Unrelated chore");

        let outcome = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            &format!(r#"{{"outcome":"produced_task","task_id":"{}"}}"#, unrelated.id),
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        let reason = outcome.proposal.decision_reason.expect("rejection must carry a reason");
        assert!(reason.contains("source_automation_id"), "{reason}");
    }

    /// A second `automation_outcome` submission for the same execution
    /// supersedes the first — the worker revised its decision, so only the
    /// latest outcome stands as operative.
    #[test]
    fn a_second_automation_outcome_supersedes_the_first() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let (automation, execution_id) = automation_triage_execution(&db, &product.id);

        let first = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            r#"{"outcome":"skip","reason":"nothing yet"}"#,
            "key-1",
        )
        .unwrap();
        assert_eq!(first.proposal.state, ProposalState::Applied);

        let task = db
            .create_automation_task(&automation.id, "Fix it", None, &[], &[])
            .unwrap();
        let second = submit(
            &db,
            &execution_id,
            &automation.id,
            ProposalKind::AutomationOutcome,
            &format!(r#"{{"outcome":"produced_task","task_id":"{}"}}"#, task.id),
            "key-2",
        )
        .unwrap();
        assert_eq!(second.proposal.state, ProposalState::Applied);

        let all = db
            .list_worker_proposals_for_work_item(&automation.id, None, None)
            .unwrap();
        let refetched_first = all.iter().find(|p| p.id == first.proposal.id).unwrap();
        assert_eq!(refetched_first.state, ProposalState::Superseded);
        assert_eq!(refetched_first.decided_by, Some(boss_protocol::ProposalDecider::Policy));
        assert!(refetched_first.decided_at.is_some());
        assert!(refetched_first.decision_reason.is_some());

        let refetched_second = all.iter().find(|p| p.id == second.proposal.id).unwrap();
        assert_eq!(refetched_second.state, ProposalState::Applied);
    }

    // ---- task 6: pr_created (auto-apply with verification) ----

    /// A PR URL matching the product's repo applies and binds `pr_url` onto
    /// the task.
    #[test]
    fn pr_created_applies_and_binds_pr_url_to_the_task() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            r#"{"pr_url":"https://github.com/spinyfin/mono/pull/42"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(chore_id.as_str()));

        let pr_url = match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.pr_url,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert_eq!(pr_url.as_deref(), Some("https://github.com/spinyfin/mono/pull/42"));
    }

    /// A PR URL for a different repo than the product's is rejected with a
    /// readable reason, mirroring `pr_url_capture::validate_pr_url`.
    #[test]
    fn pr_created_rejects_a_url_for_a_different_repo() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            r#"{"pr_url":"https://github.com/someoneelse/otherrepo/pull/1"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        assert!(outcome.proposal.decision_reason.is_some());

        let pr_url = match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.pr_url,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert_eq!(pr_url, None, "a rejected proposal must not bind pr_url");
    }

    /// A branch that does not match the execution's expected branch name is
    /// rejected even though the URL/repo are otherwise valid.
    #[test]
    fn pr_created_rejects_a_branch_that_does_not_match_the_execution() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            r#"{"pr_url":"https://github.com/spinyfin/mono/pull/42","branch":"totally-unrelated-branch"}"#,
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        let reason = outcome.proposal.decision_reason.expect("rejection must carry a reason");
        assert!(reason.contains("branch"), "{reason}");
    }

    /// A branch that matches the execution's expected branch name (computed
    /// the same way the legacy `verified_staged_pr_url` path does) applies.
    #[test]
    fn pr_created_applies_when_the_supplied_branch_matches_the_execution() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let execution = db.get_execution(&execution_id).unwrap();
        let expected_branch = boss_engine_storage_values::branch_identity::expected_branch_name(
            &execution_id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        );

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            &format!(r#"{{"pr_url":"https://github.com/spinyfin/mono/pull/42","branch":"{expected_branch}"}}"#),
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
    }

    /// A resumed execution is told to push to its predecessor's branch.
    /// Declaring that branch must apply — the same work-item branch set the
    /// staged-URL completion path accepts.
    #[test]
    fn pr_created_applies_when_the_supplied_branch_is_a_predecessor_execution_branch() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        let predecessor = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&chore_id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Completed)
                    .build(),
            )
            .unwrap();
        let predecessor_branch = boss_engine_storage_values::branch_identity::expected_branch_name(
            &predecessor.id,
            &predecessor.branch_naming,
            predecessor.worker_branch_prefix.as_deref(),
        );

        let outcome = submit(
            &db,
            &execution_id,
            &chore_id,
            ProposalKind::PrCreated,
            &format!(r#"{{"pr_url":"https://github.com/spinyfin/mono/pull/42","branch":"{predecessor_branch}"}}"#),
            "key-1",
        )
        .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
    }

    /// A declaration must not replace an existing binding. Rejecting it keeps
    /// the durable proposal state aligned with the completion reader, which
    /// must never finalize against a URL the applier declined to bind. This
    /// hardening is gated on `pr_created_proposals_seam` (see
    /// `proposal_apply::apply_pr_created`'s doc) — call
    /// `submit_worker_proposal_with_flags` directly with the flag on so this
    /// test actually exercises the hardened branch, rather than the
    /// pre-migration one `submit_worker_proposal` (and every other test
    /// using the `submit` helper) reproduces.
    #[test]
    fn pr_created_does_not_overwrite_an_already_bound_pr_url() {
        let (_dir, db) = open_db();
        let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/1' WHERE id = ?1",
                params![chore_id],
            )
            .unwrap();

        let outcome = db
            .submit_worker_proposal_with_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution_id,
                    work_item_id: &chore_id,
                    kind: ProposalKind::PrCreated,
                    payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/2"}"#,
                    idempotency_key: "key-1",
                },
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Rejected);

        let pr_url = match db.get_work_item(&chore_id).unwrap() {
            boss_protocol::WorkItem::Task(t) | boss_protocol::WorkItem::Chore(t) => t.pr_url,
            other => panic!("expected a task/chore work item, got {other:?}"),
        };
        assert_eq!(pr_url.as_deref(), Some("https://github.com/spinyfin/mono/pull/1"));
    }
}
