//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;
use crate::recovery::RecoverySource;

impl WorkerCompletionHandler {
    /// Periodic fallback for the merge poller. Re-runs PR detection
    /// against `execution_id` and transitions the work item on a
    /// `Fresh` / `Merged` result, but stays QUIET on the no-PR /
    /// stale-PR / detector-failure branches — the on-Stop probe
    /// queueing and `worker_awaiting_pr` publish only make sense as a
    /// one-shot response to a Stop event. A 60s poller calling
    /// `on_stop` would (a) spam the worker's probe FIFO with
    /// duplicate "push your branch" messages every minute and
    /// (b) publish a steady stream of `worker_awaiting_pr` events
    /// while the worker sat idle. `recheck_for_pr` exists so the
    /// poller can drive the success path without the side effects.
    ///
    /// Closes the missed-PR-open window: if the on-Stop hook fired
    /// before GitHub's `commits/{sha}/pulls` index caught up with a
    /// freshly-created PR (the typical 7-second window observed in
    /// PR #415), this sweep picks the chore up on the next pass and
    /// completes the `active → in_review` transition.
    pub async fn recheck_for_pr(&self, execution_id: &str) -> StopOutcome {
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(_) => return StopOutcome::UnknownExecution,
        };
        if !execution.status.is_live() {
            return StopOutcome::AlreadyTerminal;
        }
        // Declaration recovery owns refused runs, including after the cooldown:
        // it re-probes GitHub and fails a PR that has since merged into a
        // non-default base. Poller passes must neither re-query nor move the
        // recovery deadline; they report the parked refusal so the sweep
        // labels the run as awaiting a retarget, not a missed PR.
        let parked = self
            .pr_base_refusal_next_check
            .lock()
            .expect("pr-base-refusal park map poisoned")
            .get(execution_id)
            .cloned();
        if let Some(park) = parked
            && (std::time::Instant::now() < park.until
                || matches!(self.work_db.execution_run_done_outcome(execution_id), Ok(Some(_))))
        {
            return StopOutcome::PrBaseRefused {
                pr_url: park.pr_url,
                detail: park.detail,
            };
        }
        // Reviewer executions never open a PR; skip the
        // PR-detection recheck entirely. The reviewer's Stop path already
        // drives its resolution via finalize_pr_review_pass.
        if execution.kind == ExecutionKind::PrReview {
            return StopOutcome::AlreadyTerminal;
        }
        if let Some(outcome) = self.hold_for_expired_wait(execution_id) {
            return outcome;
        }
        // PR publication is progress, not completion: an accepted wait must
        // hold before proposal, staged-URL, or SHA-delta inference can close us.
        if self.feature_flags.is_enabled("completion_respects_declared_wait")
            && let Some(outcome) =
                self.hold_for_declared_wait(&execution, self.resolve_bound_pr_url(&execution).as_deref())
        {
            return outcome;
        }

        // Proposal-first read, mirroring `on_stop_inner`. Matters even more
        // for this poller sweep than for Stop: the staging cache is
        // in-memory, so an engine restart between the worker's push and its
        // own Stop loses a hook-captured URL entirely, while the
        // `pr_created` proposal row is durable and still readable on the
        // next sweep.
        let pr_created_proposals_first = self.feature_flags.worker_terminal_policy().pr_created;
        let (proposed_pr_url, pr_created_proposal_row_existed) = if pr_created_proposals_first {
            self.pr_created_from_proposal(&execution).await
        } else {
            (None, false)
        };
        // A stamped delivery must use the same verified report requirement
        // at submission, Stop, and poller recovery, including revisions.
        // Recheck holds no lock of its own: go through the locked declaration
        // finalizer so a crash-recovered conflict revision retires its
        // attempt instead of failing the execution and leaving the ledger row
        // pending for an AlreadyTerminal submission retry.
        if proposed_pr_url.is_none()
            && self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
            && matches!(
                self.work_db.execution_run_done_outcome(execution_id),
                Ok(Some(boss_protocol::RunDoneOutcome::Delivered))
            )
        {
            return on_heap(|| self.finalize_declared_run_done(execution_id, boss_protocol::RunDoneOutcome::Delivered))
                .await;
        }

