mod merge_queue;
mod operator_questions;
mod poll;
pub use merge_queue::QueuedMergeQueueMember;
#[doc(hidden)]
pub use operator_questions::insert_question;
pub use operator_questions::{AnswerFlags, OperatorAnswerOutcome};
pub(crate) use operator_questions::{
    OPERATOR_QUESTION_RECORD_SELECT, QuestionInsertOutcome, authorization_block, choice_block, declined_block,
    file_count_bypass_authorization_block, insert_question_with_liveness, map_question, question_parkable,
    question_restart, withdraw_questions,
};
use poll::{read_pr_observation_columns, retain_known_poll_value, stage_merge_flow_poll_events};
#[doc(hidden)]
mod test_support {
    use super::*;

    #[work_db_boundary::instrument]
    impl WorkDb {
        /// Record that a primary-implementation worker (`chore_implementation`
        /// / `task_implementation`) verified its assigned work is **already
        /// done** — the change is already present on `main`, the working-copy
        /// diff is empty, and there is genuinely nothing to commit, push, or
        /// open a PR for. This is the sanctioned no-op terminal (the
        /// worker's `boss propose done --outcome no-changes-needed` declaration).
        /// In a single transaction:
        ///   - the linked task/chore moves to `done`, unless already terminal.
        ///     A nonterminal PR owner instead stays in `in_review` with a
        ///     contradiction attention; revisions do not own their stamped PR;
        ///   - the execution transitions from `waiting_human` (or `running`)
        ///     to `completed`, the cube workspace lease columns are cleared,
        ///     and `finished_at` is stamped;
        ///   - the most-recent run captures `detail` as its result summary if
        ///     it does not already have one.
        ///
        /// Mirrors [`Self::record_worker_pr_completion`] — including the
        /// dependent-cascade on a real status change and the returned
        /// lease/workspace ids for out-of-band cube release — but preserves any existing
        /// `pr_url` without fabricating a new one.
        ///
        /// Returns `Ok(None)` if the execution has already been finalised
        /// (terminal status), making this safe to call from a hook handler
        /// that may fire repeatedly.
        ///
        /// `attention`, when given, is filed as an execution-scoped attention
        /// item in this SAME transaction as the terminal transition below —
        /// both commit together or neither does. This is what keeps a
        /// human-visible "this was closed and its slot released" record from
        /// ever being written for a completion that didn't actually happen: if
        /// the attention insert fails (e.g. a store-level guard rejects it),
        /// the whole transaction rolls back and the execution is left live,
        /// exactly as if this call had never been made. The caller reads the
        /// filed item back from [`WorkerPrCompletion::filed_attention_item`].
        #[doc(hidden)]
        pub fn record_worker_no_op_completion(
            &self,
            execution_id: &str,
            detail: &str,
            attention: Option<CreateAttentionItemInput>,
        ) -> Result<Option<WorkerPrCompletion>> {
            self.record_worker_no_op_completion_inner(
                execution_id,
                detail,
                attention,
                WorkerNoOpCompletionOpts {
                    declaration_id: None,
                    confirmed_merged_pr: None,
                    completion_source: None,
                    skip_review_outcomes: false,
                    accept_delivered_declaration: false,
                },
            )
        }

        #[doc(hidden)]
        /// Test-only shorthand recording [`WorkerFailureBasis::DeclaredBlocked`];
        /// production callers must name the producing basis.
        pub fn record_worker_failure(
            &self,
            execution_id: &str,
            detail: &str,
        ) -> Result<Option<WorkerFailureCompletion>> {
            self.record_worker_failure_with_basis(execution_id, detail, WorkerFailureBasis::DeclaredBlocked)
        }
    }
}

#[cfg(test)]
pub(crate) use question_restart::restart_after_answer;
pub(crate) use question_restart::restart_after_answer_from;

use super::*;

/// Caller identity for merge-flow reconciliation; suppresses self-triggered poll events.
pub const MERGE_FLOW_EVENT_CALLER: &str = "merge_flow_event";

/// The `blocked_reason` value the incident-002 postmortem tripwire stamps on
/// a cycle root it halts pending explicit operator sign-off (see
/// `WorkerPrCompletionTarget::BlockedDeletionSignoff` below and
/// `conflict_ladder.rs`). Shared with `review_verdict_apply.rs` so the async
/// verdict-apply path recognises and preserves the same hold instead of
/// silently clearing it.
pub const DELETION_SIGNOFF_BLOCKED_REASON: &str = "deletion_signoff";

pub use boss_protocol::WorkerFailureBasis;

/// Park a work item for a worker failure (or, when `question` is set, for an
/// awaiting-operator-answer hold) using the same status-audit writes as
/// runtime `record_worker_failure_or_question`. Spawn-time dialog refusals
/// go through `finish_execution_run` so this write shares that transaction
/// instead of terminalizing the execution first.
pub(crate) fn park_task_for_worker_failure_basis(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    diagnostic: &str,
    basis: WorkerFailureBasis,
    now: &str,
    question: Option<&boss_protocol::OperatorQuestion>,
) -> Result<()> {
    park_task_for_worker_failure_basis_with_reason(tx, work_item_id, diagnostic, basis, now, question, None)
}

fn park_task_for_worker_failure_basis_with_reason(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    diagnostic: &str,
    basis: WorkerFailureBasis,
    now: &str,
    question: Option<&boss_protocol::OperatorQuestion>,
    blocked_reason_override: Option<&str>,
) -> Result<()> {
    let Some(task) = query_task(tx, work_item_id)?.filter(|task| task.deleted_at.is_none()) else {
        return Ok(());
    };
    let linked_detail = if question.is_some() && blocked_reason_override.is_none() {
        crate::question_dedup::linked_blocked_detail_for_item(tx, work_item_id)?
    } else {
        None
    };
    let trimmed = diagnostic.trim();
    let target_blocked_reason = blocked_reason_override.unwrap_or(if question.is_some() {
        "awaiting_operator_answer"
    } else {
        "worker_failed"
    });
    match task.status {
        TaskStatus::Active | TaskStatus::Todo => {
            let detail_text = match (linked_detail.as_deref(), question) {
                (Some(detail), _) => detail,
                (None, Some(q)) => q.text.as_str(),
                (None, None) => trimmed,
            };
            crate::task_status_audit::execute(
                tx,
                basis.as_str(),
                "engine",
                "UPDATE tasks
                 SET status = 'blocked', blocked_reason = ?4, blocked_detail = ?2,
                     autostart = 0, last_status_actor = 'engine', updated_at = ?3,
                     progression_grace_waived_at = CASE WHEN ?5 THEN strftime('%s','now')
                                                        ELSE progression_grace_waived_at END
                 WHERE id = ?1 AND deleted_at IS NULL AND status IN ('active', 'todo')",
                params![
                    work_item_id,
                    detail_text,
                    now,
                    target_blocked_reason,
                    target_blocked_reason == "worker_failed" && basis.waives_progression_grace(),
                ],
            )?;
        }
        TaskStatus::Blocked
            if task.blocked_reason.is_some()
                && (!trimmed.is_empty() || task.blocked_reason.as_deref() == Some("worker_failed")) =>
        {
            let folded = match task.blocked_detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(existing) if trimmed.is_empty() => existing.to_owned(),
                Some(existing) => format!("{existing}\n\n{trimmed}"),
                None => trimmed.to_owned(),
            };
            crate::task_status_audit::execute(
                tx,
                basis.as_str(),
                "engine",
                "UPDATE tasks
                 SET blocked_detail = ?2, updated_at = ?3, blocked_reason = ?4,
                     progression_grace_waived_at = CASE WHEN ?5 THEN strftime('%s','now')
                                                        ELSE progression_grace_waived_at END
                 WHERE id = ?1 AND deleted_at IS NULL AND status = 'blocked' AND blocked_reason IS NOT NULL",
                params![
                    work_item_id,
                    folded,
                    now,
                    task.blocked_reason.as_deref(),
                    question.is_none()
                        && basis.waives_progression_grace()
                        && task.blocked_reason.as_deref() == Some("worker_failed"),
                ],
            )?;
        }
        _ => {}
    }
    Ok(())
}

/// Re-evaluate dependents once a prereq is a dead `blocked: worker_failed`
/// halt. Shared by `finish_execution_run` and `record_worker_failure_or_question`.
pub(crate) fn cascade_dependents_if_worker_failed(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    now: &str,
) -> Result<()> {
    if query_task(tx, work_item_id)?.is_some_and(|task| {
        task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("worker_failed")
    }) {
        cascade_dependents_after_prereq_status_change(pending, tx, work_item_id, "blocked", now)?;
    }
    Ok(())
}

/// A task held in PendingReview with no live pre-merge batch, waiting for
/// weighted admission to retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredReviewAdmissionCandidate {
    pub task_id: String,
    pub product_id: String,
    pub pr_url: String,
    pub repo_remote_url: String,
    pub cycle_root_id: String,
}

/// Optional trailing inputs for a worker PR-completion write, grouped so
/// callers stay under clippy's `too_many_arguments` threshold and can supply
/// the completion delivery source alongside PR metadata.
#[derive(Debug, Default, bon::Builder)]
pub struct WorkerPrCompletionExtras<'a> {
    pub pr_head_after: Option<&'a str>,
    pub result_summary: Option<&'a str>,
    pub review_verdict: Option<ReviewVerdictInput>,
    pub superseded_by_pr: Option<&'a str>,
    pub completion_source: Option<&'a str>,
    /// Accept the delivery ahead of CI. A PR that is already held is
    /// re-accepted without it.
    pub ci_acceptance: Option<crate::CiAcceptance<'a>>,
}