        if let Some(proposed_pr_url) = proposed_pr_url {
            // A verified declared PR is the progress the produce-a-PR
            // fingerprint exists to detect. Retire that cycle before any
            // deferral or finalization, matching the staged-URL arm.
            self.retire_produce_pr_nudge(execution_id);
            // As with the staged-URL arm below, a merge-poller sweep must
            // not turn a revision's mid-turn push into implicit completion.
            if execution.kind == ExecutionKind::RevisionImplementation
                && self.should_defer_proposal_pr_recheck(execution_id)
            {
                tracing::info!(
                    execution_id,
                    pr_url = %proposed_pr_url,
                    "pr-recheck: proposal PR URL present for a mid-turn revision; retaining it \
                     for the worker's own Stop boundary before finalization",
                );
                return StopOutcome::AwaitingInput;
            }
            // The declaration remains required for a primary (non-revision)
            // execution: a declared PR URL is evidence the PR exists, never
            // that the worker declared the run over. Mirrors
            // `on_stop_inner`'s identical proposal-arm gate and the staged-URL
            // arm below.
            if execution.kind != ExecutionKind::RevisionImplementation
                && !self.primary_staged_url_may_finalize(
                    execution_id,
                    &proposed_pr_url,
                    crate::recovery::RecoverySource::Poller,
                )
            {
                tracing::info!(
                    execution_id,
                    pr_url = %proposed_pr_url,
                    "pr-recheck: pr_created proposal URL present but no `delivered` run_done \
                     declaration yet; declaration remains required — deferring proposal \
                     finalization",
                );
                return self
                    .await_run_done_declaration(&execution, &proposed_pr_url, false)
                    .await;
            }
            tracing::info!(
                execution_id,
                pr_url = %proposed_pr_url,
                "pr-recheck: using PR URL from pr_created worker-proposal row; skipping the staging \
                 cache / cold-reconstruction ladder",
            );
            let staged_outcome = self
                .finalize_automatic_pr_transition(
                    execution_id,
                    proposed_pr_url,
                    WorkerPrCompletionTarget::InReview,
                    PR_CREATED_PROPOSAL_RECHECK_SOURCE,
                )
                .await;
            return staged_outcome;
        }
        // A remote worker writes this artifact on its own host; collect it
        // before reading so the primary channel remains usable after restart.
        let _ = self
            .collect_remote_structured_output(&execution, crate::structured_output::StructuredOutputKind::PrUrl)
            .await;
        // Primary channel mirror: the structured-output PR-URL artifact. It
        // matters even more here than on Stop — the staging cache is
        // in-memory, so an engine restart between the worker's push and its
        // Stop loses a hook-captured URL entirely, while the artifact is on
        // disk and still readable on the next sweep.
        self.stage_pr_url_from_artifact(&execution);

        // A URL observed through `gh pr view|list|edit` is useful binding
        // evidence, but it is not evidence that this execution published or
        // pushed work. Scope that restriction to the staged-URL finalization
        // arm only — an unarmed entry must not disable the SHA-delta gate or
        // the cold-path branch detector, which recover a revision pushed via
        // `jj git push` without URL re-arming and an engine restart that lost
        // the in-memory cache after a missed `gh pr create`.
        let staged_armed = self
            .staged_pr_urls
            .get_entry(execution_id)
            .is_none_or(|entry| entry.finalization_armed);

        // Then: if the PostToolUse dispatcher already captured this
        // execution's PR URL from the worker's hook stream, verify it before
        // trusting it. Layer-2 defence-in-depth: verify the staged PR's
        // headRefName matches this execution's expected branch — a mismatch
        // means the URL was captured from an unrelated Bash invocation (e.g.
        // reading a chore description that referenced an old PR number) and
        // must be discarded. For primary implementations the URL is the
        // completed deliverable, so recheck finalizes directly and skips the
        // detector.
        //
        // Revisions are different: their prompt deliberately keeps PR
        // description reconciliation and findings-status reporting
        // worker-owned after the push. A staged URL proves only that the PR
        // exists, not that those judgment-bearing steps ran. The staged arm
        // therefore finalizes a revision unless its worker is observed
        // `Working` within `staged_pr_mid_turn_defer_secs` of `staged_at`
        // (see `should_defer_staged_pr_recheck`), in which case recheck
        // defers to the worker's own driver-resolved Stop boundary instead
        // of turning a push (or even `gh pr view`) into an implicit
        // completion signal.
        if staged_armed
            && let Some(staged_url) = self
                .verified_staged_pr_url(execution_id, &execution, "pr-recheck")
                .await
        {
            // A verified staged PR is the progress the produce-a-PR
            // fingerprint exists to detect. Retire that cycle before any
            // deferral or finalization so a later `recheck_background_nudge`
            // cannot replay a stale `no_pr` intent.
            self.retire_produce_pr_nudge(execution_id);
            if execution.kind == ExecutionKind::RevisionImplementation
                && self.should_defer_staged_pr_recheck(execution_id)
            {
                tracing::info!(
                    execution_id,
                    pr_url = %staged_url,
                    "pr-recheck: staged PR URL present for a mid-turn revision; retaining it \
                     for the worker's own Stop boundary before finalization",
                );
                return StopOutcome::AwaitingInput;
            }
            // The declaration remains required (design doc, "Run
            // completion") for a primary (non-revision) execution: a
            // captured/verified PR URL is evidence the PR exists, never
            // that the worker declared the run over. Mirrors
            // `on_stop_inner`'s identical primary-arm gate — without it, an
            // undeclared run that Stop correctly held/asked/parked would
            // finalize anyway on the poller's next pass. Scoped to
            // non-revision executions to match `on_stop_inner`, which gates
            // a revision's staged-URL arm through the contribution gate
            // instead (see the `RevisionImplementation` branch above this
            // arm in `on_stop_inner`).
            if execution.kind != ExecutionKind::RevisionImplementation
                && !self.primary_staged_url_may_finalize(
                    execution_id,
                    &staged_url,
                    crate::recovery::RecoverySource::Poller,
                )
            {
                tracing::info!(
                    execution_id,
                    pr_url = %staged_url,
                    "pr-recheck: staged PR URL present but no `delivered` run_done declaration \
                     yet; declaration remains required — deferring staged finalization",
                );
                return self.await_run_done_declaration(&execution, &staged_url, false).await;
            }
            tracing::info!(
                execution_id,
                pr_url = %staged_url,
                "pr-recheck: using PR URL captured from worker hook stream (primary path); skipping detector",
            );
            PR_URL_CAPTURE_PRIMARY_HIT.inc(&self.metrics);
            let staged_outcome = self
                .finalize_automatic_pr_transition(
                    execution_id,
                    staged_url,
                    WorkerPrCompletionTarget::InReview,
                    "pr_recheck_staged",
                )
                .await;
            self.record_pr_created_fallback_after_success(
                &execution,
                "pr_recheck_staged",
                pr_created_proposal_row_existed,
                &staged_outcome,
            );
            return staged_outcome;
        }
        if !staged_armed {
            tracing::debug!(
                execution_id,
                "pr-recheck: bound PR URL lacks publish/push evidence; \
                 skipping staged finalization and falling through to recovery paths",
            );
        }

        // Turn-loop gate mirror (AI #6): the merge-poller's recheck sweep
        // is intended for live workers whose staged URL was missed, so it
        // applies the same predicate `on_stop_inner` does — see
        // [`super::worker_owns_turn_loop`]. Keeping the two spelled
        // identically is what stops the poller's candidate query from
        // reaching a row the Stop path would have refused.
        if !super::worker_owns_turn_loop(&execution) {
            tracing::debug!(
                execution_id,
                status = %execution.status,
                kind = %execution.kind,
                "pr-recheck: skipping fallback — execution does not own a live worker turn loop",
            );
            return StopOutcome::RunningNoStagedPr;
        }