/// Optional trailing inputs for a worker no-op completion write, grouped
/// so the inner write stays under clippy's `too_many_arguments` threshold.
struct WorkerNoOpCompletionOpts<'a> {
    declaration_id: Option<&'a str>,
    confirmed_merged_pr: Option<&'a str>,
    completion_source: Option<&'a str>,
    skip_review_outcomes: bool,
    accept_delivered_declaration: bool,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record that a worker produced a PR for `execution_id`. In a single
    /// transaction:
    ///   - the linked task/chore moves to the column dictated by
    ///     `target` (`in_review` for an open PR, `done` for a PR that
    ///     was already merged at Stop time) and gets `pr_url`
    ///     populated. If the task is already past the target column
    ///     (`done`, `archived`), its status is left alone — the
    ///     `pr_url` update still applies.
    ///   - the execution transitions from `waiting_human` (or `running`)
    ///     to `completed`, the cube workspace lease columns are
    ///     cleared, `finished_at` is stamped,
    ///   - the run summary is updated if a fresh summary is provided
    ///     and the run hasn't already captured one.
    ///
    /// Returns `Ok(None)` if the execution has already been finalised
    /// (terminal status), making this safe to call from a hook handler
    /// that may fire repeatedly.
    ///
    /// `review_verdict`, when `Some`, is inserted into `pr_review_verdicts`
    /// inside the SAME transaction as the writes below — see
    /// [`crate::ReviewVerdictInput`]'s docs. Every non-`pr_review`
    /// caller passes `None`.
    pub fn record_worker_pr_completion(
        &self,
        execution_id: &str,
        pr_url: &str,
        pr_head_after: Option<&str>,
        result_summary: Option<&str>,
        target: WorkerPrCompletionTarget,
        review_verdict: Option<ReviewVerdictInput>,
    ) -> Result<Option<WorkerPrCompletion>> {
        self.record_worker_pr_completion_inner(
            execution_id,
            pr_url,
            target,
            WorkerPrCompletionExtras::builder()
                .maybe_pr_head_after(pr_head_after)
                .maybe_result_summary(result_summary)
                .maybe_review_verdict(review_verdict)
                .build(),
        )
    }

    /// Record a successful non-merged completion for an execution that closed
    /// its bound PR as superseded by `superseded_by_pr`.
    pub fn record_worker_superseded_pr_completion(
        &self,
        execution_id: &str,
        pr_url: &str,
        superseded_by_pr: &str,
        result_summary: Option<&str>,
    ) -> Result<Option<WorkerPrCompletion>> {
        self.record_worker_pr_completion_inner(
            execution_id,
            pr_url,
            WorkerPrCompletionTarget::DoneUnmerged,
            WorkerPrCompletionExtras::builder()
                .maybe_result_summary(result_summary)
                .superseded_by_pr(superseded_by_pr)
                .build(),
        )
    }

    /// Record a worker PR completion with explicit trailing options, including
    /// the `completion_source` written in the same transaction as `completed`.
    pub fn record_worker_pr_completion_with_extras(
        &self,
        execution_id: &str,
        pr_url: &str,
        target: WorkerPrCompletionTarget,
        extras: WorkerPrCompletionExtras<'_>,
    ) -> Result<Option<WorkerPrCompletion>> {
        self.record_worker_pr_completion_inner(execution_id, pr_url, target, extras)
    }

    fn record_worker_pr_completion_inner(
        &self,
        execution_id: &str,
        pr_url: &str,
        target: WorkerPrCompletionTarget,
        extras: WorkerPrCompletionExtras<'_>,
    ) -> Result<Option<WorkerPrCompletion>> {
        let WorkerPrCompletionExtras {
            pr_head_after,
            result_summary,
            review_verdict,
            superseded_by_pr,
            completion_source,
            ci_acceptance,
        } = extras;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            let mut pending = PendingEvents::new();
            if matches!(target, WorkerPrCompletionTarget::Done) {
                merge_evidence::record_and_stage(&mut pending, &tx, &execution.work_item_id, pr_url, &now_string())?;
            }
            if let Some(task) = query_task(&tx, &execution.work_item_id)? {
                ci_repair_outcomes::maybe_record_push_from_completion(&tx, &execution, &task, pr_head_after)?;
            }
            commit_and_publish(tx, pending, &self.event_bus)?;
            return Ok(None);
        }
        if !execution.status.is_live() {
            bail!(
                "execution {execution_id} cannot complete from worker PR signal in status `{}`",
                execution.status
            );
        }

        if !matches!(
            target,
            WorkerPrCompletionTarget::Done | WorkerPrCompletionTarget::DoneUnmerged
        ) {
            super::project_plans::require_complete(&tx, execution_id)?;
        }
        let missing_outcomes = match super::review_outcomes::require_complete(&tx, execution_id) {
            Ok(()) => None,
            Err(err)
                if err.is::<super::ReviewRemediationIncomplete>()
                    && matches!(
                        target,
                        WorkerPrCompletionTarget::Done | WorkerPrCompletionTarget::DoneUnmerged
                    ) =>
            {
                Some(err)
            }
            Err(err) => return Err(err),
        };
        let original_lease_id = execution.cube_lease_id.clone();
        let original_workspace_id = execution.cube_workspace_id.clone();

        let work_item_id = execution.work_item_id.clone();
        let task =
            query_task(&tx, &work_item_id)?.with_context(|| format!("unknown task for execution: {work_item_id}"))?;
        if task.deleted_at.is_some() {
            bail!("cannot complete a deleted task: {work_item_id}");
        }
        // Blank / whitespace `pr_url` is unbound everywhere else in work-db
        // (`IS NULL OR pr_url = ''`). Treat it the same here so a merged PR
        // on this execution's branch can bind rather than looking like a
        // foreign binding.
        let stale_merge = matches!(target, WorkerPrCompletionTarget::Done)
            && task.kind != TaskKind::Revision
            && task
                .pr_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .is_some_and(|bound| !merge_evidence::same_binding(bound, pr_url));

        let now = now_string();
        // An open major deferred-scope owner decision (or any other open
        // worker question holding the item in `awaiting_operator_answer`)
        // keeps the item in `blocked` across PR delivery so the PR binds
        // cleanly without clearing an unresolved pending question.
        let held_by_major_deferred_scope = !stale_merge
            && matches!(
                target,
                WorkerPrCompletionTarget::InReview | WorkerPrCompletionTarget::PendingReview
            )
            && !task.status.is_terminal()
            && (crate::deferred_scope_owner_gate::has_open_question_for_item(&tx, &task.id)?
                || (task.status == TaskStatus::Blocked
                    && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")
                    && crate::gatekeeper::has_open_worker_card(&tx, &task.id)?));
        let ci_acceptance = match ci_acceptance {
            None if matches!(
                target,
                WorkerPrCompletionTarget::PendingReview | WorkerPrCompletionTarget::InReview
            ) =>
            {
                crate::ci_continuation::acceptance_for_held_pr(
                    &tx,
                    pr_url,
                    pr_head_after,
                    matches!(target, WorkerPrCompletionTarget::PendingReview),
                )?
            }
            explicit => explicit,
        };
        let held_by_ci_continuation = !stale_merge && ci_acceptance.is_some();
        // Compute the new status. The chore can only advance — if it
        // is already past the target column (`done` / `archived`), we
        // keep the existing status. `PendingReview` holds the task in
        // its current status so the reviewer pass runs before human Review.
        // A CI-continuation hold similarly leaves the delivering item in its
        // current status until CI passes so comment/cascade side effects do
        // not fire early.
        let new_status = match target {
            _ if stale_merge => task.status.clone(),
            _ if held_by_major_deferred_scope => TaskStatus::Blocked,
            _ if task.status == TaskStatus::Done || task.status == TaskStatus::Archived => task.status.clone(),
            _ if held_by_ci_continuation => task.status.clone(),
            WorkerPrCompletionTarget::InReview if task.status == TaskStatus::InReview => task.status.clone(),
            WorkerPrCompletionTarget::InReview => TaskStatus::InReview,
            WorkerPrCompletionTarget::Done | WorkerPrCompletionTarget::DoneUnmerged => TaskStatus::Done,
            // Hold the task in its current status while the automated reviewer runs.
            WorkerPrCompletionTarget::PendingReview => task.status.clone(),
            // Halt in `blocked` pending operator sign-off.
            WorkerPrCompletionTarget::BlockedDeletionSignoff => TaskStatus::Blocked,
        };
        // Revision tasks do not own a PR — their `pr_url` must stay NULL
        // (the chain root's `pr_url` is the source of truth), *except* for
        // `PendingReview` / `BlockedDeletionSignoff` (or a CI-continuation hold,
        // which may inherit `review_pending` from an earlier delivery) where we
        // must stamp it so the reviewer / hold-release path can find it.
        let pr_url_for_task: Option<&str> = match target {
            WorkerPrCompletionTarget::PendingReview | WorkerPrCompletionTarget::BlockedDeletionSignoff => Some(pr_url),
            _ if held_by_ci_continuation => Some(pr_url),
            _ if task.kind == TaskKind::Revision => task.pr_url.as_deref(),
            _ => Some(pr_url),
        };
        // Deletion-signoff halt stamps `blocked_reason` instead of clearing it;
        // no attempt id (there is no auto-clearing signal — a human moves the
        // task out of `blocked`). A major deferred-scope owner hold preserves
        // `awaiting_operator_answer`. Every other target clears the blocked columns.
        let blocked_reason_for_task: Option<&str> = match target {
            _ if task.status == TaskStatus::Done || task.status == TaskStatus::Archived => None,
            _ if held_by_major_deferred_scope => Some("awaiting_operator_answer"),
            WorkerPrCompletionTarget::BlockedDeletionSignoff => Some(DELETION_SIGNOFF_BLOCKED_REASON),
            _ => None,
        };
        if !stale_merge {
            crate::task_status_audit::execute(
                &tx,
                "record_worker_pr_completion",
                "engine",
                "UPDATE tasks
             SET status             = ?2,
                 pr_url             = ?3,
                 updated_at         = ?4,
                 last_status_actor  = 'engine',
                 blocked_reason     = ?5,
                 blocked_attempt_id = NULL,
                 completed_at       = COALESCE(completed_at, CASE WHEN ?2 IN ('done','archived') THEN ?4 END),
                 revision_delivered_at = CASE WHEN kind = 'revision'
                     THEN COALESCE(revision_delivered_at, ?4) ELSE revision_delivered_at END
             WHERE id = ?1",
                params![
                    task.id,
                    new_status.as_str(),
                    pr_url_for_task,
                    now,
                    blocked_reason_for_task
                ],
            )?;
        }

        // A worker that finds its PR already merged lands here with `Done`;
        // the merge poller never sees these tasks again.
        if matches!(target, WorkerPrCompletionTarget::Done) && !stale_merge {
            merge_evidence::record_in_tx(&tx, &task.id, pr_url, &now)?;
            driver_allocation::sol_selection::record_merge(&tx, &task.id, &now)?;
            family_outcomes::record_merge(&tx, &task.id, &now)?;
        }

        if !stale_merge && let Some(acceptance) = ci_acceptance {
            crate::ci_continuation::accept_in_tx(&tx, &task, execution_id, pr_url, acceptance)?;
        }

        let mut pending = PendingEvents::new();

        // Comment-intent-classification design §"Reconciliation": a
        // revision's claimed comments are addressed the moment its commit
        // is verified on the chain root's PR branch (this is that
        // detection point), not when the chain root's PR eventually merges
        // — the reviewer's re-read of the updated doc happens here, not at
        // merge time. Guarded on `status = 'in_revision'` inside
        // `reconcile_comments_for_task`, so this is a no-op on a re-fire
        // (e.g. `target` already `InReview` and this call just re-affirms
        // it). `flip_in_review_revisions_to_done`'s merge-time reconcile
        // becomes a no-op backstop for rows already resolved here.
        if new_status == TaskStatus::InReview && task.kind == TaskKind::Revision {
            comments::reconcile_comments_for_task(&tx, &task.id, comments::CommentReconcileOutcome::Resolved, &now)?;
        }

        let normalized_completion_source = normalize_optional_text(completion_source.map(str::to_owned));
        tx.execute(
            "UPDATE work_executions
             SET status = 'completed',
                 finished_at = ?2,
                 pr_url = ?3,
                 pr_head_after = ?4,
                 superseded_by_pr = COALESCE(?5, superseded_by_pr),
                 completion_source = COALESCE(?6, completion_source)
             WHERE id = ?1",
            params![
                execution_id,
                now,
                pr_url,
                pr_head_after,
                superseded_by_pr,
                normalized_completion_source.as_deref(),
            ],
        )?;
        if task.kind == TaskKind::Revision {
            crate::conflict_res::copy_revision_produced_commit_onto_ended_attempts(&tx, &task.id, pr_head_after)?;
        }

        // Cascade after the execution is marked `completed`: `gating_prereqs_for`
        // treats an `in_review` revision with a non-terminal execution as a live
        // chain writer, so a cascade run before the execution update would still
        // see this revision as live and leave its dependents in
        // `waiting_dependency`.
        if new_status != task.status {
            cascade_dependents_after_prereq_status_change(&mut pending, &tx, &task.id, new_status.as_str(), &now)?;
        }
        if new_status == TaskStatus::Done && !stale_merge {
            if matches!(target, WorkerPrCompletionTarget::Done)
                && matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem)
            {
                attentions::lifecycle::resolve_design_doc_question_groups_for_merge_in_tx(&tx, &task, &now)?;
            } else if new_status != task.status {
                attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                    &tx,
                    &task.id,
                    attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                    &now,
                )?;
            }
        }

        // Update the most-recent run for this execution: if a summary is
        // provided and the run's existing summary is empty, capture it.
        // Open runs are closed by stage_execution_terminal in this transaction.
        if let Some(summary) = result_summary {
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                tx.execute(
                    "UPDATE work_runs
                     SET result_summary = COALESCE(NULLIF(result_summary, ''), ?2)
                     WHERE execution_id = ?1
                       AND id = (
                           SELECT id FROM work_runs
                           WHERE execution_id = ?1
                           ORDER BY created_at DESC, id DESC
                           LIMIT 1
                       )",
                    params![execution_id, trimmed],
                )?;
            }
        }

        // Written in the same transaction as the writes above: a `pr_review`
        // pass can never reach `completed` without this row committing
        // alongside it, and this row can never exist for a pass that didn't.
        if let Some(verdict) = review_verdict.as_ref() {
            Self::insert_review_verdict_in_tx(&tx, execution_id, &work_item_id, verdict)?;
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                &work_item_id,
                "review_verdict_applied",
                verdict.head_sha.as_deref().or(pr_head_after),
            )?;
        } else if task.kind == TaskKind::Revision
            && task
                .created_via
                .starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX)
        {
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                &work_item_id,
                "review_findings_revision_completed",
                pr_head_after,
            )?;
        }

        ci_repair_outcomes::maybe_record_push_from_completion(&tx, &execution, &task, pr_head_after)?;

        let filed_attention_item = missing_outcomes
            .map(|err| {
                super::workitems::insert_attention_item_row(
                    &tx,
                    &CreateAttentionItemInput {
                        execution_id: Some(execution_id.to_owned()),
                        work_item_id: None,
                        kind: boss_engine_storage_values::attention_kinds::REVIEW_OUTCOMES_NOT_SUBMITTED_ATTENTION_KIND
                            .into(),
                        title: "Review outcomes not submitted".into(),
                        body_markdown: err.to_string(),
                        resolved_at: None,
                        status: None,
                    },
                )
            })
            .transpose()?;

        let updated_execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let updated_task = query_task(&tx, &work_item_id).require("task", &work_item_id)?;
        if !stale_merge {
            crate::left_out_work::raise_leftover_in_tx(&mut pending, &tx, &work_item_id, &now)?;
        }
        stage_execution_terminal(&mut pending, &tx, execution_id, &work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(WorkerPrCompletion {
            execution: updated_execution,
            work_item: task_to_item(updated_task),
            released_lease_id: original_lease_id,
            released_workspace_id: original_workspace_id,
            filed_attention_item,
            binding_mismatch: stale_merge,
        }))
    }

    /// Complete only while this exact proposal remains the applied no-op
    /// declaration. The authorization check and terminal write share one
    /// transaction, so a cleared or superseded declaration cannot close a run.
    pub fn record_declared_worker_no_op_completion(
        &self,
        execution_id: &str,
        declaration_id: &str,
        confirmed_merged_pr: Option<&str>,
        detail: &str,
        attention: Option<CreateAttentionItemInput>,
    ) -> Result<Option<WorkerPrCompletion>> {
        self.record_worker_no_op_completion_inner(
            execution_id,
            detail,
            attention,
            WorkerNoOpCompletionOpts {
                declaration_id: Some(declaration_id),
                confirmed_merged_pr,
                completion_source: Some(boss_protocol::execution_completion_source::PROPOSAL),
                skip_review_outcomes: false,
                accept_delivered_declaration: false,
            },
        )
    }

    /// Close a description-only post-merge follow-up after origin-PR text
    /// was independently verified. Accepts either `no_changes_needed` or
    /// `delivered` (no new PR). Review-outcome submission is skipped: those
    /// findings have no remediation commit SHA to publish.
    pub fn record_verified_pr_metadata_followup_completion(
        &self,
        execution_id: &str,
        declaration_id: &str,
        detail: &str,
    ) -> Result<Option<WorkerPrCompletion>> {
        self.record_worker_no_op_completion_inner(
            execution_id,
            detail,
            None,
            WorkerNoOpCompletionOpts {
                declaration_id: Some(declaration_id),
                confirmed_merged_pr: None,
                completion_source: Some(boss_protocol::execution_completion_source::PROPOSAL),
                skip_review_outcomes: true,
                accept_delivered_declaration: true,
            },
        )
    }

    fn record_worker_no_op_completion_inner(
        &self,
        execution_id: &str,
        detail: &str,
        attention: Option<CreateAttentionItemInput>,
        opts: WorkerNoOpCompletionOpts<'_>,
    ) -> Result<Option<WorkerPrCompletion>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(declaration_id) = opts.declaration_id {
            let authorized: bool = if opts.accept_delivered_declaration {
                tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM worker_proposals p JOIN work_executions e ON e.id = p.execution_id
                        WHERE p.id = ?1 AND e.id = ?2 AND p.kind = 'run_done' AND p.state = 'applied'
                          AND e.run_done_outcome IN ('no_changes_needed', 'delivered')
                    )",
                    params![declaration_id, execution_id],
                    |row| row.get(0),
                )?
            } else {
                tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM worker_proposals p JOIN work_executions e ON e.id = p.execution_id
                        WHERE p.id = ?1 AND e.id = ?2 AND p.kind = 'run_done' AND p.state = 'applied'
                          AND e.run_done_outcome = 'no_changes_needed'
                    )",
                    params![declaration_id, execution_id],
                    |row| row.get(0),
                )?
            };
            if !authorized {
                return Ok(None);
            }
        }
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }
        if opts.confirmed_merged_pr.is_none() {
            super::project_plans::require_complete(&tx, execution_id)?;
        }
        if opts.skip_review_outcomes {
            super::review_outcomes::record_description_only_resolutions(&tx, execution_id)?;
        } else {
            super::review_outcomes::require_complete(&tx, execution_id)?;
        }
        if !execution.status.is_live() {
            bail!(
                "execution {execution_id} cannot complete from worker no-op signal in status `{}`",
                execution.status
            );
        }

        let original_lease_id = execution.cube_lease_id.clone();
        let original_workspace_id = execution.cube_workspace_id.clone();

        let work_item_id = execution.work_item_id.clone();
        let task =
            query_task(&tx, &work_item_id)?.with_context(|| format!("unknown task for execution: {work_item_id}"))?;
        if task.deleted_at.is_some() {
            bail!("cannot complete a deleted task: {work_item_id}");
        }

        let now = now_string();
        // A no-op completion closes the task as done. If it is already
        // terminal (done / archived), leave the status alone.
        // `pr_url` is left untouched — a no-op produced none, and the
        // worker correctly refused to fabricate one.
        // Finishing a run without new changes is not evidence that its
        // existing PR merged. Keep the owner visible and report the
        // contradiction in the same transaction as the run's completion.
        let contradiction = task
            .pr_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .filter(|_| task.kind != TaskKind::Revision && !task.status.is_terminal());
        let attention = if let Some(pr_url) = contradiction {
            Some(CreateAttentionItemInput {
                kind: boss_engine_storage_values::attention_kinds::COMPLETION_WITH_BOUND_PR_ATTENTION_KIND.into(),
                title: "Completion refused: work still has a bound PR".into(),
                body_markdown: format!(
                    "The worker declared no changes needed, but this work item owns {pr_url}. \
                     This completion has no merge evidence. The run has ended, but the work item \
                     remains in review. Inspect the PR before closing the work item."
                ),
                ..Default::default()
            })
        } else if task.kind == TaskKind::Revision && task.created_via.starts_with(CREATED_VIA_GUIDE_COMMENT_PREFIX) {
            super::guide_feedback::no_op_attention_on(&tx, &task.id)?
        } else {
            attention
        };
        let new_status = if task.status.is_terminal() {
            task.status.clone()
        } else if contradiction.is_some() {
            TaskStatus::InReview
        } else {
            TaskStatus::Done
        };
        crate::task_status_audit::execute(
            &tx,
            "record_worker_no_op_completion_inner",
            "engine",
            "UPDATE tasks
             SET status             = ?2,
                 updated_at         = ?3,
                 last_status_actor  = 'engine',
                 blocked_reason     = NULL,
                 blocked_attempt_id = NULL,
                 completed_at       = COALESCE(completed_at, CASE WHEN ?2 IN ('done','archived') THEN ?3 END)
             WHERE id = ?1",
            params![task.id, new_status.as_str(), now],
        )?;

        let mut pending = PendingEvents::new();
        if let Some(pr_url) = opts.confirmed_merged_pr {
            merge_evidence::record_and_stage(&mut pending, &tx, &task.id, pr_url, &now)?;
        }
        if new_status != task.status && new_status == TaskStatus::Done {
            if opts.confirmed_merged_pr.is_some() && matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem)
            {
                attentions::lifecycle::resolve_design_doc_question_groups_for_merge_in_tx(&tx, &task, &now)?;
            } else {
                attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                    &tx,
                    &task.id,
                    attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                    &now,
                )?;
            }
        }

        // Mirror `record_worker_pr_completion`: a revision's claimed comments
        // must reconcile when the run ends with no new commit. Guide comments
        // resolve only when a disposition was recorded (the guide-aware
        // predicate); document comments still resolve on completion. Without
        // this, a no-code guide batch stays `in_revision` until the parent PR
        // merges — or reopens if the PR closes unmerged.
        if task.kind == TaskKind::Revision {
            comments::reconcile_comments_for_task(&tx, &task.id, comments::CommentReconcileOutcome::Resolved, &now)?;
        }

        let normalized_completion_source = normalize_optional_text(opts.completion_source.map(str::to_owned));
        tx.execute(
            "UPDATE work_executions
             SET status = 'completed',
                 finished_at = ?2,
                 completion_source = COALESCE(?3, completion_source)
             WHERE id = ?1",
            params![execution_id, now, normalized_completion_source.as_deref()],
        )?;

        if new_status != task.status {
            cascade_dependents_after_prereq_status_change(&mut pending, &tx, &task.id, new_status.as_str(), &now)?;
        }

        // Capture the no-op explanation as the run summary if the run
        // hasn't already recorded one.
        let detail = if contradiction.is_some() {
            "No-op completion refused: the work item has a bound PR without merge evidence; retained in review with attention."
        } else {
            detail
        };
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            tx.execute(
                "UPDATE work_runs
                 SET result_summary = COALESCE(NULLIF(result_summary, ''), ?2)
                 WHERE execution_id = ?1
                   AND id = (
                       SELECT id FROM work_runs
                       WHERE execution_id = ?1
                       ORDER BY created_at DESC, id DESC
                       LIMIT 1
                   )",
                params![execution_id, trimmed],
            )?;
        }

        let filed_attention_item = attention
            .map(|input| {
                super::workitems::insert_attention_item_row(
                    &tx,
                    &CreateAttentionItemInput {
                        execution_id: Some(execution_id.to_owned()),
                        work_item_id: None,
                        ..input
                    },
                )
            })
            .transpose()?;

        let updated_execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let updated_task = query_task(&tx, &work_item_id).require("task", &work_item_id)?;
        if task.kind == TaskKind::Revision
            && task
                .created_via
                .starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX)
        {
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                &work_item_id,
                "review_findings_revision_completed",
                None,
            )?;
        }
        crate::left_out_work::raise_leftover_in_tx(&mut pending, &tx, &work_item_id, &now)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(WorkerPrCompletion {
            execution: updated_execution,
            work_item: task_to_item(updated_task),
            released_lease_id: original_lease_id,
            released_workspace_id: original_workspace_id,
            filed_attention_item,
            binding_mismatch: false,
        }))
    }

    /// Fail an unsuccessful worker and, when the linked task is still in a
    /// status this path owns (`active` / `todo`), move it out of automatic
    /// dispatch in the same transaction, before publishing ExecutionTerminal.
    /// Helper executions (`ci_remediation`, `conflict_resolution`,
    /// `revision_implementation`) share the parent task's `work_item_id`; a
    /// parent already in `in_review` or a domain-owned blocked reason
    /// (`ci_failure`, `merge_conflict`, …) is left in that recovery state so
    /// the merge poller and CI/conflict sweeps still see it. The failure
    /// diagnostic is folded into `blocked_detail` when a blocked reason
    /// already exists. Resources are released even for a deleted task. A
    /// repeated call is a no-op. Explicit retries retain workspace recovery.
    pub fn record_worker_failure_with_basis(
        &self,
        execution_id: &str,
        detail: &str,
        basis: WorkerFailureBasis,
    ) -> Result<Option<WorkerFailureCompletion>> {
        self.record_worker_failure_or_question(execution_id, detail, None, basis, false)
    }

    /// Variant of [`Self::record_worker_failure_with_basis`] for bare
    /// `declared_blocked` exits when `background_coordinator` is enabled:
    /// routes a parkable task into `blocked: awaiting_gatekeeper` with a
    /// queued `declared_blocked` gatekeeper event (falling back to
    /// `worker_failed` immediately when storm- or loop-capped).
    pub fn record_worker_failure_with_gatekeeper(
        &self,
        execution_id: &str,
        detail: &str,
        basis: WorkerFailureBasis,
        route_bare_blocked_to_gatekeeper: bool,
    ) -> Result<Option<WorkerFailureCompletion>> {
        self.record_worker_failure_or_question(execution_id, detail, None, basis, route_bare_blocked_to_gatekeeper)
    }

    pub fn record_worker_awaiting_operator_answer(
        &self,
        execution_id: &str,
        detail: &str,
        question: &boss_protocol::OperatorQuestion,
    ) -> Result<Option<WorkerFailureCompletion>> {
        self.record_worker_failure_or_question(
            execution_id,
            detail,
            Some(question),
            WorkerFailureBasis::DeclaredBlocked,
            false,
        )
    }

    fn record_worker_failure_or_question(
        &self,
        execution_id: &str,
        detail: &str,
        question: Option<&boss_protocol::OperatorQuestion>,
        basis: WorkerFailureBasis,
        route_bare_blocked_to_gatekeeper: bool,
    ) -> Result<Option<WorkerFailureCompletion>> {
        let mut conn = self.connect()?;
        let mut tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }
        if !execution.status.is_live() {
            bail!(
                "execution {execution_id} cannot fail from status `{}`",
                execution.status
            );
        }

        // Capture the caller-supplied question before merging any engine-raised
        // finding-confirmation decision so crashed/bare-blocked runs never look
        // like a worker-submitted owner question.
        let worker_question = question;
        let raised_confirmation_question = if worker_question.is_none() {
            super::finding_confirmation::raise_engine_decision_in_tx(
                &tx,
                execution_id,
                "engine:finding_confirmation",
                None,
            )?
        } else {
            None
        };
        let question = worker_question.or(raised_confirmation_question.as_ref());

        let deliberately_blocked: bool = tx.query_row(
            "SELECT COALESCE(run_done_outcome = 'blocked', 0) FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        let held_by_signal = basis == WorkerFailureBasis::DeclaredBlocked
            && crate::blocked_handling::honored(&tx)?
            && crate::blocked_handling::holds_worker_signal(&tx, execution_id)?;
        if deliberately_blocked || held_by_signal || raised_confirmation_question.is_some() {
            exec_tail::preserve_execution_workspace_preference(&tx, execution_id)?;
        }

        let original_lease_id = execution.cube_lease_id.clone();
        let original_workspace_id = execution.cube_workspace_id.clone();

        let work_item_id = execution.work_item_id.clone();

        let now = now_string();
        let mut diagnostic = detail.trim().to_owned();
        // Include the declaration and companion blocker in the readable failure.
        let mut stmt = tx.prepare(
            "SELECT payload_json FROM worker_proposals
             WHERE execution_id = ?1 AND kind IN ('run_done', 'blocked') AND state = 'applied'
             ORDER BY created_at, id",
        )?;
        for payload in stmt.query_map([execution_id], |row| row.get::<_, String>(0))? {
            let payload: serde_json::Value = serde_json::from_str(&payload?)?;
            for field in ["summary", "reason"] {
                if let Some(text) = payload.get(field).and_then(|value| value.as_str()) {
                    diagnostic.push_str("\n\n");
                    diagnostic.push_str(text);
                }
            }
        }
        drop(stmt);
        if held_by_signal && let Some(note) = crate::blocked_handling::unanswered_escalation_note(&tx, execution_id)? {
            diagnostic.push_str("\n\n");
            diagnostic.push_str(&note);
        }
        if let Some(question) = question {
            diagnostic.push_str(&format!("\n\n{}\n\n{}", question.text, question.explanation));
        }
        let trimmed = diagnostic.trim();
        let failure_error = if trimmed.is_empty() {
            format!("worker failed ({})", basis.as_str())
        } else {
            trimmed.to_owned()
        };
        // Terminal-failure takeover applies only to rows this path owns
        // (`active` / `todo`). Helper executions share the parent
        // `work_item_id`; stomping `in_review` or a domain-owned
        // `blocked_reason` drops the parent out of the merge poller and
        // CI/conflict recovery sweeps. Those rows keep status/reason/pr_url;
        // the diagnostic is folded into `blocked_detail` when a reason
        // already exists (blocked_detail cannot outlive blocked_reason).
        // Kind-agnostic: a chore or followup parks on a question exactly like
        // a task does. The question card is what makes the decision answerable,
        // so folding the question into a `worker_failed` detail would leave
        // the row looking failed when it is waiting on a human.
        let mut pending = PendingEvents::new();
        let auto_split = question.filter(|q| q.answer_type.over_limit_split().is_some());
        // An edge may have answered the declaration before this completion
        // terminalized the asking run. Do not create a fallback or park again.
        let edge_answer = tx.query_row(
            &format!("{} WHERE execution_id = ?1 AND status = 'answered' AND answered_by = 'dependency_edge' ORDER BY answered_at DESC LIMIT 1", crate::mappers::OPERATOR_QUESTION_RECORD_SELECT),
            [execution_id],
            crate::mappers::map_question,
        ).optional()?;
        // A run that ends because its worker asked the owner a question did not
        // crash: record a structured cause so failure streaks, restart limits,
        // Sol escalation and progression strikes treat it as an intentional
        // outcome, and show that it is waiting rather than failed.
        // - Only caller-supplied worker questions qualify (not engine-raised
        //   finding-confirmation questions on crashed or bare-blocked runs).
        // - Auto-applied over-limit splits keep their own churn exemption, which
        //   re-counts the run when the prerequisite is dropped unfinished. A
        //   split question that failed to auto-apply falls through to the owner
        //   and therefore DOES get the cause and waiting text.
        // - Gated by the `owner_question_neutral_run` kill switch.
        let owner_question_neutral = crate::post_start_streak::owner_question_neutral_run_enabled(&tx)?;
        let mut awaiting_answer_text = (owner_question_neutral && edge_answer.is_none())
            .then_some(worker_question)
            .flatten()
            .map(|question| format!("Waiting for an answer: {}", question.text.trim()));
        // Write `terminal_cause` in the same UPDATE as `status = 'failed'` so
        // triggers (including `sol_failure_execution`) immediately see the
        // structured cause.
        if let Some(text) = &awaiting_answer_text {
            tx.execute(
                "UPDATE work_executions
                 SET status = 'failed',
                     finished_at = COALESCE(finished_at, ?2),
                     terminal_cause = ?3,
                     last_error = ?4
                 WHERE id = ?1",
                params![
                    execution_id,
                    now,
                    boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER,
                    text
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE work_executions
                 SET status = 'failed',
                     finished_at = COALESCE(finished_at, ?2),
                     last_error = COALESCE(NULLIF(TRIM(last_error), ''), ?3)
                 WHERE id = ?1",
                params![execution_id, now, failure_error],
            )?;
        }
        // Finish the asking run before linking a dependency: parking a live
        // run would cancel it and could queue an unintended continuation.
        let auto_applied = if let (Some(question), Some(task)) = (
            auto_split,
            query_task(&tx, &work_item_id)?.filter(|task| task.deleted_at.is_none()),
        ) {
            super::prerequisite_question::try_auto_apply_over_limit_split(
                &mut pending,
                &mut tx,
                &task,
                execution_id,
                question,
                &now,
            )?
            .is_some()
        } else {
            false
        };
        if auto_applied {
            // Accepted splits have their own revocable churn exemption. Updating
            // the cause also refreshes Sol accounting and the failure streak.
            tx.execute(
                "UPDATE work_executions SET terminal_cause = NULL, last_error = ?2 WHERE id = ?1",
                params![execution_id, failure_error],
            )?;
            awaiting_answer_text = None;
        }
        let failure_error = awaiting_answer_text.unwrap_or(failure_error);
        if let Some(record) = &edge_answer {
            tx.execute(
                "UPDATE work_executions
                 SET status = 'completed',
                     last_error = NULL,
                     completion_source = COALESCE(?2, completion_source)
                 WHERE id = ?1",
                params![
                    execution_id,
                    boss_protocol::execution_completion_source::DEPENDENCY_EDGE
                ],
            )?;
            crate::task_status_audit::execute(
                &tx,
                "edge_answer_completion",
                "engine",
                "UPDATE tasks SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL, autostart = 1, last_status_actor = 'engine', updated_at = ?2 WHERE id = ?1 AND status = 'active'",
                params![work_item_id, now],
            )?;
            maybe_engine_block_dependent(&mut pending, &tx, &work_item_id, &now)?;
            crate::prerequisite_edge_resolution::queue_after_edge(&tx, &work_item_id, &record.question)?;
            crate::prerequisite_question::stamp_answered_waiting(&tx, &work_item_id)?;
        }
        let mut attentions = Vec::new();
        let mut preserved_attentions = Vec::new();
        let incomplete_decision = !auto_applied
            && edge_answer.is_none()
            && question.is_none()
            && matches!(basis, WorkerFailureBasis::DeclaredBlocked)
            && crate::declared_incomplete::raise_in_tx(
                &tx,
                execution_id,
                route_bare_blocked_to_gatekeeper,
                Some(trimmed),
                &mut crate::gatekeeper::GatekeeperTxSinks {
                    pending: &mut pending,
                    preserved_attentions: &mut preserved_attentions,
                },
            )?
            .is_some();
        if !auto_applied && edge_answer.is_none() && !incomplete_decision {
            if let Some(question) = auto_split {
                let proposal_id: String = tx.query_row(
                    "SELECT id FROM worker_proposals WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied' ORDER BY created_at DESC, id DESC LIMIT 1",
                    [execution_id],
                    |row| row.get(0),
                )?;
                insert_question_with_liveness(
                    &tx,
                    execution_id,
                    &proposal_id,
                    question,
                    None,
                    None,
                    &mut preserved_attentions,
                )?;
            }
            if let (Some(question), None) = (question, auto_split) {
                crate::run_report_limit::open_question_at_limit_in_tx(
                    &tx,
                    execution_id,
                    question,
                    &mut preserved_attentions,
                )?;
            }
            let pending_gatekeeper = crate::gatekeeper::execution_has_pending_gatekeeper_question(&tx, execution_id)?;
            let preserved_unparkable =
                crate::gatekeeper::execution_has_preserved_unparkable_question(&tx, execution_id)?;
            let fallback_question = if let Some(question) = question {
                let has_open_or_pending_question = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper'))
                         OR EXISTS(SELECT 1 FROM operator_question_links WHERE execution_id = ?1 AND status = 'open')",
                    [execution_id],
                    |row| row.get::<_, bool>(0),
                )?;
                (!has_open_or_pending_question && !preserved_unparkable).then_some(question)
            } else {
                None
            };
            if let (Some(task), Some(question)) = (
                query_task(&tx, &work_item_id)?.filter(|task| task.deleted_at.is_none()),
                fallback_question,
            ) {
                attentions.push(super::attentions::worker_questions::create_in_tx(
                    &tx,
                    &task,
                    execution_id,
                    question,
                )?);
            } else if raised_confirmation_question.is_none() {
                let mut blocked_reason_override = if pending_gatekeeper {
                    Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
                } else {
                    None
                };
                if question.is_none()
                    && route_bare_blocked_to_gatekeeper
                    && query_task(&tx, &work_item_id)?.is_some_and(|task| {
                        task.deleted_at.is_none() && matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
                    })
                    && matches!(
                        crate::gatekeeper::ingress_declared_blocked_in_tx(
                            &tx,
                            execution_id,
                            &work_item_id,
                            trimmed,
                            &mut crate::gatekeeper::GatekeeperTxSinks {
                                pending: &mut pending,
                                preserved_attentions: &mut preserved_attentions,
                            },
                        )?,
                        crate::gatekeeper::GatekeeperIngressOutcome::Queued { .. }
                    )
                {
                    blocked_reason_override = Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER);
                }
                park_task_for_worker_failure_basis_with_reason(
                    &tx,
                    &work_item_id,
                    trimmed,
                    basis,
                    &now,
                    question,
                    blocked_reason_override,
                )?;
            }
            attentions.append(&mut preserved_attentions);

            if question.is_some()
                && !preserved_unparkable
                && !query_task(&tx, &work_item_id)?.is_some_and(|task| {
                    task.deleted_at.is_none()
                        && matches!(
                            task.blocked_reason.as_deref(),
                            Some("awaiting_operator_answer" | boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
                        )
                })
            {
                super::pr_flow::withdraw_questions(&tx, &work_item_id, "task_not_parkable")?;
            }
        }

        attentions.extend(preserved_attentions);
        // Last, so everything above still saw the signals as open.
        if held_by_signal {
            crate::blocked_handling::close_worker_signals(&tx, execution_id, &now)?;
        }

        // Close out any open runs and preserve the attributable failure on the latest run row.
        let run_terminal_status = if edge_answer.is_some() { "completed" } else { "failed" };
        tx.execute(
            "UPDATE work_runs
             SET status = ?4,
                 error_text = CASE WHEN ?4 = 'failed' THEN COALESCE(NULLIF(TRIM(error_text), ''), ?2) ELSE NULL END,
                 result_summary = COALESCE(NULLIF(TRIM(result_summary), ''), ?2),
                 finished_at = COALESCE(finished_at, ?3)
             WHERE execution_id = ?1
               AND finished_at IS NULL",
            params![execution_id, failure_error, now, run_terminal_status],
        )?;
        tx.execute(
            "UPDATE work_runs
             SET status = ?4,
                 error_text = CASE WHEN ?4 = 'failed' THEN ?2 ELSE NULL END,
                 result_summary = ?2,
                 finished_at = COALESCE(finished_at, ?3)
             WHERE execution_id = ?1
               AND id = (
                   SELECT id FROM work_runs
                   WHERE execution_id = ?1
                   ORDER BY created_at DESC, id DESC
                   LIMIT 1
               )",
            params![execution_id, failure_error, now, run_terminal_status],
        )?;

        let task = query_task(&tx, &work_item_id)?;
        let updated_execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &work_item_id)?;
        // A same-chain later revision may already be `blocked: dependency`
        // on this row. Once the writer is a dead halt with no live
        // execution, `gating_prereqs_for` no longer treats it as a gate;
        // re-evaluate dependents in this transaction so they do not wait
        // for the dep-unblock sweep.
        cascade_dependents_if_worker_failed(&mut pending, &tx, &work_item_id, &now)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(WorkerFailureCompletion {
            attentions,
            execution: updated_execution,
            work_item: task.map(task_to_item),
            released_lease_id: original_lease_id,
            released_workspace_id: original_workspace_id,
        }))
    }

    /// Chores and project_tasks currently in `in_review` whose
    /// `pr_url` is set. The merge poller iterates this list, asks
    /// GitHub whether each PR is merged, and calls
    /// [`Self::mark_chore_pr_merged`] for the ones that are. Both
    /// kinds share the `pr_url` / `status='in_review'` shape, so the
    /// poller treats them identically; `kind = 'task'` is excluded
    /// deliberately because non-project tasks don't share the
    /// PR-on-merge lifecycle yet.
    pub fn list_chores_pending_merge_check(&self) -> Result<Vec<PendingMergeCheck>> {
        self.query_pending_merge_checks("t.status = 'in_review'")
    }

    /// [`Self::list_chores_pending_merge_check`] minus the parked rows: the
    /// `in_review` PRs for which upkeep may run.
    ///
    /// The merge poller's own sweep must keep listing a parked `in_review` row
    /// because it records terminal facts (the PR merged, the PR closed) that
    /// are not upkeep. A producer that only ever *acts* on an open PR — the
    /// stacked-PR structuring pass —
    /// has no such duty, so it lists through here and never nominates a parked
    /// row.
    pub fn list_chores_pending_upkeep_check(&self) -> Result<Vec<PendingMergeCheck>> {
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        self.query_pending_merge_checks(&format!("t.status = 'in_review' AND {upkeep}"))
    }

    /// Executions whose bound chore is still `active` with no `pr_url`,
    /// or whose publication was bound during this first run (no pre-run PR head),
    /// or whose own applied PR declaration still needs completion handling.
    /// Both live execution statuses are included; the completion handler
    /// checks driver activity before asking an idle worker to declare done.
    /// A recorded `workspace_path` is required for PR detection.
    ///
    /// This is the fallback set for the merge poller's PR-open recheck:
    /// the on-Stop hook is the primary detection path but it can miss
    /// (transient `gh api` failure, GitHub's
    /// `commits/{sha}/pulls` index lagging a fresh `gh pr create`, or
    /// a Stop event that never reached the engine). Without this list
    /// the chore is stuck in `active` forever because the merge poller's
    /// other query (`list_chores_pending_merge_check`) only sees rows
    /// already in `in_review`.
    ///
    /// `CHORE_LIKE_KINDS_SQL` matches the same kinds the in-review poller
    /// watches; `task` is excluded for the same reason (non-project tasks
    /// don't share the PR lifecycle). `revision` is also included because
    /// its on-Stop hook stamps the parent pr_url, not its own.
    ///
    /// The status filter is both live statuses, not `waiting_human` alone: a
    /// working worker stores `running`, and this sweep — the recovery path
    /// for a *missed* PR-open — must match it, not just a genuinely-parked
    /// one. `pr_review` is excluded explicitly for the same reason the
    /// Stop-path gate excludes it: a reviewer never opens a PR of its own.
    /// Mirrors `boss_engine::completion::worker_owns_turn_loop`, which is the
    /// gate the candidates then have to pass anyway.
    pub fn list_executions_pending_pr_detection(&self) -> Result<Vec<String>> {
        self.query_vec(
            &format!(
                "SELECT we.id
             FROM work_executions we
             JOIN tasks t ON t.id = we.work_item_id
             WHERE we.status IN ('running', 'waiting_human')
               AND we.kind != 'pr_review'
               AND we.workspace_path IS NOT NULL
               AND we.workspace_path != ''
               AND t.deleted_at IS NULL
               AND t.kind IN ({CHORE_LIKE_KINDS_SQL}, 'revision')
               AND t.status = 'active'
               AND (t.pr_url IS NULL OR t.pr_url = ''
                   OR we.pr_head_before IS NULL OR we.pr_head_before = '' OR EXISTS (
                   SELECT 1 FROM worker_proposals p
                   WHERE p.execution_id = we.id AND p.kind = 'pr_created' AND p.state = 'applied'
               ))
             ORDER BY we.created_at ASC",
            ),
            [],
            |row| row.get::<_, String>(0),
        )
    }

    /// Return recently-terminal executions whose task is still `active`
    /// with no `pr_url`. These are candidates for the merge poller's
    /// late-PR-detection sweep (Bug B): when a double-spawn race causes
    /// exec_A to be abandoned before the real worker pushes its PR, the
    /// on-Stop hook returns `AlreadyTerminal` and the normal
    /// `list_executions_pending_pr_detection` query (which only watches
    /// `waiting_human`) never picks the chore back up. This query fills
    /// that gap by watching terminal executions that finished within the
    /// last `lookback_secs` seconds.
    ///
    /// Only executions with `workspace_path` set are returned — the
    /// absence of a workspace_path means the execution never reached the
    /// pane-spawn stage and therefore never pushed a branch the detector
    /// could find. Status `'cancelled'` and `'orphaned'` are excluded
    /// because those arise from human or engine actions that pre-date
    /// the pane-spawn lifecycle this sweep covers.
    pub fn list_recently_terminal_executions_pending_pr_detection(
        &self,
        lookback_secs: u64,
    ) -> Result<Vec<LatePrCandidate>> {
        let cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
            .saturating_sub(lookback_secs)
            .to_string();
        self.query_vec(
            &format!(
                "SELECT we.id, we.work_item_id, we.repo_remote_url, we.branch_naming, we.worker_branch_prefix
             FROM work_executions we
             JOIN tasks t ON t.id = we.work_item_id
             WHERE we.status IN ('abandoned', 'completed', 'failed')
               AND we.workspace_path IS NOT NULL
               AND we.workspace_path != ''
               AND we.finished_at IS NOT NULL
               AND CAST(we.finished_at AS INTEGER) >= ?1
               AND t.deleted_at IS NULL
               AND t.kind IN ({CHORE_LIKE_KINDS_SQL})
               AND t.status = 'active'
               AND (t.pr_url IS NULL OR t.pr_url = '')
             ORDER BY we.finished_at DESC, we.id DESC"
            ),
            [cutoff],
            |row| {
                let branch_naming: BranchNaming =
                    deserialize_json_or_default(row.get::<_, Option<String>>(3)?.as_deref());
                Ok(LatePrCandidate {
                    execution_id: row.get(0)?,
                    work_item_id: row.get(1)?,
                    repo_remote_url: row.get(2)?,
                    branch_naming,
                    worker_branch_prefix: row.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
                })
            },
        )
    }

    /// Tasks that are held in `active` (Doing) pending their latest AI
    /// reviewer pass, where that latest pass has either finished (terminal
    /// `pr_review` execution) or timed out (non-terminal `pr_review`
    /// execution older than `stale_secs` seconds).
    ///
    /// These are the candidates for the merge poller's reviewer-fallback
    /// sweep. A pass with a durable result may release the hold and advance;
    /// a pass without one stays in Doing while recovery re-fires the review.
    ///
    /// Historical terminal attempts are deliberately ignored once a newer
    /// pass exists. Otherwise a failed attempt keeps matching during its
    /// replacement pass and can make the fallback treat an actively-reviewed
    /// row as stalled.
    ///
    /// Returns `(task_id, product_id, pr_url, review_result_written)` tuples.
    /// The final value is true when the latest pass durably recorded a
    /// `ReviewResult` — including `dropped_duplicate_head`, which produced a
    /// result then deferred to an earlier covering pass. A `gave_up` ledger
    /// row does not count.
    pub fn list_tasks_with_stalled_reviewer(&self, stale_secs: u64) -> Result<Vec<(String, String, String, bool)>> {
        let cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
            .saturating_sub(stale_secs)
            .to_string();
        // Tasks in `active` with a `pr_url` whose latest `pr_review` execution
        // is either:
        //   1. Terminal (reviewer finished — should have advanced the task via
        //      finalize_pr_review_pass but didn't, e.g. Stop hook was missed).
        //   2. Non-terminal but created before the stale cutoff (timeout).
        let review_result_outcomes = super::review_verdicts::review_result_gate_outcomes_sql();
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        let sql = format!(
            "SELECT t.id, t.product_id, t.pr_url,
                    EXISTS (
                      SELECT 1
                      FROM pr_review_verdicts rv
                      WHERE rv.execution_id = we.id
                        AND rv.gate_outcome IN ({review_result_outcomes})
                    ) AS review_result_written
             FROM tasks t
             JOIN work_executions we ON we.id = (
               SELECT latest.id
               FROM work_executions latest
               WHERE latest.work_item_id = t.id
                 AND latest.kind = 'pr_review'
               ORDER BY latest.created_at DESC, latest.id DESC
               LIMIT 1
             )
             WHERE t.status = 'active'
               AND t.pr_url IS NOT NULL
               AND t.pr_url != ''
               AND t.deleted_at IS NULL
               AND {upkeep}
               AND (
                 -- Reviewer finished but task was not advanced (missed Stop hook)
                 we.status IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
                 OR
                 -- Reviewer still running but has been running too long (timeout)
                 (we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
                  AND we.created_at < ?1)
               )
             ORDER BY t.updated_at ASC"
        );
        self.query_vec(&sql, [cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
    }

    /// Tasks held in `active` (PendingReview) with a bound PR that have no
    /// live pre-merge batch and no non-terminal `pr_review` execution on
    /// their review-cycle root.
    ///
    /// This is the durable recovery set for [`super::ReviewBatchDispatch::AdmissionDeferred`]
    /// and [`super::ReviewBatchDispatch::AlreadyReviewed`]: both write no
    /// batch and no member rows, so neither `list_executions_pending_pr_detection`
    /// (waiting_human producers) nor [`Self::list_tasks_with_stalled_reviewer`]
    /// (INNER JOIN on a `pr_review` execution) can see them. Includes
    /// first-time producers with zero reviews and tasks whose previous
    /// cycle's terminal `pr_review` must not be treated as covering a new
    /// head.
    ///
    /// A task qualifies immediately once an open
    /// `pr_review_admission_deferred` attention item marks it as an actual
    /// deferral (the deferral paths file exactly that marker). Absent that
    /// marker — e.g. an `AlreadyReviewed` hold, which files none — a task
    /// only qualifies once its `updated_at` is older than
    /// [`super::REVIEW_BATCH_STALE_SECS`], so a task merely waiting on a pool
    /// slot or between orphan-sweep passes does not cost a `gh pr view` on
    /// every full sweep before it has had a chance to resolve on its own.
    ///
    /// A task — `active` OR already `in_review` — also qualifies immediately
    /// when its cycle root's newest pre-merge batch left the current head
    /// needing a review that nothing else will schedule
    /// ([`super::review_batches::pre_merge_review_needs_readmission_sql`]):
    /// the batch was reaped or died without a consolidated verdict (the
    /// re-admission mints the next generation, bounded by
    /// [`super::MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS`]), or its verdict
    /// landed `stale_head` after a later push moved the PR on. The root is
    /// typically `in_review` by then (an earlier verdict advanced it), which
    /// is exactly why this arm cannot be gated on `active`; it applies to the
    /// cycle root itself only, so a root and its revisions yield one
    /// candidate per cycle; it is self-limiting (keyed on the newest batch, which the re-admission
    /// replaces), so it needs neither marker nor inertia cutoff.
    pub fn list_tasks_awaiting_pre_merge_review_admission(&self) -> Result<Vec<DeferredReviewAdmissionCandidate>> {
        let conn = self.connect()?;
        Self::pre_merge_review_admission_candidates_in::<&str>(&conn, None)
    }

    /// `only` restricts the candidates to the named items.
    pub(super) fn pre_merge_review_admission_candidates_in<S: AsRef<str>>(
        conn: &Connection,
        only: Option<&[S]>,
    ) -> Result<Vec<DeferredReviewAdmissionCandidate>> {
        let inertia_cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
            .saturating_sub(super::REVIEW_BATCH_STALE_SECS)
            .to_string();
        let mut stmt = conn.prepare(&Self::pre_merge_review_admission_candidates_sql(only.is_some()))?;
        let map = |row: &Row<'_>| {
            Ok(DeferredReviewAdmissionCandidate {
                task_id: row.get(0)?,
                product_id: row.get(1)?,
                pr_url: row.get(2)?,
                repo_remote_url: row.get(3)?,
                cycle_root_id: row.get(4)?,
            })
        };
        let rows = match only {
            Some(ids) => stmt.query_map(params![inertia_cutoff, id_array(ids)], map)?,
            None => stmt.query_map(params![inertia_cutoff], map)?,
        };
        collect_rows(rows)
    }

    /// Production SQL for [`Self::pre_merge_review_admission_candidates_in`]:
    /// `?1` is the inertia cutoff and, when `scoped`, `?2` the JSON array of
    /// item ids. Exposed so the query-plan test can `EXPLAIN` it.
    pub(crate) fn pre_merge_review_admission_candidates_sql(scoped: bool) -> String {
        // Match chain_root's MAX_CHAIN_DEPTH - 1 recursive bound. A named set
        // bounds the seed before walking its ancestors, as an `IN` over the
        // ids so each row is sought by primary key. Folded into one statement
        // with `?2 IS NULL OR ...` the seed had no usable term and visited
        // every PR-bearing task; the unary `+` keeps the planner from still
        // preferring the `pr_url` index over the ids. With no named set,
        // admit all eligible active/in_review PR rows; the outer WHERE
        // narrows them to marker and readmission cases.
        let (status, seed) = if scoped {
            (
                // Same reason as `pr_url`: the status index must not be
                // preferred over the ids either.
                "+t.status",
                "AND +t.pr_url IS NOT NULL
                 AND +t.pr_url != ''
                 AND t.id IN (SELECT value FROM json_each(?2))",
            )
        } else {
            (
                "t.status",
                "AND t.pr_url IS NOT NULL
                 AND t.pr_url != ''",
            )
        };
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        let held_for_ci = crate::ci_continuation::held_sql("t.id");
        let root_held_for_ci = crate::ci_continuation::held_sql("roots.cycle_root_id");
        let walk = super::cycle_root_walk_cte(&format!(
            "{status} IN ('active', 'in_review')
                 {seed}
                 AND t.deleted_at IS NULL
                 AND {upkeep}",
        ));
        let needs_readmission = super::review_batches::pre_merge_review_needs_readmission_sql("roots.cycle_root_id");
        // `CROSS JOIN` fixes the join order: from the walked rows to their
        // task and product by primary key. Left to choose, the planner
        // starts from `products` once the database has statistics and
        // visits every task of each product to probe the walk.
        format!(
            "{walk}
             SELECT t.id, t.product_id, t.pr_url,
                    COALESCE(
                      NULLIF(p.repo_remote_url, ''),
                      (
                        SELECT we.repo_remote_url
                        FROM work_executions we
                        WHERE we.work_item_id = t.id
                          AND we.repo_remote_url IS NOT NULL
                          AND we.repo_remote_url != ''
                        ORDER BY we.created_at DESC, we.id DESC
                        LIMIT 1
                      ),
                      ''
                    ) AS repo_remote_url,
                    roots.cycle_root_id
             FROM roots
             CROSS JOIN tasks t ON t.id = roots.task_id
             CROSS JOIN products p ON p.id = t.product_id
             WHERE t.dispatch_failed_reason IS NULL
               AND NOT {held_for_ci}
               AND NOT {root_held_for_ci}
               AND NOT EXISTS (SELECT 1 FROM tasks stamped_root
                   WHERE stamped_root.id = roots.cycle_root_id
                     AND stamped_root.dispatch_failed_reason IS NOT NULL)
               AND (
                     t.status = 'active'
                     OR EXISTS (
                       SELECT 1 FROM work_attention_items ai
                       WHERE ai.work_item_id = t.id
                         AND ai.kind = 'pr_review_admission_deferred'
                         AND ai.status = 'open'
                     )
                     OR ({needs_readmission} AND t.id = roots.cycle_root_id)
                   )
               AND NOT EXISTS (
                     SELECT 1 FROM pr_review_batches b
                     WHERE b.cycle_root_id = roots.cycle_root_id
                       AND b.phase = 'pre_merge'
                       AND b.status NOT IN ('completed', 'failed')
                   )
               AND NOT EXISTS (
                     SELECT 1 FROM work_executions we
                     WHERE we.work_item_id IN (t.id, roots.cycle_root_id)
                       AND we.kind = 'pr_review'
                       AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
                   )
               AND NOT EXISTS (
                     SELECT 1 FROM work_executions we
                     WHERE we.work_item_id = t.id
                       AND we.status IN ('running', 'waiting_human')
                       AND we.kind != 'pr_review'
                   )
               AND (
                     EXISTS (
                       SELECT 1 FROM work_attention_items ai
                       WHERE ai.work_item_id = t.id
                         AND ai.kind = 'pr_review_admission_deferred'
                         AND ai.status = 'open'
                     )
                     OR t.updated_at < ?1
                     OR ({needs_readmission} AND t.id = roots.cycle_root_id)
                   )
               AND NOT EXISTS (
                     SELECT 1 FROM deferred_scope_owner_decisions d
                     JOIN operator_questions q ON q.id = d.question_id
                     WHERE q.status = 'open'
                       AND d.origin_task_id IN (t.id, roots.cycle_root_id)
                   )
             ORDER BY t.updated_at ASC",
            walk = walk,
            needs_readmission = needs_readmission,
        )
    }

    /// Advance a task from `active` to `in_review` as the reviewer-fallback,
    /// but only after its latest reviewer pass durably recorded a real
    /// `ReviewResult`. Idempotent: no-ops if the task is already past
    /// `active`, the latest pass has no result, or a non-review worker is
    /// live. Returns `true` if the task was updated.
    ///
    /// Single-live-worker guard: the reviewer-fallback is only correct when
    /// the worker holding the task in `active` is actually the AI reviewer.
    /// A `pr_review` execution can be terminal/timed-out (which surfaces the
    /// task as a fallback candidate) while a DIFFERENT live execution — a
    /// `chore_implementation`/`task_implementation`/`ci_remediation` resume
    /// — is actively working the task. Advancing the lane then would strand
    /// the implementation worker in the Review column with no Doing card.
    /// So we refuse to advance while ANY live (`running`/`waiting_human`)
    /// non-`pr_review` execution exists on the task: the `NOT EXISTS` clause
    /// makes the update a no-op in that case.
    pub fn advance_pending_review_task_to_in_review(&self, work_item_id: &str) -> Result<bool> {
        self.advance_pending_review_task_to_in_review_with_verdict_source(work_item_id, work_item_id)
    }

    /// Same as [`Self::advance_pending_review_task_to_in_review`], but looks
    /// for the informative `pr_review_verdicts` row under `verdict_source_id`
    /// rather than `work_item_id`. For a revision task, batch leaf executions
    /// (and their verdicts) are created against the review-cycle root
    /// (`review_cycle_root_id`), not the task row itself — pass that root as
    /// `verdict_source_id` so a verdict recorded there still admits the
    /// advance. `work_item_id` and `verdict_source_id` are identical for a
    /// legacy single-reviewer verdict (a non-revision task is its own cycle
    /// root), which is exactly what the single-argument wrapper above
    /// preserves.
    /// Release a `PendingReview` hold with no verdict-existence requirement:
    /// for the declared-delivery completion path
    /// (`completion::run_done_declaration::maybe_enqueue_declared_delivery_reviewer`),
    /// which decides NOT to enqueue a reviewer for reasons other than an
    /// already-recorded verdict — a first delivery (`review_cycle == 0`, no
    /// `pr_review_verdicts` row can exist yet) or a legacy-reviewer-creation
    /// failure. The decision not to review is itself the justification;
    /// requiring a verdict row here (as
    /// [`Self::advance_pending_review_task_to_in_review_with_verdict_source`]
    /// does) makes the UPDATE match zero rows and strands the task in
    /// `active` forever, since the producing execution is already terminal
    /// by the time this runs. Keeps the same terminal-task and live-worker
    /// guards as the verdict-gated variants — only the verdict `EXISTS`
    /// clause is dropped.
    pub fn advance_held_pending_review_task_to_in_review(&self, work_item_id: &str) -> Result<bool> {
        self.release_review_hold(work_item_id, None)
    }

    pub fn advance_held_pending_review_task_to_in_review_in_tx(
        conn: &Connection,
        work_item_id: &str,
        now: &str,
    ) -> Result<bool> {
        let rows_changed = crate::task_status_audit::execute(
            conn,
            "advance_held_pending_review_task_to_in_review_in_tx",
            "engine",
            "UPDATE tasks
             SET status            = 'in_review',
                 updated_at        = ?2,
                 last_status_actor = 'engine'
             WHERE id = ?1
               AND status = 'active'
               AND pr_url IS NOT NULL
               AND pr_url != ''
               AND deleted_at IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM work_executions we
                 WHERE we.work_item_id = ?1
                   AND we.status IN ('running', 'waiting_human')
                   AND we.kind != 'pr_review'
               )",
            params![work_item_id, now],
        )?;
        if rows_changed > 0 {
            super::held_revision_release::resolve_unplaceable_attention_in_tx(conn, work_item_id)?;
            super::revision_comment_release::resolve_after_review_release_in_tx(conn, work_item_id, now)?;
        }
        Ok(rows_changed > 0)
    }

    pub fn advance_pending_review_task_to_in_review_with_verdict_source(
        &self,
        work_item_id: &str,
        verdict_source_id: &str,
    ) -> Result<bool> {
        self.release_review_hold(work_item_id, Some(verdict_source_id))
    }

    /// Transaction-scoped body of
    /// [`Self::advance_pending_review_task_to_in_review_with_verdict_source`],
    /// factored out so [`super::review_verdict_apply`] can advance a held
    /// revision in the same transaction as the cycle-root advance and the
    /// verdict write it depends on, rather than in a separate connection
    /// after `commit_applied_review_verdict`'s transaction has already
    /// committed (which would let a crash between the two land the verdict
    /// without ever releasing the revision's hold). `conn` may be a plain
    /// [`Connection`] (the public wrapper above) or a `Transaction` — both
    /// implement the same `execute` surface.
    pub(crate) fn advance_pending_review_task_to_in_review_with_verdict_source_in_tx(
        conn: &Connection,
        work_item_id: &str,
        verdict_source_id: &str,
        now: &str,
    ) -> Result<bool> {
        let review_result_outcomes = super::review_verdicts::review_result_gate_outcomes_sql();
        let rows_changed = crate::task_status_audit::execute(
            conn,
            "advance_pending_review_task_to_in_review_with_verdict_source",
            "engine",
            &format!(
                "UPDATE tasks
             SET status            = 'in_review',
                 updated_at        = ?2,
                 last_status_actor = 'engine'
             WHERE id = ?1
               AND status = 'active'
               AND pr_url IS NOT NULL
               AND pr_url != ''
               AND deleted_at IS NULL
               AND EXISTS (
                 SELECT 1
                 FROM work_executions latest
                 JOIN pr_review_verdicts rv ON rv.execution_id = latest.id
                 WHERE latest.id = (
                   SELECT newest.id
                   FROM work_executions newest
                   WHERE newest.work_item_id = ?3
                     AND newest.kind = 'pr_review'
                   ORDER BY newest.created_at DESC, newest.id DESC
                   LIMIT 1
                 )
                   AND rv.gate_outcome IN ({review_result_outcomes})
               )
               AND NOT EXISTS (
                 SELECT 1 FROM work_executions we
                 WHERE we.work_item_id = ?1
                   AND we.status IN ('running', 'waiting_human')
                   AND we.kind != 'pr_review'
               )"
            ),
            params![work_item_id, now, verdict_source_id],
        )?;
        if rows_changed > 0 {
            super::held_revision_release::resolve_unplaceable_attention_in_tx(conn, work_item_id)?;
            super::revision_comment_release::resolve_after_review_release_in_tx(conn, work_item_id, now)?;
        }
        Ok(rows_changed > 0)
    }

    /// Transition a task from `active` to `in_review` by binding a
    /// late-detected PR URL. Called by the merge poller's late-PR sweep
    /// when the PR was pushed after the original execution became
    /// terminal (double-spawn race). Unlike `record_worker_pr_completion`
    /// this function does not gate on execution status — the execution is
    /// already terminal; we only need to advance the task.
    ///
    /// Returns `Ok(true)` if the task was updated, `Ok(false)` if it was
    /// already past `active` (idempotent for concurrent sweeps).
    pub fn bind_pr_to_active_task_from_terminal_execution(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let rows_changed = crate::task_status_audit::execute(
            &conn,
            "bind_pr_to_active_task_from_terminal_execution",
            "engine",
            "UPDATE tasks
             SET status            = 'in_review',
                 pr_url            = ?2,
                 updated_at        = ?3,
                 last_status_actor = 'engine',
                 blocked_reason    = NULL,
                 blocked_attempt_id = NULL
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status = 'active'
               AND (pr_url IS NULL OR pr_url = '')",
            params![work_item_id, pr_url, now],
        )?;
        Ok(rows_changed > 0)
    }

    /// Return terminated/abandoned executions whose engine-supplied branch
    /// may have been pushed with no PR ever bound — the candidate set for
    /// `boss_engine::abandoned_branch_pr_sweep`.
    ///
    /// Unlike [`Self::list_recently_terminal_executions_pending_pr_detection`]
    /// this does **not** gate on `t.status = 'active'`. That gate is exactly
    /// the gap behind the 2026-07-24 GitHub PR-creation-outage incident: a
    /// terminated worker's execution can leave the task in `todo` (auto-demote
    /// / churn-guard / plain fallback), not just `active`, and an
    /// `active`-only query then treats it as indistinguishable from work
    /// that never started. This detects the state directly off the
    /// execution row — terminal, workspace-backed (a pane actually spawned
    /// and could have pushed), no `pr_url` bound anywhere — independent of
    /// whatever kanban status the task fell back to.
    ///
    /// `grace_secs` excludes executions that finished too recently: a
    /// worker that just terminated may not have reached PR creation yet, and
    /// the normal on-Stop / merge-poller paths are still the first line of
    /// detection. `max_lookback_secs` bounds the scan on the old end — this
    /// sweep runs frequently and retries indefinitely (see that module), so
    /// once a row is older than the lookback it has already been through
    /// many passes; the bound exists to keep the query cheap as the table
    /// grows, not to give up on any specific row (a still-unresolved row
    /// this old already has an open attention item from an earlier pass).
    ///
    /// Excludes `cancelled` executions (explicit human/engine cancel — no
    /// business auto-recovering a PR for abandoned-on-purpose work) and
    /// `t.status IN ('done', 'archived')` (an explicit close
    /// decision the auto-heal path must never overwrite). `workspace_path
    /// IS NOT NULL` mirrors the late-PR query: the absence of a workspace
    /// path means the execution never reached pane-spawn and therefore never
    /// pushed anything.
    ///
    /// Single-live-worker guard: excludes any work item that currently has a
    /// LIVE execution (any non-terminal [`ExecutionStatus`]). A terminated
    /// execution's task commonly falls back to `todo` — the dispatchable
    /// backlog status the reconcile sweep re-enqueues for autostart chores —
    /// so a live execution frequently exists on the same work item shortly
    /// after the terminal one that pushed the abandoned branch. Without this
    /// guard the sweep would open a PR from the dead run's stale branch and
    /// flip the task to `in_review` out from under the still-running worker
    /// — the same race [`Self::advance_pending_review_task_to_in_review`]
    /// guards against with an equivalent `NOT EXISTS` clause.
    pub fn list_abandoned_pushed_branch_candidates(
        &self,
        grace_secs: i64,
        max_lookback_secs: i64,
    ) -> Result<Vec<LatePrCandidate>> {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let grace_cutoff = (now - grace_secs).to_string();
        let lookback_cutoff = (now - max_lookback_secs).to_string();
        // Opening a PR for a dead run's branch is upkeep: a parked row keeps
        // its pushed branch until it is un-parked.
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        self.query_vec(
            &format!(
                "SELECT we.id, we.work_item_id, we.repo_remote_url, we.branch_naming, we.worker_branch_prefix
             FROM work_executions we INDEXED BY work_executions_finished_at_idx
             CROSS JOIN tasks t ON t.id = we.work_item_id
             WHERE we.status IN ('orphaned', 'abandoned', 'failed', 'completed')
               AND we.workspace_path IS NOT NULL
               AND we.workspace_path != ''
               AND (we.pr_url IS NULL OR we.pr_url = '')
               AND we.finished_at IS NOT NULL
               AND CAST(we.finished_at AS INTEGER) <= ?1
               AND CAST(we.finished_at AS INTEGER) >= ?2
               AND t.deleted_at IS NULL
               AND t.kind IN ({CHORE_LIKE_KINDS_SQL})
               AND t.status NOT IN ('done', 'archived')
               AND {upkeep}
               AND (t.pr_url IS NULL OR t.pr_url = '')
               AND NOT EXISTS (
                 SELECT 1 FROM work_executions live
                 WHERE live.work_item_id = we.work_item_id
                   AND live.status IN (
                     'queued', 'ready', 'waiting_dependency', 'claimed', 'running',
                     'waiting_human', 'waiting_review', 'waiting_merge'
                   )
               )
             ORDER BY we.finished_at ASC, we.id ASC"
            ),
            params![grace_cutoff, lookback_cutoff],
            |row| {
                let branch_naming: BranchNaming =
                    deserialize_json_or_default(row.get::<_, Option<String>>(3)?.as_deref());
                Ok(LatePrCandidate {
                    execution_id: row.get(0)?,
                    work_item_id: row.get(1)?,
                    repo_remote_url: row.get(2)?,
                    branch_naming,
                    worker_branch_prefix: row.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
                })
            },
        )
    }

    /// Bind a PR to a task from a terminal execution regardless of the
    /// task's current kanban status, so long as it isn't already closed.
    ///
    /// Like [`Self::bind_pr_to_active_task_from_terminal_execution`] but
    /// relaxes the `status = 'active'` gate to `status NOT IN ('done',
    /// 'archived')` — `boss_engine::abandoned_branch_pr_sweep`
    /// detects state directly off the execution row and must be able to
    /// recover a work item regardless of whether it fell back to `todo`,
    /// stayed `active`, or is sitting `blocked`. Refuses only an explicit
    /// close decision (`done`/`archived`), which the auto-heal
    /// path must never overwrite.
    ///
    /// Returns `Ok(true)` if the task was updated, `Ok(false)` if it was
    /// already closed, already carried a `pr_url`, or a live execution has
    /// appeared on the work item since the candidate query ran (idempotent
    /// for concurrent sweeps, and a no-op guard against the same
    /// single-live-worker race the candidate query itself excludes — see
    /// [`Self::list_abandoned_pushed_branch_candidates`]).
    pub fn bind_pr_to_task_from_terminal_execution(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let rows_changed = crate::task_status_audit::execute(
            &conn,
            "bind_pr_to_task_from_terminal_execution",
            "engine",
            "UPDATE tasks
             SET status            = 'in_review',
                 pr_url            = ?2,
                 updated_at        = ?3,
                 last_status_actor = 'engine',
                 blocked_reason    = NULL,
                 blocked_attempt_id = NULL
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived')
               AND (pr_url IS NULL OR pr_url = '')
               AND NOT EXISTS (
                 SELECT 1 FROM work_executions live
                 WHERE live.work_item_id = ?1
                   AND live.status IN (
                     'queued', 'ready', 'waiting_dependency', 'claimed', 'running',
                     'waiting_human', 'waiting_review', 'waiting_merge'
                   )
               )",
            params![work_item_id, pr_url, now],
        )?;
        Ok(rows_changed > 0)
    }

    /// Move the chore or project_task identified by `work_item_id`
    /// to `done` after confirming its bound PR merged: from `in_review`, from
    /// a `blocked` state, or from `active` when it was still held for review
    /// (see [`Self::list_chores_held_active_with_pr`]).
    /// Returns the updated task
    /// if a transition happened; `Ok(None)` if the row was already
    /// terminal, deleted, human-driven, no longer bound to this PR, or
    /// `active` with an unfinished writer. Matching late
    /// observations still persist merge evidence without changing status
    /// (except for deleted rows, rebound rows, and `active` rows owned by an
    /// unfinished writer).
    /// Callers are expected to pre-filter on `kind` via
    /// [`Self::list_chores_pending_merge_check`]; this function
    /// itself does not gate on kind so that the SQL filter remains
    /// the single source of truth for what's mergeable.
    pub fn mark_chore_pr_merged(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        Ok(self.observe_chore_pr_merged(work_item_id, pr_url)?.completed_task)
    }

    /// Persist a confirmed merge for the current binding and report evidence-only
    /// changes too, so callers invalidate terminal and human-driven rows.
    ///
    /// This entry point keeps the historical flag-off rollout semantics for
    /// direct storage callers. The merge poller uses
    /// [`Self::observe_chore_pr_merged_with_plan_gate`] so a merged design
    /// whose stored plan still requires editorial approval gets a route
    /// forward instead of being silently stranded.
    pub fn observe_chore_pr_merged(&self, work_item_id: &str, pr_url: &str) -> Result<MergeObservation> {
        self.observe_chore_pr_merged_with_plan_gate(work_item_id, pr_url, false)
    }

    /// Merge-driven completion with the shared editorial-review rollout
    /// policy applied. `background_coordinator_enabled` is the current
    /// feature-flag value from the engine.
    pub fn observe_chore_pr_merged_with_plan_gate(
        &self,
        work_item_id: &str,
        pr_url: &str,
        background_coordinator_enabled: bool,
    ) -> Result<MergeObservation> {
        self.observe_chore_pr_merged_with_plan_gate_at_head(work_item_id, pr_url, None, background_coordinator_enabled)
    }

    /// Merge-driven completion carrying the GitHub-observed merged head SHA so
    /// head-bound design plan Merge signoff is verified against the commit that
    /// actually landed before finalizing plan approval.
    pub fn observe_chore_pr_merged_with_plan_gate_at_head(
        &self,
        work_item_id: &str,
        pr_url: &str,
        merged_head_sha: Option<&str>,
        background_coordinator_enabled: bool,
    ) -> Result<MergeObservation> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some(task) = query_task(&tx, work_item_id)? else {
            return Ok(MergeObservation::default());
        };
        if task.deleted_at.is_some() {
            // Lower any positioning hold left on a tombstone so its attention
            // does not stay open.
            resolve_attention_kind_in_tx(&tx, work_item_id, WORKSPACE_POSITIONING_REFUSED)?;
            tx.commit()?;
            return Ok(MergeObservation::default());
        }
        // A probe may finish after the task has been rebound to another PR.
        if !task
            .pr_url
            .as_deref()
            .is_some_and(|bound| merge_evidence::same_binding(bound, pr_url))
        {
            return Ok(MergeObservation::default());
        }
        // An `active` row with an unfinished writer belongs to that run; do
        // not retire it or record merge side effects underneath it.
        if task.status == TaskStatus::Active && super::pr_terminal_watch::has_unfinished_writer_in_tx(&tx, &task.id)? {
            return Ok(MergeObservation::default());
        }
        let now = now_string();
        let evidence_changed = merge_evidence::record_in_tx(&tx, work_item_id, pr_url, &now)?;
        driver_allocation::sol_selection::record_merge(&tx, work_item_id, &now)?;
        family_outcomes::record_merge(&tx, work_item_id, &now)?;
        let prior_queue_state = task.merge_queue_state.clone().filter(|state| !state.is_empty());
        if task.status == TaskStatus::Done || task.status == TaskStatus::Archived || task.human_driven {
            // Human-driven rows close only through the human completion ritual.
            // Already terminal rows need no status transition, but a task that
            // reached done/archived via a path that predates (or missed)
            // clearing merge_queue_state would otherwise sit forever in
            // `list_queued_merge_queue_members`'s membership set and
            // inflate every live card's renumbered position. Clear it here
            // too so a late-arriving merge-poller observation of an
            // already-terminal task self-heals the orphan.
            let cleared = tx.execute(
                "UPDATE tasks
                 SET merge_queue_state  = NULL,
                     merge_queue_detail = NULL
                 WHERE id = ?1
                   AND merge_queue_state IS NOT NULL",
                params![task.id],
            )?;
            super::pr_terminal_watch::resolve_ended_pr_positioning_attentions_in_tx(&tx, work_item_id)?;
            let mut groups_closed = 0;
            if task.status == TaskStatus::Done && matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem) {
                groups_closed =
                    attentions::lifecycle::resolve_design_doc_question_groups_for_merge_in_tx(&tx, &task, &now)?;
            }
            tx.commit()?;
            return Ok(MergeObservation {
                completed_task: None,
                changed: evidence_changed || cleared > 0 || groups_closed > 0,
                cleared_queue_state: (cleared > 0).then_some(prior_queue_state).flatten(),
            });
        }
        // Clearing blocked_reason / blocked_attempt_id is load-bearing
        // for the case where the merge poller observes a force-merge
        // (branch-protection override) of a PR currently in
        // `blocked: merge_conflict`. The new state must be coherent —
        // `done` rows never carry a blocked reason.
        // Clearing merge_queue_state / merge_queue_detail here is load-bearing:
        // update_pr_poll_state (the merge poller's dequeue writer) is only
        // invoked for `Open` PRs, so a just-merged PR would otherwise keep
        // whatever queue state it carried at merge time forever. A stale
        // `merge_queue_state` on a `done` row makes the client's
        // `isInMergingSection` (see `Models.swift`) misroute the task into
        // the kanban's "Merging" section instead of the normal Done/recency
        // buckets.
        if task.kind == TaskKind::Design {
            crate::project_plans::finalize_merge_approved_design_plan_in_tx(
                &tx,
                &task.id,
                pr_url,
                merged_head_sha,
                background_coordinator_enabled,
                &now,
            )?;
        }
        // Capture remaining major deferred-scope before `done` withdraws the
        // open owner question. After the write, queued `pending-major-deferral:`
        // rows take the terminal-origin follow-up path.
        let origin_id = crate::chain_helpers::chain_root(&tx, &task.id)?;
        crate::deferred_scope_owner_gate::preserve_major_deferred_scope_on_merge_in_tx(&tx, &mut pending, &task.id)?;
        crate::task_status_audit::execute(
            &tx,
            "mark_chore_pr_merged",
            "engine",
            "UPDATE tasks
             SET status             = 'done',
                 pr_url             = ?2,
                 pr_head_sha        = COALESCE(NULLIF(TRIM(?4), ''), pr_head_sha),
                 updated_at         = ?3,
                 last_status_actor  = 'engine',
                 blocked_reason     = NULL,
                 blocked_detail     = NULL,
                 blocked_attempt_id = NULL,
                 merge_queue_state  = NULL,
                 merge_queue_detail = NULL,
                 completed_at       = COALESCE(completed_at, ?3)
             WHERE id = ?1",
            params![task.id, pr_url, now, merged_head_sha],
        )?;
        crate::deferred_scope_owner_gate::raise_pending_major_deferrals_in_tx(&tx, &mut pending, &origin_id)?;
        crate::left_out_work::raise_leftover_in_tx(&mut pending, &tx, &origin_id, &now)?;
        cascade_dependents_after_prereq_status_change(&mut pending, &tx, &task.id, "done", &now)?;
        // merge_order sequencing (direction 2): order the pair. Any in-flight
        // merge_order sibling of this just-merged task is now the "later" side
        // and owes a preserving forward-port when its base moves. This never
        // gates dispatch — it only records the ordering for the log; the
        // durable contract is the merge_order edge + this task's `done` status,
        // which the forward-port brief and the both-parents deletion tripwire
        // consume.
        record_merge_order_on_merge(&tx, &task.id)?;
        // OQ7: when a chain root reaches `done`, flip any `in_review`
        // revisions on it to `done` as well.  A revision's deliverable
        // (the commit) rode the parent PR to its terminal state.
        flip_in_review_revisions_to_done(&tx, &task.id, &now)?;
        // Invalidation: any revision still in a pre-dispatch state
        // (todo / active / waiting_dependency / blocked-for-another-reason)
        // can never push to the merged PR.  Block them now so the
        // scheduler stops dispatching them and the kanban shows why.
        block_pending_revisions_on_parent_close(&mut pending, &tx, &task.id, &now)?;
        // Comment-intent-classification design §"Reconciliation" (task
        // 2c): resolve any comments whose `[Revise]` batch was dispatched
        // directly to this task (the plain-chore vehicle of the
        // revision-vs-chore decision table — a revision's comments are
        // reconciled inside `flip_in_review_revisions_to_done` above,
        // since `revise_task_id` there points at the revision, not the
        // chain root).
        comments::reconcile_comments_for_task(&tx, &task.id, comments::CommentReconcileOutcome::Resolved, &now)?;
        // A review-phase positioning hold keeps `in_review` so the merge poller
        // can see the row; once the PR has merged the hold has no remaining
        // purpose and must not stay open on the Done card.
        super::pr_terminal_watch::resolve_ended_pr_positioning_attentions_in_tx(&tx, &task.id)?;
        // A row held for review can merge before the review was admitted.
        super::pr_terminal_watch::resolve_review_admission_markers_in_tx(&tx, &task.id)?;
        if matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem) {
            attentions::lifecycle::resolve_design_doc_question_groups_for_merge_in_tx(&tx, &task, &now)?;
        } else {
            attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                &tx,
                &task.id,
                attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                &now,
            )?;
        }
        // A merged design's stored plan must not be stranded by the merge
        // transition: if editorial approval is still required, raise the
        // owner decision card that can approve it (the design row is already
        // `done`, and `publish_card` leaves terminal rows untouched).
        if task.kind == TaskKind::Design {
            crate::project_plans::ensure_merged_design_plan_route_forward_in_tx(
                &tx,
                &mut pending,
                &task.id,
                background_coordinator_enabled,
                &now,
            )?;
        }
        let updated =
            query_task(&tx, work_item_id)?.with_context(|| format!("unknown task after update: {work_item_id}"))?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(MergeObservation {
            completed_task: Some(updated),
            changed: true,
            cleared_queue_state: prior_queue_state,
        })
    }

    /// Move the chore or project_task identified by `work_item_id` to `done`
    /// because its bound PR was **closed without merging**: from `in_review`,
    /// from a `blocked` state, or from `active` when it was still held for
    /// review (see [`Self::list_chores_held_active_with_pr`]) — the on-close
    /// counterpart to [`Self::mark_chore_pr_merged`]
    /// (`chore-lifecycle-pr-closed-unmerged.md`). Returns the updated task if a
    /// transition happened; `Ok(None)` if the row was already terminal,
    /// deleted, human-driven, or `active` with an unfinished writer (idempotent
    /// for late-arriving close events, and safe if a concurrent sweep already
    /// retired it or a redo run started). A mismatched `pr_url` leaves the
    /// row's status unchanged via the `WHERE pr_url = ?2` guard.
    ///
    /// `done` is the only terminal status the current enum offers — there is
    /// no `abandoned`/`cancelled` state to distinguish "shipped" from
    /// "closed unmerged" at the status level (open question, out of scope
    /// here). Callers are expected to pre-filter on `kind` and on a status
    /// the merge poller watches, the same way the merge path does; this
    /// function itself refuses terminal, deleted, human-driven, and
    /// writer-owned `active` rows.
    ///
    /// Mirrors `mark_chore_pr_merged`'s terminal-transition side effects
    /// (dependent cascade, revision flip/block) since the row's resulting
    /// status is identical — but deliberately does **not** call
    /// `comments::reconcile_comments_for_task` with `Resolved`: the
    /// close-unmerged comment story is "reopen anything still `in_revision`"
    /// ([`Self::reopen_comments_for_closed_unmerged_pr`], called separately
    /// by the merge poller), which this function must not immediately
    /// undo by re-resolving those same comments.
    pub fn mark_chore_pr_closed_unmerged(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some(task) = query_task(&tx, work_item_id)? else {
            return Ok(None);
        };
        self.archive_human_setup_for_closed_pr_in_tx(&tx, &mut pending, &task, pr_url)?;
        if task.deleted_at.is_some() {
            resolve_attention_kind_in_tx(&tx, work_item_id, WORKSPACE_POSITIONING_REFUSED)?;
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(None);
        }
        if task.status == TaskStatus::Done || task.status == TaskStatus::Archived {
            resolve_attention_kind_in_tx(&tx, work_item_id, WORKSPACE_POSITIONING_REFUSED)?;
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(None);
        }
        // Human-driven rows close only via the human complete ritual —
        // never by merge-poller observation of a closed-unmerged PR.
        // Same early-return contract as `mark_chore_pr_merged`.
        if task.human_driven {
            tracing::info!(
                work_item_id = %task.id,
                %pr_url,
                "mark_chore_pr_closed_unmerged: skipping human-driven row — only `boss task complete --summary` closes it",
            );
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(None);
        }
        // An `active` row with an unfinished writer belongs to that run; do
        // not retire it underneath it.
        if task.status == TaskStatus::Active && super::pr_terminal_watch::has_unfinished_writer_in_tx(&tx, &task.id)? {
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(None);
        }
        let now = now_string();
        // `merge_queue_state` / `merge_queue_detail` are cleared for exactly
        // the reason the merged twin above clears them, and the omission here
        // was a real gap: `update_pr_poll_state` only runs for `Open` PRs, so
        // a PR that closes unmerged while enqueued keeps whatever queue state
        // it carried at close time forever. For a `trunk_queue` product that
        // is permanent — `preserve_merge_queue_state` deliberately stops the
        // GitHub sweep from recomputing these columns, so nothing else would
        // ever correct them — leaving a `done` row that the client's
        // `isInMergingSection` (see `Models.swift`) still routes into the
        // kanban's "Merging" section.
        crate::task_status_audit::execute(
            &tx,
            "mark_chore_pr_closed_unmerged",
            "engine",
            "UPDATE tasks
             SET status             = 'done',
                 updated_at         = ?3,
                 last_status_actor  = 'engine',
                 blocked_reason     = NULL,
                 blocked_detail     = NULL,
                 blocked_attempt_id = NULL,
                 merge_queue_state  = NULL,
                 merge_queue_detail = NULL,
                 completed_at       = COALESCE(completed_at, ?3)
             WHERE id = ?1
               AND pr_url = ?2",
            params![task.id, pr_url, now],
        )?;
        cascade_dependents_after_prereq_status_change(&mut pending, &tx, &task.id, "done", &now)?;
        flip_in_review_revisions_to_done(&tx, &task.id, &now)?;
        block_pending_revisions_on_parent_close(&mut pending, &tx, &task.id, &now)?;
        super::pr_terminal_watch::resolve_ended_pr_positioning_attentions_in_tx(&tx, &task.id)?;
        super::pr_terminal_watch::resolve_review_admission_markers_in_tx(&tx, &task.id)?;
        attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
            &tx,
            &task.id,
            attentions::lifecycle::REASON_SOURCE_TASK_DONE,
            &now,
        )?;
        let updated =
            query_task(&tx, work_item_id)?.with_context(|| format!("unknown task after update: {work_item_id}"))?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(Some(updated))
    }

    /// Reopen every `in_revision` comment addressed by `work_item_id`'s PR
    /// closing without merging — the "reopen on abandon" half of
    /// comment-intent-classification design §"Reconciliation" (task 2c).
    ///
    /// `chore-lifecycle-pr-closed-unmerged` (the design this reconciliation
    /// soft-depends on) is not yet implemented, so there is no `abandoned`
    /// task status to key off of; this is the minimal comment-only hook the
    /// design's Risks section calls out as an accepted interim mitigation —
    /// it reopens comments without changing any task's own status, matching
    /// the merge poller's existing "leave the row in place" behaviour for a
    /// `ClosedUnmerged` PR.
    ///
    /// Reconciles two cases, mirroring the resolve-side fan-out in
    /// [`Self::mark_chore_pr_merged`] / [`flip_in_review_revisions_to_done`]:
    ///   - `revise_task_id = work_item_id` directly — the plain-chore
    ///     vehicle, whose own PR is exactly the one that just closed.
    ///   - `revise_task_id` = a revision in `work_item_id`'s chain — the
    ///     PR-open vehicle, whose commit rides the chain root's PR, so the
    ///     chain root's close-unmerged event is the only terminal signal a
    ///     revision-owned comment ever gets today.
    ///
    /// Returns the number of comment rows reopened (tests / logging).
    pub fn reopen_comments_for_closed_unmerged_pr(&self, work_item_id: &str) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // The direct/plain-chore vehicle's own comments only ever resolve on
        // a genuine merge, so a late/duplicate close-unmerged sweep here
        // must never undo that (`include_resolved: false`).
        let mut affected = comments::reconcile_comments_for_task(
            &tx,
            work_item_id,
            comments::CommentReconcileOutcome::Reopened {
                include_resolved: false,
            },
            &now,
        )?;
        for rev_id in collect_chain_revision_ids(&tx, work_item_id)? {
            // A revision's comments may already be `resolved` (its commit
            // landed and reached `in_review` before the chain root's PR
            // itself resolved) — that resolve must be undone here too, since
            // the commit that produced it never merged either.
            affected += comments::reconcile_comments_for_task(
                &tx,
                &rev_id,
                comments::CommentReconcileOutcome::Reopened { include_resolved: true },
                &now,
            )?;
        }
        tx.commit()?;
        Ok(affected)
    }

    /// Update the PR poll-state columns for a single task row after a
    /// successful merge-poller probe. Stores the CI and review state strings
    /// (and optional JSON-encoded detail blobs) plus the current timestamp.
    ///
    /// Returns a [`PrPollStateOutcome`] carrying `changed` (the CI, review, or
    /// merge-queue state actually moved, so the caller should emit a change
    /// event) and `prior_ci_state` (the `ci_required_state` value stored
    /// *before* this update). `changed` is `false` when the probe confirmed
    /// the same state as before, or when the row was deleted / not found.
    /// Errors propagate from the underlying DB operations.
    ///
    /// The UPDATE is guarded by a `WHERE` clause that skips rows whose
    /// `ci_required_state` AND `review_required_state` are already set to
    /// the incoming values, so `changes() == 0` reliably means "nothing
    /// changed" — the caller does not need to issue a separate read.
    ///
    /// `prior_ci_state` is read in the same connection just before the UPDATE
    /// so the caller can detect a `fail → success` transition (CI recovered at
    /// the current head) and broadcast a `CiFailureCleared` event, reconciling
    /// a stale "ci failing" badge away during the poll we already do. Per-task
    /// poll writes are serialised by the sweep loop, so the read-then-write is
    /// race-free in practice.
    ///
    /// `input.preserve_merge_queue_state` leaves `merge_queue_state` /
    /// `merge_queue_detail` untouched regardless of `input.merge_queue_state`
    /// / `input.merge_queue_detail`. The merge poller uses it for a
    /// `trunk_queue`-mechanism task (whose columns are owned by Trunk) and
    /// for the empty first GitHub observation of a per-row native merge
    /// intent. Neither case is evidence that the requested merge departed.
    ///
    /// UNKNOWN mergeability / merge-state status means GitHub is computing.
    /// Retain each last known value before comparing the row, so a transient
    /// observation neither moves Review cards nor publishes an invalidation.
    pub fn update_task_pr_poll_state(&self, work_item_id: &str, input: PrPollStateInput) -> Result<PrPollStateOutcome> {
        self.update_task_pr_poll_state_with_raw_ci(work_item_id, input, None)
    }

    /// Variant of [`Self::update_task_pr_poll_state`] that also accepts the raw
    /// PR-head CI state before any queue-side failure override (e.g.
    /// `merge_queue_rebounce` forcing `"fail"` on the task row while the
    /// PR-head rollup itself is `"success"` or `"in_progress"`). `None` means
    /// `input.ci_required_state` already reflects the raw PR-head rollup.
    pub fn update_task_pr_poll_state_with_raw_ci(
        &self,
        work_item_id: &str,
        input: PrPollStateInput,
        raw_pr_head_ci_state: Option<&str>,
    ) -> Result<PrPollStateOutcome> {
        self.update_task_pr_poll_state_with_raw_ci_and_generation(work_item_id, input, raw_pr_head_ci_state, None)
    }

    /// Variant of [`Self::update_task_pr_poll_state_with_raw_ci`] that validates
    /// `expected_head_observation_generation` against `tasks.pr_head_observation_generation`
    /// before writing. When the generation has moved since the probe started,
    /// the write is skipped and `PrPollStateOutcome::head_observation_stale` is
    /// returned as `true` so an older poll cannot overwrite a newer head or
    /// supersede a newer review batch.
    pub fn update_task_pr_poll_state_with_raw_ci_and_generation(
        &self,
        work_item_id: &str,
        input: PrPollStateInput,
        raw_pr_head_ci_state: Option<&str>,
        expected_head_observation_generation: Option<i64>,
    ) -> Result<PrPollStateOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let before = read_pr_observation_columns(&tx, work_item_id)?;
        let current_generation: Option<i64> = tx
            .query_row(
                "SELECT pr_head_observation_generation FROM tasks
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?;
        let freshness_enabled: Option<String> = tx
            .query_row(
                "SELECT value FROM metadata WHERE key = 'review_batch_head_freshness'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let expected_head_observation_generation =
            expected_head_observation_generation.filter(|_| freshness_enabled.as_deref() != Some("false"));
        if let (Some(expected), Some(current)) = (expected_head_observation_generation, current_generation)
            && current != expected
        {
            let prior_ci_state = before.as_ref().and_then(|row| row.ci_required_state.clone());
            let prior_merge_queue_state: Option<String> = tx
                .query_row(
                    "SELECT merge_queue_state FROM tasks
                     WHERE id = ?1 AND deleted_at IS NULL",
                    params![work_item_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            return Ok(PrPollStateOutcome {
                changed: false,
                prior_ci_state,
                merge_queue_state: prior_merge_queue_state.clone(),
                prior_merge_queue_state,
                head_observation_stale: true,
                head_observation_generation: Some(current),
            });
        }
        if before.is_some() {
            driver_allocation::sol_selection::observe_ci(
                &tx,
                work_item_id,
                input.pr_head_sha,
                input.ci_required_state,
            )?;
            family_outcomes::observe_ci(&tx, work_item_id, input.pr_head_sha, input.ci_required_state)?;
            family_outcomes::observe_green(
                &tx,
                work_item_id,
                input.pr_head_sha,
                input.ci_required_state,
                retain_known_poll_value(
                    before.as_ref().and_then(|row| row.pr_mergeable_state.as_deref()),
                    input.pr_mergeable_state,
                ),
                &now,
            )?;
            let observed_pr_head_ci = raw_pr_head_ci_state.unwrap_or(input.ci_required_state);
            ci_repair_outcomes::observe_ci(&tx, work_item_id, input.pr_head_sha, observed_pr_head_ci)?;
        }
        let prior_ci_state = before.as_ref().and_then(|row| row.ci_required_state.clone());
        let prior_mergeable = before.as_ref().and_then(|row| row.pr_mergeable_state.as_deref());
        let prior_merge_status = before.as_ref().and_then(|row| row.pr_merge_state_status.as_deref());
        let mergeable = retain_known_poll_value(prior_mergeable, input.pr_mergeable_state);
        let merge_status = input
            .pr_merge_state_status
            .map(|value| retain_known_poll_value(prior_merge_status, value))
            .or(prior_merge_status);
        let prior_merge_queue_state: Option<String> = tx
            .query_row(
                "SELECT merge_queue_state FROM tasks
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        // Always stamp the poll timestamp so operators can observe that sweeps
        // are running even when CI/review/merge-queue state is unchanged (e.g. a
        // PR that stays CONFLICTING for an extended period). Without this,
        // pr_state_polled_at freezes the moment the state stabilises, making it
        // impossible to distinguish a frozen poller from an actively-polling one.
        // `pr_status_observed_at` is stamped alongside it here (the poller
        // side of that column's two writers — see
        // `set_pr_status_observation` for the worker-refresh side); unlike
        // `pr_state_polled_at`, it is not exclusively a poller liveness
        // signal, so a worker refresh is allowed to advance it too.
        tx.execute(
            "UPDATE tasks SET pr_state_polled_at = ?2, pr_status_observed_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        // Only write state columns (and count as changed) when CI state/detail
        // (outstanding check names shrink as checks finish while CI stays
        // in_progress), review state, merge-queue state, or merge-queue detail
        // (position/enqueued-at, which ticks every sweep while queued) differs
        // from what's already stored. COALESCE treats NULL as distinct from any
        // non-empty string, so the first probe after migration always fires the
        // event.
        //
        // `preserve` (`?8`) short-circuits both the merge-queue SET clauses
        // (via CASE, so the stored value passes through unchanged) and the
        // merge-queue arms of the changed-check, so a preserved row's
        // `changed` outcome reflects only CI/review movement.
        // The local merge request owns the card while conflicts are being
        // resolved. After it stops, its explanation is kept only while GitHub
        // reports nothing (or while the engine is still turning auto-merge
        // off); a live GitHub queue/auto-merge state is shown as it is.
        let (resolving, stopped_explanation, disarm_pending): (bool, bool, bool) = tx
            .query_row(
                "SELECT COALESCE(merge_queue_state = 'resolving_conflicts', 0),
                        CASE WHEN json_valid(merge_queue_detail)
                             THEN COALESCE(json_extract(merge_queue_detail, '$.source') IN ('conflict_resolution', 'ci_merge_rebase', 'ci_repair'), 0)
                             ELSE 0 END,
                        EXISTS(SELECT 1 FROM github_merge_intents
                               WHERE work_item_id = tasks.id AND status = 'disarm_pending')
                 FROM tasks WHERE id = ?1",
                [work_item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .unwrap_or((false, false, false));
        let conflict_merge =
            resolving || (stopped_explanation && (input.merge_queue_state.is_none() || disarm_pending));
        let preserve = input.preserve_merge_queue_state || conflict_merge;
        let changed = tx.execute(
            "UPDATE tasks
             SET ci_required_state      = ?2,
                 review_required_state  = ?3,
                 ci_required_detail     = ?4,
                 review_required_detail = ?5,
                 merge_queue_state      = CASE WHEN ?8 THEN merge_queue_state ELSE ?6 END,
                 merge_queue_detail     = CASE WHEN ?8 THEN merge_queue_detail ELSE ?7 END,
                 pr_mergeable_state     = ?9,
                 pr_merge_state_status  = ?10,
                 pr_head_sha            = ?11,
                 ci_observed_head_sha   = ?11,
                 pr_updated_at          = COALESCE(?12, pr_updated_at)
             WHERE id = ?1
               AND deleted_at IS NULL
               AND (COALESCE(ci_required_state, '') != ?2
                    OR COALESCE(review_required_state, '') != ?3
                    OR COALESCE(ci_required_detail, '') != COALESCE(?4, '')
                    OR (NOT ?8 AND (COALESCE(merge_queue_state, '') != COALESCE(?6, '')
                                    OR COALESCE(merge_queue_detail, '') != COALESCE(?7, '')))
                    OR COALESCE(pr_mergeable_state, '') != ?9
                    OR COALESCE(pr_merge_state_status, '') != COALESCE(?10, '')
                    OR COALESCE(pr_head_sha, '') != COALESCE(?11, '')
                    OR COALESCE(ci_observed_head_sha, '') != COALESCE(?11, '')
                    OR COALESCE(pr_updated_at, '') != COALESCE(?12, pr_updated_at, ''))",
            params![
                work_item_id,
                input.ci_required_state,
                input.review_required_state,
                input.ci_required_detail,
                input.review_required_detail,
                input.merge_queue_state,
                input.merge_queue_detail,
                preserve,
                mergeable,
                merge_status,
                input.pr_head_sha,
                input.pr_updated_at,
            ],
        )?;
        use crate::merge_intent_continuation::reconcile_ci_budget_on_pr_poll;
        use crate::merge_intent_decision::reconcile_head_move_in_tx;
        let intent_changed =
            reconcile_ci_budget_on_pr_poll(&tx, work_item_id, input.pr_head_sha, input.ci_required_state)?;
        let mut pending = PendingEvents::new();
        let _ = reconcile_head_move_in_tx(&tx, Some(&mut pending), work_item_id, input.pr_head_sha)?;
        let conflict_dequeue_cleared = input.pr_mergeable_state == "mergeable"
            && crate::merge_blocking::reconcile_conflict_dequeue(&tx, work_item_id)?;
        // `merge_flow_event` is the merge-flow subscriber itself writing the
        // probe it just reconciled; re-emitting a merge-flow poll event would
        // self-trigger a redundant probe when no attempt row was created (for
        // example when automatic maintenance is turned off).
        if input.caller != MERGE_FLOW_EVENT_CALLER {
            stage_merge_flow_poll_events(
                &tx,
                &mut pending,
                work_item_id,
                before.as_ref(),
                mergeable,
                Some(input.ci_required_state),
                input.pr_head_sha,
            )?;
        }
        let post_generation: Option<i64> = tx
            .query_row(
                "SELECT pr_head_observation_generation FROM tasks
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?;
        commit_and_publish(tx, pending, self.event_bus())?;
        if changed > 0
            && (prior_ci_state.as_deref() != Some(input.ci_required_state)
                || prior_mergeable != Some(mergeable)
                || prior_merge_status != merge_status)
        {
            tracing::info!(
                work_item_id,
                pr_url = ?before.as_ref().and_then(|row| row.pr_url.as_deref()),
                caller = input.caller,
                old_ci_required_state = ?prior_ci_state,
                new_ci_required_state = input.ci_required_state,
                old_pr_mergeable_state = ?prior_mergeable,
                new_pr_mergeable_state = mergeable,
                old_pr_merge_state_status = ?prior_merge_status,
                new_pr_merge_state_status = ?merge_status,
                "PR poll state changed",
            );
        }
        // What the row holds now: the stored value when either caller or the
        // conflict-resolution merge request preserved it, else the probe's.
        let merge_queue_state = match (before.is_some(), preserve) {
            (false, _) => None,
            (true, true) => prior_merge_queue_state.clone(),
            (true, false) => input.merge_queue_state.map(str::to_owned),
        };
        Ok(PrPollStateOutcome {
            changed: changed > 0 || intent_changed || conflict_dequeue_cleared,
            prior_ci_state,
            prior_merge_queue_state,
            merge_queue_state,
            head_observation_stale: false,
            head_observation_generation: post_generation,
        })
    }

    /// The newest head observed for `pr_url` on any live task bound to it.
    pub fn latest_observed_pr_head(&self, pr_url: &str) -> Result<Option<String>> {
        self.query_opt(
            "SELECT pr_head_sha FROM tasks
             WHERE pr_url = ?1 AND deleted_at IS NULL AND COALESCE(pr_head_sha, '') != ''
             ORDER BY CAST(pr_status_observed_at AS INTEGER) DESC LIMIT 1",
            [pr_url],
            |row| row.get(0),
        )
        .context("reading the latest observed PR head")
    }

    /// The PR-status snapshot backing `boss pr status` (`app::pr_status`):
    /// exactly the columns the merge poller already wrote for this task's
    /// PR, as of its last probe — no GitHub call. Returns `Ok(None)` only
    /// when the row itself is gone (deleted); a task with no PR yet, or one
    /// the poller hasn't probed, comes back with every field `None` except
    /// `pr_url` if set.
    pub fn get_pr_status_snapshot(&self, work_item_id: &str) -> Result<Option<PrStatusSnapshot>> {
        self.query_opt(
            "SELECT pr_url, pr_mergeable_state, pr_merge_state_status, pr_head_sha, pr_status_observed_at
             FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id],
            |row| {
                Ok(PrStatusSnapshot {
                    pr_url: row.get(0)?,
                    mergeable: row.get(1)?,
                    merge_state_status: row.get(2)?,
                    head_sha: row.get(3)?,
                    observed_at: row.get(4)?,
                })
            },
        )
        .context("reading pr status snapshot")
    }

    /// Persist a fresh `boss pr status --refresh` observation directly from
    /// a live `MergeProbe::probe` result, bypassing the CI/review/merge-queue
    /// bookkeeping [`Self::update_task_pr_poll_state`] otherwise couples to
    /// the same write — a refresh is a single bounded on-demand mergeability
    /// check, not a full sweep pass. Always writes `pr_mergeable_state` and
    /// `pr_status_observed_at` (no changed-guard): a caller that paid for a
    /// live `gh` round trip wants the row to reflect it unconditionally.
    /// `merge_state_status` / `head_sha` are `COALESCE`d against the stored
    /// value instead of overwritten outright — the probe that reaches this
    /// call is always `Open` (callers must gate on `PrLifecycleState::Open`
    /// before calling), but GitHub can still omit either individual field on
    /// a given response, and a missing field must not blank a previously
    /// known-good one.
    ///
    /// Deliberately does NOT touch `pr_state_polled_at` — that column stays
    /// the merge poller's own liveness diagnostic (see
    /// `update_task_pr_poll_state`'s doc comment); a worker refresh advancing
    /// it would make a wedged poller look alive. `pr_status_observed_at` is
    /// the shared "last observed by anyone" timestamp both writers stamp.
    ///
    /// Returns `true` when the write moved any column the board's Review
    /// classification reads (`pr_mergeable_state`, `ci_required_state`) or
    /// the merge poller's changed-guard compares against
    /// (`pr_merge_state_status`, `pr_head_sha`). The caller must then publish
    /// a work invalidation itself: nothing else will. The merge poller's next
    /// sweep diffs its probe against the row this call just wrote, so a
    /// refresh that already stored what the sweep would have stored makes
    /// that sweep report "unchanged" and publish nothing — the board would
    /// keep showing the card where the last published state put it until the
    /// next product-topic invalidation triggers a tree refetch (for example
    /// under Pending with `pr_mergeable_state = "unknown"`) while the engine
    /// itself classifies the row as Ready.
    pub fn set_pr_status_observation(
        &self,
        work_item_id: &str,
        mergeable_state: &str,
        merge_state_status: Option<&str>,
        head_sha: Option<&str>,
        observed_at: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = read_pr_observation_columns(&tx, work_item_id)?;
        let mergeable_state = retain_known_poll_value(
            before.as_ref().and_then(|row| row.pr_mergeable_state.as_deref()),
            mergeable_state,
        );
        let merge_state_status = merge_state_status.map(|value| {
            retain_known_poll_value(
                before.as_ref().and_then(|row| row.pr_merge_state_status.as_deref()),
                value,
            )
        });
        tx.execute(
            "UPDATE tasks
             SET pr_mergeable_state    = ?2,
                 pr_merge_state_status = COALESCE(?3, pr_merge_state_status),
                 -- CI is only polled in full sweeps, so a snapshot recorded for
                 -- the previous head says nothing about a new one: drop it
                 -- until the next poll reports CI for the new head.
                 ci_required_state     = CASE WHEN ?4 IS NOT NULL AND ?4 != COALESCE(pr_head_sha, '')
                                              THEN NULL ELSE ci_required_state END,
                 pr_head_sha           = COALESCE(?4, pr_head_sha),
                 pr_status_observed_at = ?5
             WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id, mergeable_state, merge_state_status, head_sha, observed_at],
        )?;
        let after = read_pr_observation_columns(&tx, work_item_id)?;
        let mut pending = PendingEvents::new();
        stage_merge_flow_poll_events(
            &tx,
            &mut pending,
            work_item_id,
            before.as_ref(),
            mergeable_state,
            after.as_ref().and_then(|row| row.ci_required_state.as_deref()),
            head_sha,
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(before != after)
    }

    /// Write the Merging-UI columns for `work_item_id` directly — the
    /// Trunk-owned counterpart to [`Self::update_task_pr_poll_state`],
    /// whose `preserve_merge_queue_state` gate deliberately keeps the
    /// GitHub probe off these two columns for a `trunk_queue` product.
    ///
    /// Two callers: `app::review::handle_trunk_queue_merge`'s optimistic
    /// write right after a successful `submitPullRequest`, and the Trunk
    /// queue poller on every observation (including the `NULL, NULL`
    /// Review snap-back when an entry leaves the queue).
    ///
    /// Returns whether the stored pair actually moved. The poller re-derives
    /// identical JSON on most sweeps, and the macOS app is push-only — so
    /// without this the poller would either publish a `work_item_changed`
    /// per PR per 15 s regardless of news, or have to re-read the row
    /// itself to tell. Does not stamp `updated_at`, consistent with
    /// `update_task_pr_poll_state` also leaving it alone.
    pub fn set_task_merge_queue_state(
        &self,
        work_item_id: &str,
        merge_queue_state: Option<&str>,
        merge_queue_detail: Option<&str>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        // `IS NOT` (not `<>`) so a NULL on either side compares as a value:
        // `NULL <> 'queued'` is NULL, i.e. not true, which would silently
        // swallow the very first write and the snap-back back to NULL.
        let changed = conn.execute(
            "UPDATE tasks SET merge_queue_state = ?2, merge_queue_detail = ?3 \
             WHERE id = ?1 AND deleted_at IS NULL \
               AND (merge_queue_state IS NOT ?2 OR merge_queue_detail IS NOT ?3)",
            params![work_item_id, merge_queue_state, merge_queue_detail],
        )?;
        Ok(changed > 0)
    }

    /// The currently stored `merge_queue_detail` blob for `work_item_id`,
    /// if any.
    ///
    /// Used by the Trunk queue poller to seed a fresh write's
    /// `section_order` from the value the last renumbering pass settled
    /// on, rather than a provisional one derived fresh from this probe's
    /// raw queue position — which, whenever the real Trunk queue has any
    /// non-Boss-tracked member ahead of a tracked one, differs from the
    /// renumbered value and would otherwise be immediately overwritten
    /// (and republished) again every single pass.
    pub fn get_task_merge_queue_detail(&self, work_item_id: &str) -> Result<Option<String>> {
        let detail = self
            .query_opt(
                "SELECT merge_queue_detail FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, Option<String>>(0),
            )?
            .flatten();
        Ok(detail)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Return `(review_cycle, last_reviewed_sha)` for `task_id`.
    ///
    /// `review_cycle` is the number of `pr_review` passes that have completed
    /// for this task's PR. `last_reviewed_sha` is the PR HEAD SHA recorded at
    /// the end of the most recent pass, or `None` if no pass has completed yet.
    ///
    /// Used by the cycle-bound check in `boss_engine::completion::WorkerCompletionHandler`
    /// before enqueuing a new `pr_review` execution.
    pub fn get_task_review_cycle_state(&self, task_id: &str) -> Result<(i64, Option<String>)> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT review_cycle, last_reviewed_sha FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .with_context(|| format!("unknown task: {task_id}"))
    }

    /// Atomically increment `review_cycle` by 1 and set `last_reviewed_sha`.
    ///
    /// Called from `boss_engine::completion::WorkerCompletionHandler::finalize_pr_review_pass`
    /// after a `pr_review` execution completes, regardless of whether a
    /// revision was warranted. A missing or empty `last_reviewed_sha` records
    /// `NULL` (the reviewer could not determine the HEAD SHA).
    /// The cycle state is shared by a task and its revisions.
    pub fn increment_task_review_cycle(&self, task_id: &str, last_reviewed_sha: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE tasks
             SET review_cycle      = review_cycle + 1,
                 last_reviewed_sha = ?2,
                 updated_at        = ?3
             WHERE id = ?1
               AND deleted_at IS NULL",
            params![task_id, last_reviewed_sha.filter(|s| !s.is_empty()), now_string(),],
        )?;
        if rows == 0 {
            bail!("unknown or deleted task: {task_id}");
        }
        Ok(())
    }

    /// Resolve the task id whose `review_cycle` / `last_reviewed_sha`
    /// columns should record a completed reviewer pass triggered by
    /// `task_id`'s completion.
    ///
    /// For a `revision` task, walks to the chain root (the task that owns
    /// the PR the revision pushes commits onto) and returns *its* id
    /// instead. Each revision is a brand-new task row, so tracking cycle
    /// state on the revision itself would silently reset the cycle-bound
    /// (`max_review_cycles`) and no-op-skip gates to zero on every single
    /// revision — defeating both once revisions can trigger reviews of
    /// their own. Bookkeeping instead accumulates on one persistent row
    /// across the whole chain, mirroring how the chain root is already the
    /// source of truth for `pr_url` (see [`Self::get_revision_chain_root_pr_url`]).
    ///
    /// Returns `task_id` unchanged for a non-revision task, or when the
    /// chain root can't be resolved (broken parent link — fails open so a
    /// data anomaly degrades to "count from zero" rather than an error).
    pub fn review_cycle_root_id(&self, task_id: &str) -> String {
        let Ok(conn) = self.connect() else {
            return task_id.to_owned();
        };
        match query_task(&conn, task_id) {
            Ok(Some(t)) if t.kind == TaskKind::Revision => get_chain_root_task(&conn, task_id)
                .ok()
                .flatten()
                .map(|root| root.id)
                .unwrap_or_else(|| task_id.to_owned()),
            _ => task_id.to_owned(),
        }
    }
}

#[cfg(test)]
#[path = "pr_flow_tests.rs"]
mod tests;