        // SHA-delta gate: for executions with a bound PR URL — either the
        // task's own `pr_url` (chore resume) or `execution.pr_url` for
        // `revision_implementation` tasks (which never open their own PR but
        // push commits to the parent PR) — check whether the bound PR's HEAD
        // SHA moved since the last Stop boundary.
        //
        // This is the primary recovery path for `revision_implementation`
        // executions: the cold-path branch-keyed detector always returns None
        // for revisions because they have no branch of their own. The SHA-delta
        // gate is therefore the only fallback that can advance a revision from
        // `active` to `in_review` when `on_stop_inner` failed transiently.
        //
        // For `revision_implementation` executions the `Contributed` arm uses
        // `revision_stop_contributed_head` (stamped by `on_stop_inner` when it
        // confirmed the revision's own push) as the finalization gate:
        //
        // - `head_now == revision_stop_contributed_head` → transient on_stop_inner
        //   failure recovery: the revision pushed this exact head, on_stop_inner attempted finalization
        //   but failed transiently; retry now.
        // - `head_now != revision_stop_contributed_head` (including NULL) → the
        //   current head has no matching Stop attribution; defer without
        //   mutating the baseline.
        //
        // Non-revision executions (chore resumes) finalize unconditionally on
        // `Contributed`. `NoContribution` is exempt from all of the above — the
        // metadata-only CI-fix path (issue #1252) has its own separate gate.
        match self.evaluate_sha_delta_gate(execution_id, &execution).await {
            ShaDeltaGateOutcome::Contributed { pr_url, head_now }
                if execution.kind == ExecutionKind::RevisionImplementation =>
            {
                let committed_head = self
                    .work_db
                    .get_revision_stop_contributed_head(execution_id)
                    .unwrap_or(None);
                if committed_head.as_deref() == Some(head_now.as_str()) {
                    // Transient on_stop_inner failure recovery: on_stop_inner confirmed
                    // this head was the revision's own push; finalize now.
                    tracing::info!(
                        execution_id,
                        pr_url = %pr_url,
                        head_now = %head_now,
                        "pr-recheck: revision_stop_contributed_head matches current head — \
                         finalising (transient on_stop_inner failure recovery)",
                    );
                    let sha_outcome = self
                        .finalize_automatic_pr_transition(
                            execution_id,
                            pr_url,
                            WorkerPrCompletionTarget::InReview,
                            "pr_recheck_sha_delta",
                        )
                        .await;
                    self.record_pr_created_fallback_after_success(
                        &execution,
                        "pr_recheck_sha_delta",
                        pr_created_proposal_row_existed,
                        &sha_outcome,
                    );
                    return sha_outcome;
                }
                // Head moved but revision_stop_contributed_head doesn't
                // match (or was never set). This could be a genuine
                // parent-worker push — OR the revision's own worker is
                // still actively running and simply hasn't reached its own
                // Stop boundary yet: `execution.status` is `waiting_human`
                // for the worker's ENTIRE session, not just once it goes
                // idle (PaneSpawnRunner sets it at pane spawn), so this
                // periodic sweep can land between the worker's push and its
                // own Stop event. Do NOT mutate `pr_head_before` here —
                // 2026-07-14 incident (exec_18c2124d2f06d768_106d):
                // a poller sweep raced a live worker's in-flight push,
                // absorbed the just-pushed head as the new baseline here,
                // and when the worker's own on_stop ran moments later its
                // SHA-delta gate saw head_now == pr_head_before and
                // produced a false NoContribution — stranding the revision
                // in `active` forever, since no future delta could ever be
                // observed again. Only `on_stop_inner`'s own
                // already_stop_seen-gated absorption is trustworthy: it
                // runs at a turn boundary the worker itself just crossed.
                // Leave the baseline untouched and defer to the worker's
                // own next Stop; a genuinely dead/abandoned revision with
                // no worker left to Stop is a liveness question for a
                // different reconciler, not this sweep.
                tracing::debug!(
                    execution_id,
                    pr_url = %pr_url,
                    head_now = %head_now,
                    committed_head = ?committed_head,
                    "pr-recheck: revision Contributed unattributed — deferring to the worker's \
                     own Stop boundary rather than absorbing a possibly-in-flight push as baseline",
                );
                return StopOutcome::AwaitingInput;
            }
            ShaDeltaGateOutcome::Contributed { pr_url, head_now: _ } => {
                tracing::info!(
                    execution_id,
                    pr_url = %pr_url,
                    "pr-recheck: SHA-delta gate: bound PR head moved since last Stop — \
                     finalising without cold-path detector",
                );
                let sha_outcome = self
                    .finalize_automatic_pr_transition(
                        execution_id,
                        pr_url,
                        WorkerPrCompletionTarget::InReview,
                        "pr_recheck_sha_delta",
                    )
                    .await;
                self.record_pr_created_fallback_after_success(
                    &execution,
                    "pr_recheck_sha_delta",
                    pr_created_proposal_row_existed,
                    &sha_outcome,
                );
                return sha_outcome;
            }
            ShaDeltaGateOutcome::NoContribution { pr_url, head_now: _ } => {
                // Bound PR did not advance during this run. For most resumes
                // the cold-path detector below returns quietly for revisions
                // and the next sweep retries, waiting for a push that moves
                // the head.
                //
                // The one exception is a legitimate PR-metadata-only CI fix
                // (issue #1252): a revision that repaired a PR-description
                // validator with `gh pr edit --body` makes no commit, so the
                // head never moves and CI can go green *after* the worker
                // stopped — past the last Stop event, so `on_stop` can no
                // longer finalize it. The merge poller is the only path that
                // can. But — unlike the rolled-back #1262 gate — we do NOT
                // infer "done" from "head unchanged + CI green": that race
                // reaped live and dead workers alike. We finalize ONLY when
                // `on_stop` already stamped the positive-evidence marker
                // (a real Stop boundary observed an operator-visible PR-body
                // delta) AND CI is now green. A dead/cut-off worker never
                // reaches a clean Stop, so it never carries the marker and is
                // never finalized here — it falls through and is surfaced /
                // re-dispatched by the normal incomplete-execution paths.
                if execution.kind == ExecutionKind::RevisionImplementation
                    && self
                        .work_db
                        .execution_metadata_fix_confirmed(execution_id)
                        .unwrap_or(false)
                    && let Some(outcome) = self
                        .finalize_metadata_only_revision_if_ready(execution_id, &pr_url, "pr_recheck_metadata")
                        .await
                {
                    return outcome;
                }
            }
            ShaDeltaGateOutcome::Inapplicable => {
                // No bound PR or snapshot unavailable — fall through to the
                // cold-path branch-keyed detector.
            }
        }

        // Feature-flag gate mirror (AI #5): the merge-poller's sweep
        // runs on the same cold-path fallback `on_stop_inner` does,
        // so the human's debug-pane toggle must take effect here too.
        if !self.feature_flags.is_enabled("detect_pr_cold_fallback") {
            tracing::debug!(
                execution_id,
                "pr-recheck: detect_pr_cold_fallback flag is OFF — skipping fallback",
            );
            return StopOutcome::FallbackDisabledByFlag;
        }

        // A `revision_implementation` execution pushes to the CHAIN ROOT's
        // existing branch, never one derived from its own execution id —
        // the branch-keyed cold-path detector below can structurally never
        // find a match for it (`query_pr_by_branch_suffix` scans up to the
        // 100-PR API cap looking for a branch that can never exist). Every
        // inconclusive sweep landed here and burned that futile scan before
        // reaching the exact same `AwaitingInput` outcome a quiet skip
        // reaches directly (2026-07-14 incident,
        // exec_18c2124d2f06d768_106d — the poller looped this scan every
        // sweep until an unrelated recovery path noticed the PR had
        // merged). Skip straight to that outcome instead.
        if execution.kind == ExecutionKind::RevisionImplementation {
            tracing::debug!(
                execution_id,
                "pr-recheck: skipping branch-keyed cold-path detector for a revision — it can \
                 never match a branch of its own; awaiting the worker's next Stop",
            );
            return StopOutcome::AwaitingInput;
        }

        let expected_branch = expected_branch_name(
            &execution.id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        );
        PR_URL_CAPTURE_RECONSTRUCTION_HIT.inc(&self.metrics);
        let pr_status = match self
            .pr_detector
            .detect_pr(&execution.repo_remote_url, &expected_branch)
            .await
        {
            Ok(value) => value,
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    expected_branch = %expected_branch,
                    ?err,
                    "pr-recheck: detector failed; will retry next sweep"
                );
                PR_URL_CAPTURE_RECONSTRUCTION_FAILED.inc(&self.metrics);
                return StopOutcome::DetectorFailed;
            }
        };
        let (pr_url, target) = match pr_status {
            PrStatus::None | PrStatus::Closed { .. } => {
                // A worker that already declared `delivered` while GitHub was
                // unreachable (the declaration stayed stamped, the execution
                // live) must not park quietly now that GitHub answered "no
                // PR": re-enter the declaration path, which fails visibly
                // with the branch and the rejected URLs.
                if matches!(
                    self.work_db.execution_run_done_outcome(execution_id),
                    Ok(Some(boss_protocol::RunDoneOutcome::Delivered))
                ) {
                    return self.finalize_declared_delivery(&execution).await;
                }
                // Quiet return — no probes, no awaiting-input publish.
                return StopOutcome::AwaitingInput;
            }
            PrStatus::Stale { url, reason } => return StopOutcome::StalePr { pr_url: url, reason },
            PrStatus::EmptyDiff { url } => return StopOutcome::EmptyDiffPr { pr_url: url },
            PrStatus::Fresh { url } => (url, WorkerPrCompletionTarget::InReview),
            PrStatus::Merged { url } => (url, WorkerPrCompletionTarget::Done),
        };
        let outcome = self
            .finalize_automatic_pr_transition(execution_id, pr_url, target, "pr_recheck")
            .await;
        self.record_pr_created_fallback_after_success(
            &execution,
            "pr_recheck",
            pr_created_proposal_row_existed,
            &outcome,
        );
        outcome
    }

    /// True when the staged-URL recheck must not finalize yet: a revision
    /// worker is actually mid-turn and the staged entry remains within the
    /// bounded deferral horizon. Execution status cannot make this distinction
    /// because it does not separate a parked pane from a mid-tool-call worker.
    ///
    /// When no live registry is wired or its slot has gone away, recheck keeps
    /// the historical finalize-immediately behavior. The same is true after
    /// the horizon expires, so a pushed worker that never reaches Stop cannot
    /// leave the execution active forever.
    pub(super) fn should_defer_staged_pr_recheck(&self, execution_id: &str) -> bool {
        if !self.observed_mid_turn(execution_id) {
            return false;
        }
        let Some(entry) = self.staged_pr_urls.get_entry(execution_id) else {
            return false;
        };
        let horizon = std::time::Duration::from_secs(self.staged_pr_mid_turn_defer_secs.max(0) as u64);
        entry.staged_at.elapsed() < horizon
    }

    /// True when a merge-poller proposal-arm recheck must not finalize a
    /// revision yet: the worker is observed mid-turn and the newest Applied
    /// `pr_created` row is still inside the shared deferral horizon, measured
    /// from the row's `created_at`. Unlike [`Self::should_defer_staged_pr_recheck`],
    /// this does not consult the in-memory staging cache — an empty cache
    /// after an engine restart is exactly the case the durable proposal arm
    /// exists to recover, so deferral has to key on the durable row.
    pub(super) fn should_defer_proposal_pr_recheck(&self, execution_id: &str) -> bool {
        if !self.observed_mid_turn(execution_id) {
            return false;
        }
        let horizon_secs = self.staged_pr_mid_turn_defer_secs.max(0);
        if horizon_secs == 0 {
            return false;
        }
        let Ok(proposals) = self
            .work_db
            .list_worker_proposals_for_execution(execution_id, ProposalKind::PrCreated)
        else {
            return false;
        };
        let Some(applied) = proposals.iter().find(|p| p.state == ProposalState::Applied) else {
            return false;
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let Some(created_epoch) = boss_engine_utils::iso8601::parse_stored_timestamp(&applied.created_at) else {
            return false;
        };
        now.saturating_sub(created_epoch) < horizon_secs
    }

    /// PR-detection recheck for a terminal execution (status
    /// `abandoned`, `completed`, or `failed`) whose task is still
    /// `active` with no `pr_url`. This is the Bug B recovery path for
    /// the double-spawn race: exec_A is abandoned by the orphan sweep,
    /// exec_A's pane later pushes a PR, and the on-Stop hook returns
    /// `AlreadyTerminal` because exec_A is already in a terminal status.
    ///
    /// Unlike [`Self::recheck_for_pr`] this method does **not** gate on
    /// execution status and does **not** call
    /// `record_worker_pr_completion` (which requires `running` /
    /// `waiting_human`). Instead, on a `Fresh` PR detection, it calls
    /// [`WorkDb::bind_pr_to_active_task_from_terminal_execution`] to
    /// advance only the task row.
    pub async fn recheck_for_pr_late(&self, candidate: &crate::work::LatePrCandidate) -> StopOutcome {
        let expected_branch = expected_branch_name(
            &candidate.execution_id,
            &candidate.branch_naming,
            candidate.worker_branch_prefix.as_deref(),
        );
        let pr_status = match self
            .pr_detector
            .detect_pr(&candidate.repo_remote_url, &expected_branch)
            .await
        {
            Ok(value) => value,
            Err(err) => {
                tracing::debug!(
                    execution_id = %candidate.execution_id,
                    expected_branch = %expected_branch,
                    ?err,
                    "pr-recheck-late: detector failed; will retry next sweep"
                );
                return StopOutcome::DetectorFailed;
            }
        };
        let pr_url = match &pr_status {
            PrStatus::None | PrStatus::Closed { .. } => return StopOutcome::AwaitingInput,
            PrStatus::Stale { url, reason } => {
                return StopOutcome::StalePr {
                    pr_url: url.clone(),
                    reason: reason.clone(),
                };
            }
            PrStatus::EmptyDiff { url } => return StopOutcome::EmptyDiffPr { pr_url: url.clone() },
            PrStatus::Fresh { url } | PrStatus::Merged { url } => url.clone(),
        };
        use boss_engine_storage_values::attention_kinds::PR_BASE_REFUSED;
        let merged = matches!(pr_status, PrStatus::Merged { .. });
        // A new bind of an open PR on a non-default base parks for a retarget.
        // A new bind of a PR already merged into a non-default base cannot be
        // retargeted: file a `pr_merged_unsupported_base` attention and leave
        // the work unbound. Closed-unmerged PRs never reach this arm. Late
        // recovery candidates are always terminal executions, so there is no
        // live execution to fail here; an already-recorded row for this PR
        // skips the base probe so a repeat pass does not re-log or re-file.
        if merged && self.already_recorded_merged_unsupported_base(&candidate.work_item_id, &pr_url) {
            tracing::info!(
                execution_id = %candidate.execution_id,
                work_item_id = %candidate.work_item_id,
                pr_url = %pr_url,
                "pr-recheck-late: merged unsupported-base refusal already recorded; skipping re-probe",
            );
            return StopOutcome::MergedUnsupportedBaseRefused {
                pr_url,
                detail: "already recorded merged unsupported-base refusal".into(),
            };
        }
        match crate::work::bounded_base_verdict(
            Arc::clone(&self.pr_state_checker),
            &pr_url,
            crate::work::PR_QUERY_TIMEOUT,
        )
        .await
        {
            Ok(crate::work::PrBaseVerdict::DefaultBranch) => {
                if let Err(err) = self
                    .work_db
                    .resolve_external_tracker_attention(&candidate.work_item_id, PR_BASE_REFUSED)
                {
                    tracing::warn!(?err, "late PR recovery: could not clear base refusal");
                }
            }
            Ok(crate::work::PrBaseVerdict::NotChecked) => {}
            Ok(crate::work::PrBaseVerdict::Refused(reason)) if merged => {
                let execution = match self.work_db.get_execution(&candidate.execution_id) {
                    Ok(execution) => execution,
                    Err(err) => {
                        tracing::error!(
                            execution_id = %candidate.execution_id,
                            ?err,
                            "pr-recheck-late: execution lookup failed while refusing a merged non-default base"
                        );
                        return StopOutcome::DbError;
                    }
                };
                return self
                    .refuse_merged_unsupported_base(&execution, &pr_url, &reason, "pr_recheck_late")
                    .await;
            }
            Ok(crate::work::PrBaseVerdict::Refused(reason)) => {
                let detail = format!("{pr_url}: {reason}. Retarget the PR before binding it.");
                tracing::info!(
                    execution_id = %candidate.execution_id,
                    work_item_id = %candidate.work_item_id,
                    pr_url = %pr_url,
                    %reason,
                    "pr-recheck-late: PR does not target the default branch; leaving the task unbound",
                );
                let body = format!("{pr_url}: {reason}");
                // Avoid re-raising and republishing an unchanged refusal each sweep.
                // The abandoned-branch sweep owns the same condition once it files
                // `abandoned_branch_no_pr` for this PR; do not raise a second card.
                let already_raised = self
                    .work_db
                    .list_attention_items_for_work_item(&candidate.work_item_id)
                    .map(|items| {
                        items.iter().any(|item| {
                            item.status == "open"
                                && ((item.kind == PR_BASE_REFUSED && item.body_markdown == body)
                                    || (item.kind == boss_engine_storage_values::attention_kinds::ATTENTION_KIND_ABANDONED_BRANCH_NO_PR
                                        && item.body_markdown.contains(&format!("{pr_url}:"))))
                        })
                    })
                    .unwrap_or(false);
                if !already_raised {
                    match self.work_db.upsert_work_item_attention(
                        &candidate.work_item_id,
                        PR_BASE_REFUSED,
                        "PR must target the default branch",
                        &body,
                    ) {
                        Ok(_) => {
                            if let Ok(item) = self.work_db.get_work_item(&candidate.work_item_id) {
                                self.publisher
                                    .publish_work_item_changed(
                                        item.product_id(),
                                        &candidate.work_item_id,
                                        PR_BASE_REFUSED,
                                    )
                                    .await;
                            }
                        }
                        Err(err) => tracing::warn!(?err, "late PR recovery: could not record base refusal"),
                    }
                }
                return StopOutcome::PrBaseRefused { pr_url, detail };
            }
            result => {
                tracing::debug!(
                    execution_id = %candidate.execution_id,
                    ?result,
                    "pr-recheck-late: PR base check unavailable; will retry next sweep"
                );
                return StopOutcome::DetectorFailed;
            }
        }
        let outcome = match self
            .work_db
            .bind_pr_to_active_task_from_terminal_execution(&candidate.work_item_id, &pr_url)
        {
            Ok(true) => {
                tracing::info!(
                    execution_id = %candidate.execution_id,
                    work_item_id = %candidate.work_item_id,
                    pr_url = %pr_url,
                    "pr-recheck-late: bound late PR to active task (double-spawn recovery)",
                );
                StopOutcome::PrDetected { pr_url }
            }
            Ok(false) => StopOutcome::AlreadyTerminal,
            Err(err) => {
                tracing::error!(
                    execution_id = %candidate.execution_id,
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "pr-recheck-late: DB update failed"
                );
                StopOutcome::DbError
            }
        };
        // This sweep still finalizes through the cold `detect_pr` ladder; it
        // never uses a `pr_created` proposal as the URL source the way
        // `on_stop_inner` and `recheck_for_pr` do. It runs for a TERMINAL
        // execution recovering a task-row-only bind (see this method's doc),
        // a narrower shape than the live-execution finalization the proposal
        // read is designed to short-circuit. The fallback counter is still
        // this seam's exit criterion for deleting the legacy ladder, so an
        // uncounted finalization here would under-report. Look up whether a
        // `pr_created` row exists so the recorded reason matches the row,
        // even though this sweep does not read the proposal for a URL.
        if let Ok(execution) = self.work_db.get_execution(&candidate.execution_id) {
            let row_existed = self
                .work_db
                .list_worker_proposals_for_execution(&candidate.execution_id, ProposalKind::PrCreated)
                .map(|rows| !rows.is_empty())
                .unwrap_or(false);
            self.record_pr_created_fallback_after_success(&execution, "pr_recheck_late", row_existed, &outcome);
        }
        if let StopOutcome::PrDetected { pr_url } | StopOutcome::PrMerged { pr_url } = &outcome {
            self.record_binding_repair_transition(
                RecoverySource::LateSweep,
                &candidate.execution_id,
                &candidate.work_item_id,
                pr_url,
            );
        }
        outcome
    }
}
