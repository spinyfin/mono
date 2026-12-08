//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only for the shared types —
//! see [`super`] for the handler struct, shared types, traits, and free
//! helpers this module reaches via `use super::*`.
//!
//! ## Why this module exists
//!
//! `run_done` used to be a signal: `apply_run_done`
//! (`crate::work::proposal_apply`) stamped `run_done_declared_at` /
//! `run_done_outcome` on the execution row and returned — nothing re-entered
//! the completion path. The declaration was then read later as one conjunct
//! of the satisfied-deliverable gate's health-alone arm
//! (`WorkerCompletionHandler::evaluate_satisfied_deliverable_on_stop`), and
//! only for a run with a bound PR. A worker could declare completion
//! successfully, have that declaration applied, and still never finalize:
//! nothing guarantees another Stop boundary ever arrives to read the stamp.
//! Two executions did exactly that in one night, holding worker slots and
//! cube leases until a human killed them.
//!
//! [`WorkerCompletionHandler::finalize_declared_run_done`] is the fix, and it
//! is the same fix `review_report` / `review_verdict` acceptance already
//! applies (`app::proposals::handle_submit_proposal`'s
//! `finalize_reporting_member` block): the declaration IS the completion
//! signal for delivered/blocked outcomes, applied synchronously at submit.
//! No-op declarations wait for the driver terminal boundary: only then has
//! the driver drained abandoned commands and made command evidence authoritative.
//!
//! ## The two rules this module is built around
//!
//! **No GitHub call may hold the termination path open indefinitely.** Both
//! production incidents were a worker's declaration applying cleanly and the
//! *next* thing that had to happen — a `gh` fetch inside the Stop-boundary
//! satisfied-deliverable gate — failing or hanging. Moving the declaration
//! off the Stop boundary and onto the submission path only fixes that if the
//! submission path cannot block on GitHub for long.
//!
//! A primary implementation's `delivered` declaration binds only a PR whose
//! head identifies a primary execution of the same work item. Prefer the
//! current execution's branch over predecessors when both are staged.
//! The post-hoc audit cannot be relied on to catch a wrong URL: it returns
//! early without a nudge baseline snapshot, which only a small fraction of
//! primary implementations have. Binding
//! whatever publish-armed URL the hook stream staged would bind a follow-up's
//! *origin* PR (already merged), echoed by its publish command ahead of the
//! new PR's URL, instead of the PR it just opened (flunge, 2026-10-05; mono,
//! 2026-10-13): the reviewer then fails on the merged PR and the real PR is
//! never reviewed.
//!
//! Both rules hold at once because the branch check is **bounded**, and a
//! miss never falls back to an unverified URL:
//!
//! - Resolving the PR a `delivered` declaration binds to
//!   ([`WorkerCompletionHandler::resolve_declared_pr_url`]) first reads
//!   already-stored state and verifies primary bindings by head branch
//!   (revisions retain their chain-root lookup). With no verified bound PR it runs the same Layer-2
//!   branch check the Stop boundary uses
//!   ([`WorkerCompletionHandler::verified_staged_pr_url`]) over every staged
//!   candidate, then the branch-keyed detector — each under
//!   [`DECLARED_DELIVERY_NETWORK_BUDGET`]. The capture-time verification the
//!   hook dispatcher spawns usually leaves the staged entry already verified,
//!   so branch verification can reuse that cache; lifecycle state is read
//!   fresh before deciding between review, completion, and refusal.
//! - A timeout or transient `gh` failure binds nothing and leaves the
//!   execution live with its declaration stamped; the Stop boundary and the
//!   merge-poller recheck — both network-capable, both honouring the stamp —
//!   finalize it once GitHub answers. A definitive "no PR on this branch"
//!   fails the run visibly, naming the branch and the URLs it rejected.
//! - The actual termination writes
//!   ([`crate::work::WorkDb::record_worker_pr_completion`],
//!   [`WorkerCompletionHandler::finalize_no_op_completion`],
//!   [`WorkerCompletionHandler::finalize_worker_failure`]) and the teardown
//!   sequence ([`WorkerCompletionHandler::finish_worker_teardown`]) touch
//!   only the local DB, the pane, the driver's local workspace state, and
//!   the `cube` CLI (a local subprocess, not GitHub).
//!
//! The post-hoc audit
//! ([`WorkerCompletionHandler::spawn_declared_delivery_audit`]) remains as
//! a second line, spawned after the execution is already terminal and torn
//! down, so a slow or failing GitHub call can delay a flagged attention item,
//! never a slot release. A declaration the audit contradicts does not
//! un-terminalize anything; it only files
//! [`crate::RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND`] for a human.
//!
//! ## What still runs at a Stop boundary
//!
//! This module does not touch the satisfied-deliverable gate, the run-done
//! backstop (`crate::run_done_backstop`), or the SHA-delta gate — all three
//! stay exactly as designed, in `completion::metadata_gate` /
//! `completion::stop`. They matter for:
//!
//! - a run that crashes between `apply_run_done` committing and this
//!   module's finalize call returning. Submission finalizes regardless of
//!   response delivery, so acknowledgement loss is not a recovery boundary;
//! - a run that never calls `boss propose done` at all — the backstop's
//!   hold/ask sequence ends in a visible failure for those attempts.

use super::*;
use crate::pr_metadata_followup::PrMetadataFollowupDecision;
use boss_github::pr_url::same_pr;
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorQuestionStatus};

/// Upper bound on each GitHub call the `delivered` resolver makes inline
/// (the staged-candidate branch check and the branch-keyed detector). On
/// expiry the resolver reports [`DeclaredPrResolution::Transient`] and the
/// execution is left live for the network-capable Stop / recheck paths — it
/// never binds an unverified URL to make the deadline.
pub(crate) const DECLARED_DELIVERY_NETWORK_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// Refusal returned synchronously when a live run submits `done --outcome delivered`
/// under `proposal_only_pr_reports` and `refuse_delivered_without_pr_report`
/// without an applied `pr-created` proposal.
pub const MISSING_PR_CREATED_REPORT_REFUSAL: &str = "this execution has no applied pr-created proposal, so `done --outcome delivered` was refused and the run is still live. Publish and verify the PR, then run `boss propose pr-created --url <PR URL>`, then run the same `boss propose done --outcome delivered` command again.";

/// What [`WorkerCompletionHandler::resolve_declared_pr_url`] concluded about
/// the PR a `delivered` declaration may bind to.
#[derive(Debug)]
pub(super) enum DeclaredPrResolution {
    /// A PR whose head branch is this execution's own branch (or the
    /// already-bound PR for a resume / revision). `merged` mirrors
    /// [`PrStatus::Merged`]: the deliverable is done, not reviewable.
    Bound { pr_url: String, merged: bool },
    /// GitHub answered, but the PR targets a non-default branch.
    /// `merged` is true when that PR has already landed: it cannot be
    /// retargeted, so the caller fails the execution instead of parking.
    BaseRefused {
        pr_url: String,
        reason: String,
        merged: bool,
    },
    /// GitHub answered and there is definitively no PR on this execution's
    /// branch. `detail` names the branch, what the detector saw and which
    /// staged URLs were rejected; it becomes the row's visible failure.
    NoneFound { detail: String },
    /// The bound PR is closed without merging. A conflict-resolution
    /// revision treats this as moot (same as merged); other executions
    /// fail as if no PR could be bound.
    ClosedUnmerged { pr_url: String },
    /// GitHub could not be consulted (error or budget exhausted). Nothing is
    /// bound; the Stop boundary / merge-poller recheck retry with the
    /// declaration still stamped.
    Transient { detail: String },
}

fn needs_primary_head_for(
    work_db: &WorkDb,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    pr_url: &str,
) -> bool {
    feature_flags.is_enabled(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG)
        || work_db
            .draft_publication(pr_url)
            .ok()
            .flatten()
            .is_some_and(|row| row.published_at.is_none() && !row.manual)
}

impl WorkerCompletionHandler {
    /// Whether a primary execution's delivery must read the live PR head so
    /// draft publication knows which commit was delivered.
    fn needs_primary_head(&self, pr_url: &str) -> bool {
        needs_primary_head_for(&self.work_db, &self.feature_flags, pr_url)
    }

    /// Finalize delivered/blocked declarations at submit; defer no-op
    /// declarations until the driver terminal boundary. This is the
    /// counterpart to `on_stop`/`on_stop_inner` for every other completion
    /// path, but reached from `app::proposals::handle_submit_proposal`
    /// instead of a driver Stop hook. See the module doc for why every GitHub
    /// call here is bounded and why a miss never binds an unverified URL.
    ///
    /// `outcome` is the worker's own declared
    /// [`boss_protocol::RunDoneOutcome`] — already durably stamped onto the
    /// execution row by `apply_run_done` in the same transaction the caller
    /// awaited to commit before calling this.
    ///
    /// Returns [`StopOutcome::AlreadyTerminal`] when the execution is not
    /// live (already finalized by a racing path, or — in principle only,
    /// since attribution requires a registered live worker — never started).
    /// Idempotent: every underlying write re-checks liveness inside its own
    /// transaction, so a replayed call (the same idempotency key resubmitted
    /// after a crash between apply and this call) safely no-ops instead of
    /// double-tearing-down.
    ///
    /// Holds the same per-execution lock as the Stop boundary, so a worker
    /// turn-end arriving while this finalize is in flight waits for it and
    /// then runs against the resolved state instead of racing it.
    pub async fn finalize_declared_run_done(
        &self,
        execution_id: &str,
        outcome: boss_protocol::RunDoneOutcome,
    ) -> StopOutcome {
        let lock = self.boundary_lock(execution_id);
        let _boundary = lock.lock().await;
        let stop_outcome = self.finalize_declared_run_done_locked(execution_id, outcome).await;
        if let Ok(execution) = self.work_db.get_execution(execution_id)
            && matches!(
                execution.kind,
                ExecutionKind::RevisionImplementation | ExecutionKind::ConflictResolution
            )
        {
            crate::on_heap(|| self.finalize_conflict_resolution_attempt(&execution, &stop_outcome)).await;
        }
        stop_outcome
    }

    async fn finalize_declared_run_done_locked(
        &self,
        execution_id: &str,
        outcome: boss_protocol::RunDoneOutcome,
    ) -> StopOutcome {
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::error!(execution_id, ?err, "run_done finalize: execution lookup failed");
                return StopOutcome::DbError;
            }
        };
        if !execution.status.is_live() {
            return StopOutcome::AlreadyTerminal;
        }

        // A progression run holds no checkout and opens no PR, so there is nothing
        // to resolve or to wait for a driver boundary to verify: every outcome
        // finishes the run at submission, and `delivered` / `no-changes-needed`
        // never go looking for a PR. The disposition was recorded with the
        // declaration; this completes the run (and, when it asked, parks the item).
        if execution.kind == ExecutionKind::Progression {
            return self.finalize_progression_run(&execution, None, true).await;
        }

        match outcome {
            boss_protocol::RunDoneOutcome::NoChangesNeeded => {
                // Submission alone cannot authorize a no-op. A retry may finish
                // the exact applied declaration validated at the driver boundary.
                let declaration_id = match self.work_db.ready_no_op_declaration_id(execution_id) {
                    Ok(None) => return StopOutcome::AwaitingInput,
                    Err(err) => {
                        tracing::error!(execution_id, ?err, "no-op recovery: validation lookup failed");
                        return StopOutcome::DbError;
                    }
                    Ok(Some(id)) => id,
                };
                if let Some(refusal) = self.refuse_no_op_declaration(&execution) {
                    return self.nudge_refused_no_op(&execution, refusal).await;
                }
                let (contribution, attention) = self.declared_run_done_no_op_inputs(&execution);
                self.finalize_no_op_completion_retaining_declaration(
                    &execution,
                    &declaration_id,
                    contribution,
                    attention,
                )
                .await
            }
            boss_protocol::RunDoneOutcome::Delivered => self.finalize_declared_delivery(&execution).await,
            boss_protocol::RunDoneOutcome::Blocked => self.finalize_declared_blocked(&execution).await,
            boss_protocol::RunDoneOutcome::WaitingPrerequisites => {
                if self
                    .finalize_worker_failure_or_question(
                        &execution,
                        "Waiting for prerequisites",
                        None,
                        WorkerFailureBasis::DeclaredBlocked,
                    )
                    .await
                {
                    StopOutcome::WaitingPrerequisites
                } else {
                    StopOutcome::DbError
                }
            }
        }
    }

    /// Refuse `done --outcome delivered` at submission when a live run must
    /// report a PR under `proposal_only_pr_reports` (gated by
    /// `refuse_delivered_without_pr_report`) and has no applied `pr-created`
    /// proposal. Returns `None` when the submission should proceed, including
    /// when reading the run's proposals fails (leaving
    /// [`Self::resolve_declared_pr_url`] to preserve its existing
    /// [`DeclaredPrResolution::Transient`] handling).
    pub fn delivered_without_pr_report_refusal(
        &self,
        execution_id: &str,
        outcome: boss_protocol::RunDoneOutcome,
    ) -> Option<String> {
        if outcome != boss_protocol::RunDoneOutcome::Delivered
            || !self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
            || !self
                .feature_flags
                .is_enabled(boss_feature_flags::REFUSE_DELIVERED_WITHOUT_PR_REPORT_FLAG)
        {
            return None;
        }
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "run_done pre-check: failed to read execution; deferring to finalize path",
                );
                return None;
            }
        };
        if !execution.status.is_live() || execution.kind == ExecutionKind::Progression {
            return None;
        }
        let report = match self.applied_pr_created_report(&execution) {
            Ok((report, _)) => report,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "run_done pre-check: could not read this execution's PR proposals; \
                     deferring to existing transient handling",
                );
                return None;
            }
        };
        if report.is_some() {
            return None;
        }
        if self.non_publishing_ci_retrigger(&execution) && self.resolve_bound_pr_url(&execution).is_some() {
            return None;
        }
        if matches!(
            self.classify_pr_metadata_followup(&execution),
            PrMetadataFollowupDecision::DescriptionOnly
        ) {
            return None;
        }
        Some(MISSING_PR_CREATED_REPORT_REFUSAL.to_owned())
    }

    /// Resolve the PR a `delivered` declaration binds to. Normal protocol mode
    /// requires this execution's applied, association-verified PR proposal.
    /// Non-publishing `ci_remediation` retrigger runs have no PR to report and
    /// bind the parent work item's existing PR instead.
    /// Runtime rollback retains the following fallback order:
    ///
    /// 1. The task/chore's own bound PR ([`Self::resolve_bound_pr_url`]:
    ///    `task.pr_url`, or `execution.pr_url` / the chain-root lookup for a
    ///    revision), with branch verification for primary executions.
    /// 2. A **branch-verified** staged candidate: the hook-stream staging
    ///    cache (a *publish-armed* `PostToolUse` `gh pr create` / `cube pr
    ///    create|update` hit) plus the structured-output PR-URL artifact the
    ///    worker wrote, passed through [`Self::verified_staged_pr_url`]. The
    ///    capture-time verification the hook dispatcher spawns usually has
    ///    already marked the entry verified, in which case this is an
    ///    in-memory read; otherwise it is one bounded `gh` call per
    ///    candidate.
    /// 3. The branch-keyed detector ([`PrDetector::detect_pr`] on
    ///    [`expected_branch_name`]) — the durable pointer the engine itself
    ///    created. One bounded `gh` call.
    ///
    /// A staged or artifact URL is never trusted on its own. The post-hoc
    /// audit ([`Self::spawn_declared_delivery_audit`]) cannot catch a wrong
    /// URL: it returns early without a nudge baseline snapshot, stamped for
    /// only a small fraction of primary implementations. A follow-up's origin
    /// PR, echoed in the publish command's output ahead of the new PR's URL,
    /// would bind unopposed and the real PR would never be reviewed (flunge,
    /// 2026-10-05; mono, 2026-10-13).
    ///
    /// Every network step is wrapped in [`DECLARED_DELIVERY_NETWORK_BUDGET`].
    /// A timeout or transient failure yields
    /// [`DeclaredPrResolution::Transient`]: the declaration stays stamped,
    /// the execution stays live, and the Stop boundary / merge-poller recheck
    /// — both network-capable and both honouring the stamped declaration —
    /// finalize it. That keeps the module's rule that a GitHub hang can never
    /// hold a slot indefinitely, without binding anything unverified.
    async fn resolve_declared_pr_url(
        &self,
        execution: &crate::work::WorkExecution,
        allow_detector_closed_unmerged: bool,
    ) -> DeclaredPrResolution {
        if self.feature_flags.worker_terminal_policy().proposal_only_pr_reports {
            let (report, _) = match self.applied_pr_created_report(execution) {
                Ok(report) => report,
                Err(err) => {
                    return DeclaredPrResolution::Transient {
                        detail: format!("could not read this execution's PR proposals: {err}"),
                    };
                }
            };
            let Some(url) = report else {
                // Retrigger `ci_remediation` runs publish nothing: the brief is
                // to re-run the build and mark-retriggered. The bound PR is the
                // parent already in review, not a report this execution must make.
                if self.non_publishing_ci_retrigger(execution)
                    && let Some(url) = self.resolve_bound_pr_url(execution)
                {
                    return self.resolve_verified_pr_state(execution, url).await;
                }
                return DeclaredPrResolution::NoneFound {
                    detail: "this execution has no applied pr-created proposal. Publish and verify the PR, then run boss propose pr-created --url <PR URL> before declaring delivered.".to_owned(),
                };
            };
            return match tokio::time::timeout(
                DECLARED_DELIVERY_NETWORK_BUDGET,
                self.check_pr_url_deliverable(execution, &url, "declared proposal delivery"),
            )
            .await
            {
                Ok(PrUrlDeliverable::Associated { .. }) => self.resolve_verified_pr_state(execution, url).await,
                Ok(PrUrlDeliverable::Unassociated) => DeclaredPrResolution::NoneFound {
                    detail: format!(
                        "the applied pr-created proposal for {url} does not belong to this execution's work item"
                    ),
                },
                Ok(PrUrlDeliverable::Undecided) | Err(_) => DeclaredPrResolution::Transient {
                    detail: format!(
                        "could not verify association of the applied pr-created proposal for {url}; legacy reports cannot authorize delivery"
                    ),
                },
            };
        }
        let mut transient_detail: Option<String> = None;
        let stored_url = self.resolve_bound_pr_url(execution);
        if let Some(url) = stored_url.clone() {
            if execution.kind == ExecutionKind::RevisionImplementation {
                return self.resolve_verified_pr_state(execution, url).await;
            }
            let branches = self.work_item_branches(execution);
            if let (Ok(slug), Some(number)) = (parse_repo_slug(&execution.repo_remote_url), pr_number_from_url(&url)) {
                match tokio::time::timeout(
                    DECLARED_DELIVERY_NETWORK_BUDGET,
                    self.branch_verifier.fetch_pr_head_ref(&slug, number),
                )
                .await
                {
                    Ok(Ok(head)) if head_identifies_any_branch(&head, &branches) => {
                        return self.resolve_verified_pr_state(execution, url).await;
                    }
                    Ok(Ok(_)) => {}
                    _ => transient_detail = Some(format!("could not verify stored PR {url}")),
                }
            }
        }
        self.stage_pr_url_from_artifact(execution);
        let mut candidates_before = self.staged_pr_urls.candidates(&execution.id);
        if let Some(url) = stored_url {
            candidates_before.push(url);
        }
        let staged_armed = self
            .staged_pr_urls
            .get_entry(&execution.id)
            .is_some_and(|entry| entry.finalization_armed);
        if staged_armed {
            match tokio::time::timeout(
                DECLARED_DELIVERY_NETWORK_BUDGET,
                self.verified_staged_pr_url(&execution.id, execution, "run_done"),
            )
            .await
            {
                Ok(Some(url)) => {
                    return self.resolve_verified_pr_state(execution, url).await;
                }
                Ok(None) => {
                    // Candidates that survived are transient failures the next
                    // pass should retry; an empty cache means every candidate
                    // definitively failed the branch check.
                    if !self.staged_pr_urls.candidates(&execution.id).is_empty() {
                        transient_detail =
                            Some("branch verification of the staged PR URL(s) failed transiently".to_owned());
                    }
                }
                Err(_) => {
                    transient_detail = Some(format!(
                        "branch verification of the staged PR URL(s) did not finish within {}s",
                        DECLARED_DELIVERY_NETWORK_BUDGET.as_secs()
                    ));
                }
            }
        }
        let expected_branch = expected_branch_name(
            &execution.id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        );
        let detected = tokio::time::timeout(
            DECLARED_DELIVERY_NETWORK_BUDGET,
            self.pr_detector.detect_pr(&execution.repo_remote_url, &expected_branch),
        )
        .await;
        let rejected = if candidates_before.is_empty() {
            "The worker's hook stream and structured-output artifact carried no PR URL.".to_owned()
        } else {
            format!(
                "Stored or staged PR URL(s) that could not be verified on this execution's branch: {}.",
                candidates_before.join(", ")
            )
        };
        match detected {
            Ok(Ok(PrStatus::Fresh { url })) => self.resolve_declared_pr_base(execution, url, false).await,
            Ok(Ok(PrStatus::Merged { url })) => self.resolve_declared_pr_base(execution, url, true).await,
            Ok(Ok(PrStatus::Closed { url })) if allow_detector_closed_unmerged => {
                if let Some(detail) = transient_detail {
                    return DeclaredPrResolution::Transient { detail };
                }
                DeclaredPrResolution::ClosedUnmerged { pr_url: url }
            }
            Ok(Ok(
                status @ (PrStatus::None
                | PrStatus::Closed { .. }
                | PrStatus::Stale { .. }
                | PrStatus::EmptyDiff { .. }),
            )) => {
                if let Some(detail) = transient_detail {
                    return DeclaredPrResolution::Transient { detail };
                }
                let detector_says = match status {
                    PrStatus::None => "no PR has that branch as its head".to_owned(),
                    PrStatus::Closed { url } => format!("the PR on that branch, {url}, is closed without merging"),
                    PrStatus::Stale { url, reason } => format!("the PR on that branch, {url}, is stale ({reason})"),
                    PrStatus::EmptyDiff { url } => format!("the PR on that branch, {url}, has an empty diff"),
                    PrStatus::Fresh { .. } | PrStatus::Merged { .. } => unreachable!("matched above"),
                };
                DeclaredPrResolution::NoneFound {
                    detail: format!(
                        "no PR could be bound from this execution's own branch `{expected_branch}`: \
                         {detector_says}. {rejected} The engine binds a PR only when its head branch is \
                         the execution's branch; URLs in the brief, provenance or PR body text are never \
                         used."
                    ),
                }
            }
            Ok(Err(err)) => DeclaredPrResolution::Transient {
                detail: format!("branch-keyed PR detection for `{expected_branch}` failed: {err:#}"),
            },
            Err(_) => DeclaredPrResolution::Transient {
                detail: format!(
                    "branch-keyed PR detection for `{expected_branch}` did not finish within {}s",
                    DECLARED_DELIVERY_NETWORK_BUDGET.as_secs()
                ),
            },
        }
    }

    /// Branch identity is already verified; read lifecycle fresh because a
    /// capture-time branch cache cannot certify that a PR is still open.
    pub(super) async fn resolve_verified_pr_state(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: String,
    ) -> DeclaredPrResolution {
        let checker = Arc::clone(&self.pr_state_checker);
        let url = pr_url.clone();
        let check = tokio::task::spawn_blocking(move || checker.check(&url));
        match tokio::time::timeout(DECLARED_DELIVERY_NETWORK_BUDGET, check).await {
            Ok(Ok(Ok(crate::work::PrOpenState::Open))) => self.resolve_declared_pr_base(execution, pr_url, false).await,
            Ok(Ok(Ok(crate::work::PrOpenState::Merged))) => {
                self.resolve_declared_pr_base(execution, pr_url, true).await
            }
            Ok(Ok(Ok(crate::work::PrOpenState::ClosedUnmerged))) => DeclaredPrResolution::ClosedUnmerged { pr_url },
            result => DeclaredPrResolution::Transient {
                detail: format!("could not determine state of PR {pr_url}: {result:?}"),
            },
        }
    }

    async fn resolve_declared_pr_base(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: String,
        merged: bool,
    ) -> DeclaredPrResolution {
        // Revisions and already-bound PRs are not new binds, so the
        // default-branch policy does not apply. A new bind of a merged PR
        // still has to target the default branch: merging into another
        // branch is not delivery.
        if !self.binds_new_pr(execution, &pr_url) {
            return DeclaredPrResolution::Bound { pr_url, merged };
        }
        match crate::work::bounded_base_verdict(
            Arc::clone(&self.pr_state_checker),
            &pr_url,
            DECLARED_DELIVERY_NETWORK_BUDGET,
        )
        .await
        {
            Ok(crate::work::PrBaseVerdict::Refused(reason)) => {
                return DeclaredPrResolution::BaseRefused { pr_url, reason, merged };
            }
            Ok(_) => {}
            Err(err) => {
                return DeclaredPrResolution::Transient {
                    detail: format!("could not verify base of PR {pr_url}: {err}"),
                };
            }
        }
        DeclaredPrResolution::Bound { pr_url, merged }
    }

    /// `delivered`: terminalize against the PR this execution opened
    /// ([`Self::resolve_declared_pr_url`]), or fail visibly via
    /// [`Self::finalize_declared_delivery_without_pr`] when there is none.
    ///
    /// Mirrors [`Self::finalize_pr_transition`]'s termination write and
    /// teardown exactly. The only inline network calls are the bounded
    /// branch check, branch-keyed detection, conflict-resolution mergeability
    /// verification, and the bounded read of the head it delivered
    /// ([`Self::delivered_revision_head`] for a revision,
    /// [`Self::fetch_pr_head_after`] for a primary run) — see
    /// the module doc. Every other network-touching step that function
    /// layers on top (reviewer-batch enqueue, doc-link detection) runs in
    /// [`Self::spawn_declared_delivery_post_effects`], the same best-effort,
    /// fire-and-forget background spawn [`Self::spawn_declared_delivery_audit`]
    /// already uses: the execution is already terminal and torn down by the
    /// time either task runs, so a slow or failing `gh` call can delay those
    /// side effects, never a slot release.
    pub(super) async fn finalize_declared_delivery(&self, execution: &crate::work::WorkExecution) -> StopOutcome {
        let declared_superseded_by = match self.work_db.execution_run_done_superseded_by(&execution.id) {
            Ok(superseded_by) => superseded_by,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "run_done finalize (delivered): failed to read superseded_by from declaration",
                );
                None
            }
        };
        let resolution = self
            .resolve_declared_pr_url(execution, declared_superseded_by.is_some())
            .await;
        let mut superseding_pr: Option<String> = None;
        let (pr_url, mut merged, mut closed_unmerged) = match resolution {
            DeclaredPrResolution::Bound { pr_url, merged } => {
                if !merged && declared_superseded_by.is_some() {
                    return self
                        .finalize_declared_delivery_without_pr(
                            execution,
                            &format!("PR {pr_url} is still open; close it before declaring it superseded"),
                        )
                        .await;
                }
                (pr_url, merged, false)
            }
            DeclaredPrResolution::BaseRefused { pr_url, reason, merged } => {
                if merged {
                    return self
                        .refuse_merged_unsupported_base(execution, &pr_url, &reason, "declared_delivery")
                        .await;
                }
                self.record_pr_base_refusal(execution, &pr_url, &reason).await;
                let detail = format!("{pr_url}: {reason}. Retarget the PR before completing delivery.");
                return StopOutcome::PrBaseRefused { pr_url, detail };
            }
            DeclaredPrResolution::ClosedUnmerged { pr_url } => {
                if let Some(raw) = declared_superseded_by.as_deref() {
                    match resolve_superseding_pr_url(raw, &execution.repo_remote_url, &pr_url) {
                        Ok(resolved) => {
                            match supersede_close_approval(&self.work_db, &execution.work_item_id, &pr_url, &resolved) {
                                SupersedeCloseApproval::Approved => {
                                    superseding_pr = Some(resolved);
                                    (pr_url, false, true)
                                }
                                SupersedeCloseApproval::Declined => {
                                    return self
                                    .finalize_declared_delivery_without_pr(
                                        execution,
                                        &format!(
                                            "PR {pr_url} is closed without merging and the owner declined treating it \
                                             as superseded by {resolved}"
                                        ),
                                    )
                                    .await;
                                }
                                SupersedeCloseApproval::Missing => {
                                    return self
                                        .finalize_declared_delivery_without_pr(
                                            execution,
                                            &format!(
                                                "PR {pr_url} is closed without merging and there is no recorded owner \
                                             approval to treat it as superseded by {resolved}"
                                            ),
                                        )
                                        .await;
                                }
                            }
                        }
                        Err(reason) => {
                            return self
                                .finalize_declared_delivery_without_pr(
                                    execution,
                                    &format!("PR {pr_url} is closed without merging; {reason}"),
                                )
                                .await;
                        }
                    }
                } else if self.is_merge_conflict_revision(execution) {
                    (pr_url, false, true)
                } else {
                    return self
                        .finalize_declared_delivery_without_pr(
                            execution,
                            &format!("PR {pr_url} is closed without merging"),
                        )
                        .await;
                }
            }
            DeclaredPrResolution::NoneFound { detail } => {
                if let Some(outcome) = crate::on_heap(|| {
                    self.try_complete_description_only_followup(execution, boss_protocol::RunDoneOutcome::Delivered)
                })
                .await
                {
                    return outcome;
                }
                return self.finalize_declared_delivery_without_pr(execution, &detail).await;
            }
            DeclaredPrResolution::Transient { detail } => {
                tracing::warn!(
                    execution_id = %execution.id,
                    %detail,
                    "run_done finalize (delivered): PR resolution inconclusive; leaving the execution live \
                     with its declaration stamped — the Stop boundary / merge-poller recheck will finalize it \
                     once GitHub answers",
                );
                return StopOutcome::DetectorFailed;
            }
        };
        if execution.kind != ExecutionKind::RevisionImplementation
            && let Some(conflict) = self.foreign_pr_binding_conflict(execution, &pr_url)
        {
            return self
                .refuse_foreign_pr_binding(execution, &pr_url, &conflict, "run_done")
                .await;
        }
        if let Some(outcome) = crate::on_heap(|| self.refuse_unedited_origin_on_mixed_delivery(execution)).await {
            return outcome;
        }

        // Successful resolution has already verified the base, or skipped it
        // for a merged, closed, or already-bound PR.
        self.resolve_pr_base_refusal_attention(&execution.id);

        let mut verified_head = None;
        if !merged && !closed_unmerged {
            match self.conflict_delivery_decision(execution, Some(&pr_url)).await {
                ConflictDeliveryDecision::Failed(outcome) | ConflictDeliveryDecision::Unsettled(outcome) => {
                    return outcome;
                }
                ConflictDeliveryDecision::Merged => merged = true,
                ConflictDeliveryDecision::ClosedUnmerged => closed_unmerged = true,
                ConflictDeliveryDecision::Proceed { verified_head: head } => verified_head = head,
            }
        }

        // The local completion write must preserve the same hold used by
        // Stop-triggered reviewer admission. Network-dependent refinement
        // and enqueue happen after teardown below. A PR that is already
        // merged is done, not reviewable — the same target the Stop path
        // uses for `PrStatus::Merged`.
        let reviewer_triggering = !merged
            && !closed_unmerged
            && (should_enqueue_reviewer_for_primary(&execution.kind)
                || (execution.kind == ExecutionKind::RevisionImplementation && self.enable_revision_triggered_reviews));
        let target = if merged {
            WorkerPrCompletionTarget::Done
        } else if closed_unmerged {
            WorkerPrCompletionTarget::DoneUnmerged
        } else if reviewer_triggering {
            WorkerPrCompletionTarget::PendingReview
        } else {
            WorkerPrCompletionTarget::InReview
        };

        // The commit GitHub confirmed this revision produced. The review hold
        // below is keyed on it, so it is recorded with the completion. See
        // `super::revision_review_hold`. A parked revision or one at the
        // review-cycle bound goes straight to `in_review` and takes no hold.
        let holds_revision_for_review = execution.kind == ExecutionKind::RevisionImplementation
            && matches!(target, WorkerPrCompletionTarget::PendingReview)
            && !review_skipped_before_hold(&self.work_db, &execution.work_item_id, self.max_review_cycles);
        let waits_for_ci = matches!(
            target,
            WorkerPrCompletionTarget::PendingReview | WorkerPrCompletionTarget::InReview
        ) && self.ci_continuation_applies(&execution.id, &pr_url);
        // Revisions and CI remediations read the commit the run is held for.
        // Primary kinds snapshot the current PR head when draft publication
        // needs it or when the delivery waits on CI: draft publication uses
        // that head when a push did not print one, and a durable CI hold is
        // keyed on the delivered head even when draft publication is off.
        let needs_primary_head = self.needs_primary_head(&pr_url);
        let delivered_head = if closed_unmerged {
            None
        } else if matches!(
            execution.kind,
            ExecutionKind::RevisionImplementation | ExecutionKind::CiRemediation
        ) {
            self.delivered_revision_head(execution, &pr_url, verified_head).await
        } else if needs_primary_head || waits_for_ci {
            self.fetch_pr_head_after(execution, &pr_url).await
        } else {
            None
        };
        // The hold is for one published head. With none to name, the run stays
        // live and the declared-delivery finalize retry asks again.
        if waits_for_ci && delivered_head.is_none() {
            tracing::warn!(
                execution_id = %execution.id,
                pr_url,
                "run_done finalize (delivered): no confirmed head to wait on CI for; retrying",
            );
            return StopOutcome::DbError;
        }
        let ci_acceptance = delivered_head
            .as_deref()
            .filter(|_| waits_for_ci)
            .map(|head| crate::work::CiAcceptance {
                head,
                review_pending: matches!(target, WorkerPrCompletionTarget::PendingReview),
            });
        // A revision hold is keyed on the delivered head, so a hold with no
        // head is one nothing can release: a delivery whose head cannot be
        // read fails visibly instead of taking it.
        if holds_revision_for_review && delivered_head.is_none() {
            return self.fail_delivery_with_unreadable_head(execution, &pr_url).await;
        }

        // Captured before `record_worker_pr_completion` nulls
        // `workspace_path` in the same transaction that terminalizes the
        // execution — this path owns driver teardown.
        let workspace_path = execution.workspace_path.clone();
        // The hold is released by the review of this head, so it is recorded
        // before the write that takes the hold, as the Stop boundary records
        // it before finalizing. A failed write retries with the declaration
        // still stamped.
        if holds_revision_for_review
            && let Some(head) = delivered_head.as_deref()
            && let Err(err) = self.work_db.set_revision_stop_contributed_head(&execution.id, head)
        {
            tracing::error!(
                execution_id = %execution.id,
                head,
                ?err,
                "run_done finalize (delivered): failed to record the head this revision is held for; \
                 leaving the execution live for the finalize retry",
            );
            return StopOutcome::DbError;
        }
        if !closed_unmerged && let Some(outcome) = self.stop_for_unplanned_breakdown_change(execution, &pr_url).await {
            return outcome;
        }
        // Marked before the terminalizing write — see `super::teardown`.
        let teardown = self.begin_teardown(&execution.id);
        let completion_result = if closed_unmerged && let Some(superseding) = superseding_pr.as_deref() {
            self.work_db.record_worker_pr_completion_with_extras(
                &execution.id,
                &pr_url,
                WorkerPrCompletionTarget::DoneUnmerged,
                crate::work::WorkerPrCompletionExtras::builder()
                    .superseded_by_pr(superseding)
                    .completion_source(boss_protocol::execution_completion_source::PROPOSAL)
                    .build(),
            )
        } else {
            self.work_db.record_worker_pr_completion_with_extras(
                &execution.id,
                &pr_url,
                target,
                crate::work::WorkerPrCompletionExtras::builder()
                    .maybe_pr_head_after(delivered_head.as_deref())
                    .maybe_ci_acceptance(ci_acceptance)
                    .completion_source(boss_protocol::execution_completion_source::PROPOSAL)
                    .build(),
            )
        };
        let completion = match completion_result {
            Ok(Some(completion)) => completion,
            Ok(None) => {
                self.spawn_ci_repair_bandaid_fill(execution, &pr_url);
                return StopOutcome::AlreadyTerminal;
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
                    "run_done finalize (delivered): failed to record PR completion",
                );
                return StopOutcome::DbError;
            }
        };
        self.reconcile_review_guide_source_for_execution(
            &execution.id,
            &pr_url,
            crate::work::PrSourceCaptureTrigger::Completion,
        );
        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        self.finish_worker_teardown(
            &execution.id,
            &completion.execution.work_item_id,
            completion.released_lease_id.as_deref(),
            workspace_path.as_deref().map(std::path::Path::new),
            "run_done_declared",
            teardown,
        )
        .await;
        let product_id = completion.work_item.product_id().to_string();
        let work_item_id = completion.execution.work_item_id.clone();
        self.publisher
            .publish(
                &completion.execution.id,
                &work_item_id,
                completion.execution.status.as_str(),
                "worker_run_done_delivered",
            )
            .await;
        self.publisher
            .publish_work_item_changed(&product_id, &work_item_id, "worker_run_done_delivered")
            .await;
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %work_item_id,
            pr_url = %pr_url,
            target = ?target,
            pr_head_before = execution.pr_head_before.as_deref().unwrap_or("(none recorded)"),
            pr_head_after = delivered_head.as_deref().unwrap_or("(unread)"),
            "run_done finalize: declared `delivered`, bound to a resolvable PR — terminalized at submit",
        );

        if completion.binding_mismatch {
            self.note_stale_merge_binding_mismatch(
                &completion.execution,
                work_item_pr_url(&completion.work_item),
                &pr_url,
                "run_done",
            )
            .await;
            merged = false;
        }

        if !(closed_unmerged && superseding_pr.is_some()) {
            self.spawn_declared_delivery_audit(execution, &work_item_id, &pr_url);
        }
        if merged {
            self.spawn_ci_repair_bandaid_fill(&completion.execution, &pr_url);
            return StopOutcome::PrMerged { pr_url };
        }
        if closed_unmerged || completion.binding_mismatch {
            return StopOutcome::PrDetected { pr_url };
        }
        self.spawn_declared_delivery_post_effects(&completion.execution, &work_item_id, &pr_url);

        StopOutcome::PrDetected { pr_url }
    }

    /// A delivery with no PR on this execution's own branch fails visibly.
    /// `reason` names what was looked for and what was rejected, so the row
    /// says why it is parked instead of silently showing no (or the wrong)
    /// PR. It uses the same atomic failure/teardown as a declared blocker.
    async fn finalize_declared_delivery_without_pr(
        &self,
        execution: &crate::work::WorkExecution,
        reason: &str,
    ) -> StopOutcome {
        if self.settles_runs_at_report_limit() {
            match self.work_db.pending_run_report_limit(&execution.id) {
                Ok(Some(limit)) => {
                    let detail = format!(
                        "Execution `{}` declared `boss propose done --outcome delivered`, but {reason} \
                         The run reached its limit of completion reports, so the engine ended it with a question.",
                        execution.id
                    );
                    let question = self.report_limit_question(&limit, reason);
                    if !self
                        .finalize_worker_failure_or_question(
                            execution,
                            &detail,
                            Some(&question),
                            WorkerFailureBasis::DeliveredWithoutPr,
                        )
                        .await
                    {
                        return StopOutcome::DbError;
                    }
                    if let Err(err) = self
                        .work_db
                        .close_run_report_limit(&execution.id, boss_work_db::RunReportLimitResolution::RunEnded)
                    {
                        tracing::warn!(
                            execution_id = %execution.id,
                            ?err,
                            "run_done finalize (delivered, no PR, report limit): failed to close limit record",
                        );
                    }
                    return StopOutcome::RunDoneDeclaredWithoutDelivery { detail };
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::error!(
                        execution_id = %execution.id,
                        ?err,
                        "run_done finalize (delivered, no PR): failed to check pending report limit",
                    );
                    return StopOutcome::DbError;
                }
            }
        }
        let detail = format!(
            "Execution `{}` declared `boss propose done --outcome delivered`, but {reason} The \
             declaration is still terminal: the run has ended and its slot and lease are released. \
             The task/chore's status records a worker failure with this diagnostic.",
            execution.id
        );
        if !self
            .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
            .await
        {
            return StopOutcome::DbError;
        }
        if let Err(err) = self
            .file_execution_attention(
                execution,
                RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND,
                "Declared `delivered` with no PR the engine could resolve",
                detail.clone(),
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "run_done finalize (delivered, no PR): failed to file attention item",
            );
        }
        tracing::warn!(
            execution_id = %execution.id,
            "run_done finalize: declared `delivered` but no PR was resolvable — terminalized \
             with a durable task failure",
        );
        StopOutcome::RunDoneDeclaredWithoutDelivery { detail }
    }

    /// True when this execution is a non-publishing CI retrigger: the worker
    /// re-runs the failing build and does not open or push a PR.
    fn non_publishing_ci_retrigger(&self, execution: &crate::work::WorkExecution) -> bool {
        if execution.kind != ExecutionKind::CiRemediation {
            return false;
        }
        if self
            .work_db
            .has_active_ci_flaky_retrigger_signal(&execution.work_item_id)
            .unwrap_or(false)
        {
            return true;
        }
        self.work_db
            .list_ci_remediations(None, &[], Some(&execution.work_item_id), Some(1))
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .is_some_and(|attempt| attempt.attempt_kind == "retrigger")
    }

    /// A genuine blocker fails the attempt. The failure transaction records the
    /// submitted summary/reason on the task before releasing resources or events.
    async fn finalize_declared_blocked(&self, execution: &crate::work::WorkExecution) -> StopOutcome {
        self.finalize_declared_blocked_with_main_probe(execution, &boss_github::check_runs::CommandMainCiProbe)
            .await
    }

    pub(crate) async fn finalize_declared_blocked_with_main_probe(
        &self,
        execution: &crate::work::WorkExecution,
        main_ci_probe: &dyn boss_github::check_runs::MainCiProbe,
    ) -> StopOutcome {
        let question = match self.work_db.execution_operator_question(&execution.id) {
            Ok(question) => question,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "failed to read declared question");
                return StopOutcome::DbError;
            }
        };

        let mut main_red_fallback_note: Option<String> = None;
        if question.is_none() {
            match self.work_db.execution_main_red_claim(&execution.id) {
                Ok(Some((claim, summary))) => {
                    match self
                        .verify_and_record_main_red_wait(execution, &claim, &summary, main_ci_probe)
                        .await
                    {
                        MainRedFinalizeOutcome::Waiting => {
                            return StopOutcome::RunDoneDeclaredWithoutDelivery {
                                detail: format!("Waiting for main to pass {}", claim.check_name),
                            };
                        }
                        MainRedFinalizeOutcome::DbError => return StopOutcome::DbError,
                        MainRedFinalizeOutcome::FallBackToFailure(note) => {
                            main_red_fallback_note = Some(note);
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        ?err,
                        "main-red wait: failed to read declared main_red claim; falling back to normal failure",
                    );
                    main_red_fallback_note = Some(format!(
                        "Could not read main-red claim ({err}); falling back to normal failure."
                    ));
                }
            }
        }

        let blocked_command = match self.work_db.execution_blocked_command_evidence(&execution.id) {
            Ok(evidence) => evidence,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "failed to read blocked command");
                return StopOutcome::DbError;
            }
        };
        let summary = match self.work_db.execution_run_done_summary(&execution.id) {
            Ok(summary) => summary,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "failed to read blocked summary");
                return StopOutcome::DbError;
            }
        };
        let mut detail = format!(
            "Execution `{}` failed: worker declared it could not complete. The submitted \
             explanation is recorded on the task. This attempt will not be retried automatically.",
            execution.id
        );
        if let Some(note) = main_red_fallback_note {
            detail.push(' ');
            detail.push_str(&note);
        }
        let detail = match (summary.as_deref(), blocked_command.as_ref()) {
            (Some(summary), Some(evidence)) => {
                format!(
                    "{detail}\n{summary}\nVerification could not run:\n{}",
                    evidence.detail()
                )
            }
            (None, Some(evidence)) => {
                format!("{detail}\nVerification could not run:\n{}", evidence.detail())
            }
            (Some(summary), None) => format!("{detail}\n{summary}"),
            (None, None) => detail,
        };
        if blocked_command.is_some() {
            match self
                .publish_open_execution_attention(execution, RUN_DONE_BLOCKED_ATTENTION_KIND)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    let body = match (summary.as_deref(), blocked_command.as_ref()) {
                        (Some(summary), Some(evidence)) => {
                            format!("{summary}\n\n{}", evidence.detail())
                        }
                        (_, Some(evidence)) => evidence.detail(),
                        _ => detail.clone(),
                    };
                    if let Err(err) = self
                        .upsert_execution_attention(
                            execution,
                            RUN_DONE_BLOCKED_ATTENTION_KIND,
                            "Verification blocked by a failed command",
                            &body,
                        )
                        .await
                    {
                        tracing::error!(
                            execution_id = %execution.id,
                            ?err,
                            "failed to surface blocked verification"
                        );
                        return StopOutcome::DbError;
                    }
                }
                Err(err) => {
                    tracing::error!(execution_id = %execution.id, ?err, "failed to surface blocked verification");
                    return StopOutcome::DbError;
                }
            }
        }
        let route_bare_blocked_to_gatekeeper =
            question.is_none() && blocked_command.is_none() && self.feature_flags.is_enabled("background_coordinator");
        if !self
            .finalize_worker_failure_or_question_with_gatekeeper(
                execution,
                &detail,
                question.as_ref(),
                WorkerFailureBasis::DeclaredBlocked,
                route_bare_blocked_to_gatekeeper,
            )
            .await
        {
            return StopOutcome::DbError;
        }
        self.spawn_blocked_queue_ci_audit(execution);
        StopOutcome::RunDoneDeclaredWithoutDelivery { detail }
    }

    async fn verify_and_record_main_red_wait(
        &self,
        execution: &crate::work::WorkExecution,
        claim: &boss_protocol::MainRedClaim,
        summary: &str,
        main_ci_probe: &dyn boss_github::check_runs::MainCiProbe,
    ) -> MainRedFinalizeOutcome {
        let repo_slug = match self.work_db.repo_slug_for_work_item(&execution.work_item_id) {
            Ok(Some(slug)) => slug,
            Ok(None) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %execution.work_item_id,
                    check = %claim.check_name,
                    "main-red wait: cannot resolve repository slug; failing loudly instead of waiting",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Could not verify main CI status for `{}` (repository slug unavailable); falling back to normal failure.",
                    claim.check_name
                ));
            }
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %execution.work_item_id,
                    ?err,
                    "main-red wait: repo slug lookup failed; failing loudly instead of waiting",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Could not verify main CI status for `{}` ({err}); falling back to normal failure.",
                    claim.check_name
                ));
            }
        };

        let snapshot = match tokio::time::timeout(Duration::from_secs(20), main_ci_probe.fetch_main_checks(&repo_slug))
            .await
        {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(err)) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    repo_slug = %repo_slug,
                    check = %claim.check_name,
                    ?err,
                    "main-red wait: failed to read main CI status; failing loudly instead of silent waiting",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Could not read main CI status for `{}` in `{repo_slug}` ({err}); falling back to normal failure instead of waiting.",
                    claim.check_name
                ));
            }
            Err(_) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    repo_slug = %repo_slug,
                    check = %claim.check_name,
                    "main-red wait: timed out reading main CI status; failing loudly instead of silent waiting",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Timed out reading main CI status for `{}` in `{repo_slug}`; falling back to normal failure instead of waiting.",
                    claim.check_name
                ));
            }
        };

        if snapshot.check_passed_on_commit(&claim.main_commit, &claim.check_name) {
            tracing::info!(
                execution_id = %execution.id,
                repo_slug = %repo_slug,
                check = %claim.check_name,
                claimed_main = %claim.main_commit,
                "main-red wait: claimed main commit passed this check; treating as normal failure",
            );
            return MainRedFinalizeOutcome::FallBackToFailure(format!(
                "Worker claimed `{}` reproduced on main `{}`, but that main commit passed the check; treating as a normal failure.",
                claim.check_name, claim.main_commit
            ));
        }

        let (failing_main_sha, failing_main_build_url) = match snapshot.status_for_check(&claim.check_name) {
            boss_github::check_runs::MainCheckStatus::Failing {
                commit_sha, build_url, ..
            } => (commit_sha, build_url),
            boss_github::check_runs::MainCheckStatus::Passing { commit_sha, .. } => {
                tracing::info!(
                    execution_id = %execution.id,
                    repo_slug = %repo_slug,
                    check = %claim.check_name,
                    main_sha = %commit_sha,
                    "main-red wait: main is green for check; treating as normal failure",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Worker claimed `{}` reproduces on main `{}`, but main is passing that check at `{}`; treating as a normal failure.",
                    claim.check_name, claim.main_commit, commit_sha
                ));
            }
            boss_github::check_runs::MainCheckStatus::Unobserved => {
                tracing::warn!(
                    execution_id = %execution.id,
                    repo_slug = %repo_slug,
                    check = %claim.check_name,
                    "main-red wait: check not observed failing on main; treating as normal failure",
                );
                return MainRedFinalizeOutcome::FallBackToFailure(format!(
                    "Worker claimed `{}` reproduces on main `{}`, but no failing run for that check was observed on main; treating as a normal failure.",
                    claim.check_name, claim.main_commit
                ));
            }
        };

        let workspace_path = execution.workspace_path.clone();
        let teardown = self.begin_teardown(&execution.id);
        let completion = match self.work_db.record_main_red_wait(
            &execution.id,
            claim,
            &repo_slug,
            &failing_main_sha,
            failing_main_build_url.as_deref(),
            summary,
        ) {
            Ok(Some(completion)) => completion,
            Ok(None) => return MainRedFinalizeOutcome::Waiting,
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "main-red wait: failed to record waiting state",
                );
                return MainRedFinalizeOutcome::DbError;
            }
        };

        self.staged_pr_urls.forget(&execution.id);
        self.nudge_breaker.forget(&execution.id);
        self.build_wait_tracker.forget(&execution.id);
        self.background_children_tracker.forget(&execution.id);
        self.hold_registry.release(&execution.id);
        self.finish_worker_teardown(
            &execution.id,
            &completion.execution.work_item_id,
            completion.released_lease_id.as_deref(),
            workspace_path.as_deref().map(std::path::Path::new),
            "main_red_wait",
            teardown,
        )
        .await;
        let work_item_id = completion.execution.work_item_id.clone();
        self.publisher
            .publish(
                &completion.execution.id,
                &work_item_id,
                completion.execution.status.as_str(),
                "main_red_wait_finalized",
            )
            .await;
        if let Some(work_item) = completion.work_item.as_ref() {
            let product_id = work_item.product_id().to_string();
            self.publisher
                .publish_work_item_changed(&product_id, &work_item_id, "main_red_wait_finalized")
                .await;
            if let Some(parent_id) = self.work_db.get_revision_chain_root_task_id(&work_item_id)
                && parent_id != work_item_id
            {
                self.publisher
                    .publish_work_item_changed(&product_id, &parent_id, "main_red_wait_finalized")
                    .await;
            }
        }
        tracing::info!(
            execution_id = %execution.id,
            work_item_id = %work_item_id,
            repo_slug = %repo_slug,
            check = %claim.check_name,
            failing_main_sha = %failing_main_sha,
            "main-red wait finalized: revision waiting for main to go green without consuming CI budget",
        );
        MainRedFinalizeOutcome::Waiting
    }

    /// Post-hoc audit of a queue-CI `blocked` declaration's evidence (its
    /// `main_sha` ancestry), off the termination path like the delivery audit.
    /// A no-op for a declaration without queue-CI evidence. The PR is the
    /// attempt's own, since a blocked run resolves none.
    pub(super) fn spawn_blocked_queue_ci_audit(&self, execution: &crate::work::WorkExecution) {
        let branch_verifier = self.branch_verifier.clone();
        let work_db = self.work_db.clone();
        let publisher = self.publisher.clone();
        let (execution_id, work_item_id) = (execution.id.clone(), execution.work_item_id.clone());
        let repo_remote_url = execution.repo_remote_url.clone();
        boss_task_scope::spawn(async move {
            super::queue_ci_audit::audit_queue_ci_delivery(
                branch_verifier.as_ref(),
                &work_db,
                publisher.as_ref(),
                &execution_id,
                &work_item_id,
                &repo_remote_url,
                "",
            )
            .await;
        });
    }

    /// Post-hoc audit for a `delivered` declaration that WAS terminalized
    /// against a resolvable PR: spawned entirely off the termination path
    /// (the execution is already terminal, its pane and lease already
    /// released, by the time this task ever polls anything), so a slow or
    /// failing GitHub call can delay a flagged attention item, never a slot
    /// release. Best-effort and fire-and-forget: this handler doesn't even
    /// observe whether the spawned task finished.
    ///
    /// No-ops when this execution has no nudge baseline snapshot to compare
    /// against — there is nothing to audit against, and silently accepting
    /// the declaration is correct (refusing would only punish executions
    /// that predate reliable snapshotting). A read failure is likewise
    /// unproven and skips the audit.
    fn spawn_declared_delivery_audit(&self, execution: &crate::work::WorkExecution, work_item_id: &str, pr_url: &str) {
        {
            let branch_verifier = self.branch_verifier.clone();
            let work_db = self.work_db.clone();
            let publisher = self.publisher.clone();
            let (execution_id, work_item_id, pr_url) =
                (execution.id.clone(), work_item_id.to_owned(), pr_url.to_owned());
            let repo_remote_url = execution.repo_remote_url.clone();
            boss_task_scope::spawn(async move {
                super::queue_ci_audit::audit_queue_ci_delivery(
                    branch_verifier.as_ref(),
                    &work_db,
                    publisher.as_ref(),
                    &execution_id,
                    &work_item_id,
                    &repo_remote_url,
                    &pr_url,
                )
                .await;
            });
        }
        let baseline = match self.work_db.execution_pr_nudge_baseline(&execution.id) {
            Ok(baseline) => baseline.filter(|s| !s.trim().is_empty()),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "run_done audit: could not read the nudge baseline; skipping audit"
                );
                None
            }
        };
        let Some(pr_head_before) = baseline else {
            return;
        };
        let branch_verifier = self.branch_verifier.clone();
        let work_db = self.work_db.clone();
        let publisher = self.publisher.clone();
        let execution_id = execution.id.clone();
        let work_item_id = work_item_id.to_owned();
        let repo_remote_url = execution.repo_remote_url.clone();
        let pr_url = pr_url.to_owned();
        boss_task_scope::spawn(async move {
            audit_declared_delivery(
                branch_verifier.as_ref(),
                &work_db,
                publisher.as_ref(),
                &execution_id,
                &work_item_id,
                &repo_remote_url,
                &pr_head_before,
                &pr_url,
            )
            .await;
        });
    }

    /// Best-effort, fire-and-forget background spawn for the side effects
    /// [`Self::finalize_declared_delivery`] must not perform inline: the
    /// reviewer-batch enqueue and doc-link detection
    /// [`Self::finalize_pr_transition`] layers onto the same termination
    /// write on the Stop-triggered path. It also reconciles the documented
    /// design-question and follow-up fallback channels after teardown.
    fn spawn_declared_delivery_post_effects(
        &self,
        execution: &crate::work::WorkExecution,
        work_item_id: &str,
        pr_url: &str,
    ) {
        let work_db = Arc::clone(&self.work_db);
        let publisher = Arc::clone(&self.publisher);
        let branch_verifier = Arc::clone(&self.branch_verifier);
        let review_batch_enqueuer = Arc::clone(&self.review_batch_enqueuer);
        let feature_flags = Arc::clone(&self.feature_flags);
        let execution_kind = execution.kind.clone();
        let enable_revision_triggered_reviews = self.enable_revision_triggered_reviews;
        let max_review_cycles = self.max_review_cycles;
        let min_review_changed_lines = self.min_review_changed_lines;
        let review_pool_size = self.review_pool_size;
        let structured_output_dir = self.structured_output_dir.clone();
        let execution = execution.clone();
        let work_item_id = work_item_id.to_owned();
        let repo_remote_url = execution.repo_remote_url.clone();
        let pr_url = pr_url.to_owned();
        let collaborators = self.collaborators.clone();
        boss_task_scope::spawn(async move {
            run_declared_delivery_post_effects(
                &work_db,
                &collaborators,
                publisher.as_ref(),
                branch_verifier.as_ref(),
                review_batch_enqueuer.as_ref(),
                &feature_flags,
                execution_kind,
                enable_revision_triggered_reviews,
                max_review_cycles,
                min_review_changed_lines,
                review_pool_size,
                &structured_output_dir,
                &execution,
                &work_item_id,
                &repo_remote_url,
                &pr_url,
            )
            .await;
        });
    }
}

enum SupersedeCloseApproval {
    Approved,
    Declined,
    Missing,
}

/// Recorded owner approval to close `closed_pr` as superseded by `superseding_pr`.
///
/// Looks at answered Yes/No questions on this work item (any execution in the
/// chain) that carry a structured `supersede_close` authorization matching
/// both PRs in their respective roles. The latest matching answer wins.
fn supersede_close_approval(
    work_db: &crate::work::WorkDb,
    work_item_id: &str,
    closed_pr: &str,
    superseding_pr: &str,
) -> SupersedeCloseApproval {
    let questions = match work_db.list_operator_questions(work_item_id) {
        Ok(questions) => questions,
        Err(err) => {
            tracing::warn!(
                work_item_id,
                ?err,
                "run_done finalize (delivered): failed to read operator questions for supersede approval"
            );
            return SupersedeCloseApproval::Missing;
        }
    };
    let mut matching: Vec<_> = questions
        .into_iter()
        .filter(|record| {
            record.status == OperatorQuestionStatus::Answered
                && matches!(record.question.answer_type, OperatorAnswerType::YesNo)
                && matches!(record.answer, Some(OperatorAnswer::YesNo { .. }))
                && record.supersede_close.as_ref().is_some_and(|auth| {
                    same_pr(&auth.closed_pr, closed_pr) && same_pr(&auth.superseding_pr, superseding_pr)
                })
        })
        .collect();
    matching.sort_by(|left, right| {
        left.answered_at
            .cmp(&right.answered_at)
            .then(left.question.id.cmp(&right.question.id))
    });
    match matching.last().and_then(|record| record.answer.as_ref()) {
        Some(OperatorAnswer::YesNo { value: true }) => SupersedeCloseApproval::Approved,
        Some(OperatorAnswer::YesNo { value: false }) => SupersedeCloseApproval::Declined,
        _ => SupersedeCloseApproval::Missing,
    }
}

/// Resolve a worker-supplied `superseded_by` reference to a canonical PR URL
/// in `repo_remote_url`, rejecting the closed PR itself and other repos.
fn resolve_superseding_pr_url(reference: &str, repo_remote_url: &str, closed_pr: &str) -> Result<String, String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err("superseded_by is empty".to_owned());
    }
    let resolved = boss_github::pr_url::resolve_pr_reference(trimmed, repo_remote_url)?;
    if same_pr(&resolved, closed_pr) {
        return Err(format!("superseding PR {resolved} is the same as the closed PR"));
    }
    Ok(resolved)
}

/// The body of [`WorkerCompletionHandler::spawn_declared_delivery_audit`]'s
/// background task: a free function (not a method) so it needs only the
/// specific cloned collaborators it touches, not a whole `Arc<Self>` — the
/// same shape [`WorkerCompletionHandler::finalize_pr_transition`]'s own
/// on-transition CI pre-fetch spawn already uses.
///
/// Compares the bound PR's current head against this run's nudge baseline,
/// the same comparison [`WorkerCompletionHandler::evaluate_sha_delta_gate`]
/// makes on the Stop-boundary path. Unchanged means the declaration is
/// contradicted by the evidence — nothing this execution did moved the PR —
/// so a flagged attention is filed. Any failure along the way (unparseable
/// repo/PR, a failed `gh` call) is logged at DEBUG and swallowed: this is a
/// best-effort audit, not a correctness requirement, and the execution it
/// would have flagged is already terminal regardless.
#[allow(clippy::too_many_arguments)]
pub(super) async fn audit_declared_delivery(
    branch_verifier: &dyn BranchVerifier,
    work_db: &crate::work::WorkDb,
    publisher: &dyn ExecutionPublisher,
    execution_id: &str,
    work_item_id: &str,
    repo_remote_url: &str,
    pr_head_before: &str,
    pr_url: &str,
) {
    let repo_slug = match parse_repo_slug(repo_remote_url) {
        Ok(slug) => slug,
        Err(err) => {
            tracing::debug!(
                execution_id,
                ?err,
                "run_done audit: cannot parse repo slug; skipping audit"
            );
            return;
        }
    };
    let Some(pr_number) = pr_number_from_url(pr_url) else {
        tracing::debug!(
            execution_id,
            pr_url,
            "run_done audit: cannot parse PR number; skipping audit"
        );
        return;
    };
    let head_now = match branch_verifier.fetch_pr_head_oid(&repo_slug, pr_number).await {
        Ok(oid) => oid,
        Err(err) => {
            tracing::debug!(
                execution_id,
                ?err,
                "run_done audit: head fetch failed; skipping audit for this declaration",
            );
            return;
        }
    };
    if head_now != pr_head_before {
        return;
    }
    if work_db
        .has_verified_queue_delivery(execution_id, &head_now)
        .unwrap_or(false)
    {
        return;
    }
    tracing::warn!(
        execution_id,
        work_item_id,
        pr_url,
        "run_done audit: execution declared `delivered` but the bound PR's head is unchanged \
         from this run's recorded baseline — filing a flagged attention for human review",
    );
    let body = format!(
        "This execution declared `boss propose done --outcome delivered`, and the run was \
         finalized on that declaration immediately — the declaration is the completion signal, \
         never a gate the engine held open pending verification (see the design doc's \"Run \
         completion\" section). A post-hoc audit then compared the bound PR's head against this \
         run's recorded baseline and found **no movement**: {pr_url} is still at \
         `{pr_head_before}`.\n\n\
         This does not undo the completion — the execution has already ended and its slot/lease \
         were already released — but the declaration itself looks contradicted by the evidence. \
         Read the transcript and decide whether the work actually landed."
    );
    match work_db.create_attention_item(CreateAttentionItemInput {
        execution_id: Some(execution_id.to_owned()),
        work_item_id: None,
        kind: RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND.to_owned(),
        status: None,
        title: "Declared `delivered` but the PR head did not move".to_owned(),
        body_markdown: body,
        resolved_at: None,
    }) {
        Ok(item) => {
            if let Ok(work_item) = work_db.get_work_item(work_item_id) {
                let product_id = work_item.product_id().to_string();
                publisher
                    .publish_frontend_event_on_product(&product_id, FrontendEvent::AttentionItemCreated { item })
                    .await;
            }
        }
        Err(err) => tracing::warn!(
            execution_id,
            ?err,
            "run_done audit: failed to file flagged attention item"
        ),
    }
}

/// Body of [`WorkerCompletionHandler::spawn_declared_delivery_post_effects`]'s
/// background task: reviewer-batch enqueue, then doc-link detection. A free
/// function (not a method) for the same reason [`audit_declared_delivery`]
/// is one — it needs only the specific cloned collaborators it touches, not
/// a whole `Arc<Self>`.
#[allow(clippy::too_many_arguments)]
async fn run_declared_delivery_post_effects(
    work_db: &crate::work::WorkDb,
    collaborators: &CompletionCollaborators,
    publisher: &dyn ExecutionPublisher,
    branch_verifier: &dyn BranchVerifier,
    review_batch_enqueuer: &dyn ReviewBatchEnqueuer,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    execution_kind: ExecutionKind,
    enable_revision_triggered_reviews: bool,
    max_review_cycles: usize,
    min_review_changed_lines: u64,
    review_pool_size: usize,
    structured_output_dir: &std::path::Path,
    execution: &crate::work::WorkExecution,
    work_item_id: &str,
    repo_remote_url: &str,
    pr_url: &str,
) {
    let reviewer_triggering = should_enqueue_reviewer_for_primary(&execution_kind)
        || (execution_kind == ExecutionKind::RevisionImplementation && enable_revision_triggered_reviews);
    if reviewer_triggering {
        maybe_enqueue_declared_delivery_reviewer(
            work_db,
            publisher,
            branch_verifier,
            review_batch_enqueuer,
            feature_flags,
            max_review_cycles,
            min_review_changed_lines,
            review_pool_size,
            execution,
            work_item_id,
            repo_remote_url,
            pr_url,
        )
        .await;
    }
    // Admission may have released the revision's review hold (including a
    // no-op review). Reconcile after that write, not only at publication.
    publisher.request_pr_reconcile(pr_url).await;
    super::pr_transition::fill_ci_repair_bandaid_for_execution(work_db, branch_verifier, execution, pr_url).await;
    run_declared_delivery_doc_link_detection(
        work_db,
        collaborators,
        publisher,
        feature_flags,
        structured_output_dir,
        execution,
        pr_url,
    )
    .await;
}

/// `true` when an active merge request on `cycle_root_id` authorises a
/// pre-merge AI review of `head_sha` despite the review cycle cap.
pub(super) fn merge_request_authorizes_review(
    work_db: &crate::work::WorkDb,
    cycle_root_id: &str,
    head_sha: Option<&str>,
) -> bool {
    match work_db.merge_request_authorizes_head_review(cycle_root_id, head_sha) {
        Ok(authorizes) => authorizes,
        Err(err) => {
            tracing::warn!(
                cycle_root_id,
                ?head_sha,
                ?err,
                "merge_request_authorizes_review: failed to query active merge request; assuming not authorised",
            );
            false
        }
    }
}

/// `true` when a revision's push will not be reviewed because its row is
/// parked or its review cycle is at `max_review_cycles` (unless an authorising
/// merge request overrides the cycle cap, in which case this returns `false`);
/// such a revision goes straight to `in_review` and takes no hold, so it needs
/// no recorded head.
pub(super) fn review_skipped_before_hold(work_db: &crate::work::WorkDb, work_item_id: &str, max_cycles: usize) -> bool {
    if reviewer_suppressed_by_park(work_db, work_item_id) {
        return true;
    }
    let cycle_root_id = work_db.review_cycle_root_id(work_item_id);
    if merge_request_authorizes_review(work_db, &cycle_root_id, None) {
        return false;
    }
    matches!(work_db.get_task_review_cycle_state(&cycle_root_id), Ok((cycle, _)) if (cycle as usize) >= max_cycles)
}

/// `true` when `work_item_id` is parked, so no automated reviewer may be
/// scheduled for the PR this completion just produced. A parked row atrophies
/// (see `boss_work_db::parking`): the run that was in flight when the owner
/// parked it finishes and records its PR, and the row advances to `in_review`,
/// but the AI review that would normally follow is not scheduled; scheduling it
/// after un-park is part of the un-park reconciliation (design section 1.5). A
/// failed read is logged and treated as "not parked", the fail-open stance the
/// other upkeep gates take.
pub(super) fn reviewer_suppressed_by_park(work_db: &crate::work::WorkDb, work_item_id: &str) -> bool {
    work_db.is_parked_or_assume_not(work_item_id, "pr completion")
}

/// Release the `PendingReview` hold with no verdict-existence requirement —
/// for arms whose decision not to enqueue a reviewer is NOT justified by an
/// already-recorded verdict: a first delivery (`review_cycle == 0`, no
/// verdict can exist yet) or a legacy-reviewer-creation failure. See
/// [`crate::work::WorkDb::advance_held_pending_review_task_to_in_review`].
fn release_pending_review_hold_unconditional(work_db: &crate::work::WorkDb, work_item_id: &str) {
    match work_db.release_review_hold(work_item_id, None) {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            work_item_id,
            "run_done post-effects: PendingReview hold did not release (task not active+pr_url, or a \
             live non-review execution is blocking) — task remains stranded in `active`",
        ),
        Err(err) => tracing::warn!(
            work_item_id,
            ?err,
            "run_done post-effects: failed to release PendingReview hold",
        ),
    }
}

/// Reviewer-enqueue decision for a declared-delivery completion — the
/// background counterpart to the inline gate in
/// [`super::pr_transition::WorkerCompletionHandler::finalize_pr_transition`].
/// Shares the exact pure-rebase and no-op skip rules that gate uses
/// ([`super::finalize_passes::pure_rebase_skip_gate`],
/// [`super::finalize_passes::noop_skip_outcome`]) so the two completion paths
/// can never silently diverge on the same input.
#[allow(clippy::too_many_arguments)]
pub(super) async fn maybe_enqueue_declared_delivery_reviewer(
    work_db: &crate::work::WorkDb,
    publisher: &dyn ExecutionPublisher,
    branch_verifier: &dyn BranchVerifier,
    review_batch_enqueuer: &dyn ReviewBatchEnqueuer,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    max_review_cycles: usize,
    min_review_changed_lines: u64,
    review_pool_size: usize,
    execution: &crate::work::WorkExecution,
    work_item_id: &str,
    repo_remote_url: &str,
    pr_url: &str,
) {
    // The PR's CI is still being waited for; `release_ci_continuation` calls
    // back here once it passes.
    if work_db.ci_continuation_blocks_review(work_item_id).unwrap_or(false) {
        return;
    }
    if reviewer_suppressed_by_park(work_db, work_item_id) {
        tracing::info!(
            work_item_id,
            "run_done post-effects: row is parked; advancing to in_review without a reviewer pass",
        );
        release_pending_review_hold_unconditional(work_db, work_item_id);
        return;
    }
    let cycle_root_id = work_db.review_cycle_root_id(work_item_id);
    let (review_cycle, last_reviewed_sha) = match work_db.get_task_review_cycle_state(&cycle_root_id) {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!(
                work_item_id,
                cycle_root_id,
                ?err,
                "run_done post-effects: could not read review_cycle; assuming bound not reached",
            );
            (0i64, None)
        }
    };

    // No-op / trivial-diff / pure-rebase skip gate, in the same order
    // `finalize_pr_transition` runs it: `pure_rebase_skip_gate` first (it is
    // independent of `review_cycle` / `last_reviewed_sha`, so it also
    // catches a pure rebase landing before the PR's very first review),
    // then `noop_skip_outcome` for the sha_unchanged / empty_diff /
    // trivial_diff rules.
    let pure_rebase_gate =
        super::finalize_passes::pure_rebase_skip_gate(work_db, branch_verifier, pr_url, execution, &cycle_root_id)
            .await;
    let post_head_hint = pure_rebase_gate
        .post_head
        .as_deref()
        .or(execution.pr_head_after.as_deref());
    let skip_baseline = if merge_request_authorizes_review(work_db, &cycle_root_id, post_head_hint) {
        last_reviewed_sha
    } else {
        super::single_review_pass::delivery_baseline(
            work_db,
            feature_flags,
            execution,
            &cycle_root_id,
            last_reviewed_sha,
        )
    };
    let noop_skip = match pure_rebase_gate.skip_reason {
        Some(reason) => super::finalize_passes::NoopSkipOutcome {
            reason: Some(reason),
            head_sha: pure_rebase_gate.post_head.clone(),
        },
        None => {
            super::finalize_passes::noop_skip_outcome(
                branch_verifier,
                pr_url,
                execution,
                review_cycle,
                skip_baseline.as_deref(),
                pure_rebase_gate.post_head,
                min_review_changed_lines,
            )
            .await
        }
    };
    let skip_head_sha = noop_skip.head_sha.as_deref().or(execution.pr_head_after.as_deref());

    if let Some(skip_reason) = noop_skip.reason {
        let baseline = super::review_skip::clean_skip_baseline(
            branch_verifier,
            repo_remote_url,
            pr_url,
            skip_reason,
            skip_baseline.as_deref(),
            skip_head_sha,
        )
        .await;
        tracing::info!(
            work_item_id,
            skip_reason,
            "run_done post-effects: pr_review noop skip; advancing to in_review without reviewer pass",
        );
        if let Err(err) = super::review_skip::record_skip(
            work_db,
            &execution.id,
            &cycle_root_id,
            skip_head_sha,
            skip_reason,
            baseline.as_deref(),
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                cycle_root_id,
                ?err,
                "run_done post-effects: failed to record skipped_noop verdict on chain root",
            );
        }
        release_pending_review_hold_unconditional(work_db, work_item_id);
        if feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG)
            && let Some(head) = skip_head_sha
            && let Err(err) = work_db.approve_merge_intent_after_trivial_review_fix_skip(
                &cycle_root_id,
                pr_url,
                head,
                Some(skip_reason),
            )
        {
            tracing::warn!(
                execution_id = %execution.id,
                cycle_root_id,
                ?err,
                "run_done post-effects: failed to continue held merge request after trivial review-fix skip",
            );
        }
        return;
    }

    let merge_request_authorizes = merge_request_authorizes_review(work_db, &cycle_root_id, skip_head_sha);

    if !merge_request_authorizes
        && super::single_review_pass::exempts_execution(work_db, feature_flags, execution, &cycle_root_id)
    {
        tracing::info!(
            work_item_id,
            "run_done post-effects: single_review_pass: not reviewing the review-fix revision",
        );
        if let Err(err) = super::review_skip::record_skip(
            work_db,
            &execution.id,
            &cycle_root_id,
            skip_head_sha,
            boss_work_db::ReviewSkipReason::CycleCap.as_str(),
            None,
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                cycle_root_id,
                ?err,
                "run_done post-effects: failed to record single_review_pass skip on chain root",
            );
        }
        release_pending_review_hold_unconditional(work_db, work_item_id);
        return;
    }

    if !merge_request_authorizes && (review_cycle as usize) >= max_review_cycles {
        tracing::info!(
            work_item_id,
            max_review_cycles,
            "run_done post-effects: pr_review cycle bound reached; skipping reviewer",
        );
        if let Err(err) = super::review_skip::record_skip(
            work_db,
            &execution.id,
            &cycle_root_id,
            skip_head_sha,
            boss_work_db::ReviewSkipReason::CycleCap.as_str(),
            None,
        ) {
            tracing::warn!(
                execution_id = %execution.id,
                cycle_root_id,
                ?err,
                "run_done post-effects: failed to record skipped_cycle_cap verdict on chain root",
            );
        }
        let _ = work_db.create_attention_item(CreateAttentionItemInput {
            work_item_id: Some(work_item_id.to_owned()),
            kind: "pr_review_cycle_bound".to_owned(),
            title: format!("Automated reviewer: cycle limit ({max_review_cycles}) reached"),
            body_markdown: format!(
                "The automated reviewer completed {max_review_cycles} cycle(s) on this PR \
                 without resolving all findings. The PR has been advanced to human Review.\n\n\
                 See the most recent revision task for the outstanding findings from the last \
                 automated review cycle."
            ),
            execution_id: None,
            status: None,
            resolved_at: None,
        });
        release_pending_review_hold_unconditional(work_db, work_item_id);
        return;
    }

    if work_db
        .has_open_major_deferred_scope_question(work_item_id)
        .unwrap_or(false)
    {
        tracing::info!(
            work_item_id,
            "run_done post-effects: major deferred-scope question is open; persisting review obligation until the owner answers",
        );
        file_admission_deferred_attention(work_db, work_item_id, pr_url);
        return;
    }

    let decision = super::pr_transition::delta_rereview_decision(work_db, work_item_id);
    match review_batch_enqueuer
        .enqueue_with_mode(
            work_db,
            work_item_id,
            repo_remote_url,
            pr_url,
            review_pool_size,
            decision,
        )
        .await
    {
        Ok(
            dispatch @ (crate::work::ReviewBatchDispatch::AdmissionDeferred
            | crate::work::ReviewBatchDispatch::AlreadyReviewed),
        ) => {
            // Nothing was admitted. The marker hands the hold to the
            // deferred-admission sweep, which retries every pass; this
            // line is the only record of why the completion left it held.
            tracing::info!(
                execution_id = %execution.id,
                work_item_id,
                pr_url,
                "run_done post-effects: no review batch admitted ({dispatch:?}); holding the task for the \
                 deferred-admission sweep",
            );
            file_admission_deferred_attention(work_db, work_item_id, pr_url);
        }
        Ok(dispatch) => {
            tracing::info!(
                work_item_id,
                pr_url,
                "run_done post-effects: review batch enqueued ({dispatch:?})"
            );
            if execution.kind == ExecutionKind::RevisionImplementation
                && let crate::work::ReviewBatchDispatch::Created { batch, .. }
                | crate::work::ReviewBatchDispatch::ExistingBatch { batch, .. } = &dispatch
            {
                // The batch for this head may be one another row's
                // admission created, and it may already have reached its
                // decision. The hold is settled against it either way.
                super::revision_review_hold::settle_revision_hold(
                    work_db,
                    publisher,
                    work_item_id,
                    &batch.target_sha,
                    "run_done_post_effects",
                )
                .await;
            }
            publisher.kick_scheduler();
        }
        Err(error) => {
            tracing::warn!(
                work_item_id,
                ?error,
                "run_done post-effects: failed to create immutable review batch; falling back to legacy reviewer",
            );
            if let Err(err) = work_db.create_pr_review_execution_dedup(work_item_id, repo_remote_url) {
                tracing::warn!(
                    work_item_id,
                    ?err,
                    "run_done post-effects: failed to create legacy reviewer after batch failure",
                );
                if !err.is::<crate::work::LiveReviewBatchOwnsCycle>() {
                    release_pending_review_hold_unconditional(work_db, work_item_id);
                }
            } else {
                publisher.kick_scheduler();
            }
        }
    }
}

/// Doc-link and design-question reconciliation for a declared-delivery
/// completion, after the local termination write has completed.
async fn run_declared_delivery_doc_link_detection(
    work_db: &crate::work::WorkDb,
    collaborators: &CompletionCollaborators,
    publisher: &dyn ExecutionPublisher,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    structured_output_dir: &std::path::Path,
    execution: &crate::work::WorkExecution,
    pr_url: &str,
) {
    // The declaring execution is the work item's own; its id is the item to scan.
    let work_item_id = execution.work_item_id.as_str();
    let Ok(work_item) = work_db.get_work_item(work_item_id) else {
        return;
    };
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = &work_item else {
        return;
    };
    collaborators
        .design_detection
        .on_task_doc_pr_detected(work_db, &task.id, &task.product_id, pr_url)
        .await;
    publisher
        .publish_work_item_runtime_changed(&task.product_id, &task.id, "task_doc_pointer_set")
        .await;

    if matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem)
        && let Some(ref project_id) = task.project_id
    {
        collaborators
            .design_detection
            .on_design_pr_detected(work_db, &task.id, &task.product_id, project_id, pr_url)
            .await;
        publisher
            .publish_work_item_changed(&task.product_id, &task.id, "design_doc_pointer_set")
            .await;

        if let Some((group, created)) = collaborators
            .attentions_detection
            .reconcile_design_doc_questions(work_db, &task.id, &execution.id, project_id, pr_url, false)
            .await
        {
            for attention in created {
                publisher
                    .publish_frontend_event_on_product(
                        &task.product_id,
                        FrontendEvent::AttentionCreated {
                            attention,
                            group: group.clone(),
                        },
                    )
                    .await;
            }
        }
        if task.kind == TaskKind::Design
            && let Err(err) = work_db.complete_design_question_collection(&task.id, &execution.id, pr_url)
        {
            tracing::warn!(
                task_id = %task.id,
                ?err,
                "failed to mark design-question collection complete"
            );
        }
    }

    if task.kind == TaskKind::Revision
        && let Some(ref project_id) = task.project_id
    {
        let scan_allowed = work_db.design_question_revision_scan_allowed(&task.id).unwrap_or(false);
        if scan_allowed
            && let Some((group, created)) = collaborators
                .attentions_detection
                .reconcile_design_doc_questions(work_db, &task.id, &execution.id, project_id, pr_url, false)
                .await
        {
            for attention in created {
                publisher
                    .publish_frontend_event_on_product(
                        &task.product_id,
                        FrontendEvent::AttentionCreated {
                            attention,
                            group: group.clone(),
                        },
                    )
                    .await;
            }
        }
        if let Err(err) = work_db.complete_design_question_collection(&task.id, &execution.id, pr_url) {
            tracing::warn!(
                task_id = %task.id,
                ?err,
                "failed to mark design-question collection complete"
            );
        }
    }

    let proposals_first = feature_flags.is_enabled("followup_proposals_seam");
    if let Some((group, created)) = collaborators
        .attentions_detection
        .reconcile_task_followups(work_db, work_item_id, &execution.id, Some(structured_output_dir))
        .await
    {
        if proposals_first {
            tracing::info!(execution_id = %execution.id, count = created.len(), "run_done post-effects: reconciled uncovered follow-up fallback entries");
        }
        for attention in created {
            publisher
                .publish_frontend_event_on_product(
                    &task.product_id,
                    FrontendEvent::AttentionCreated {
                        attention,
                        group: group.clone(),
                    },
                )
                .await;
        }
    }
}

#[cfg(test)]
mod supersede_reference_tests {
    use super::*;

    #[test]
    fn resolves_short_forms_in_the_execution_repo() {
        let remote = "https://github.com/spinyfin/mono.git";
        let closed = "https://github.com/spinyfin/mono/pull/2927";
        assert_eq!(
            resolve_superseding_pr_url("#2977", remote, closed).as_deref(),
            Ok("https://github.com/spinyfin/mono/pull/2977")
        );
        assert_eq!(
            resolve_superseding_pr_url("2977", remote, closed).as_deref(),
            Ok("https://github.com/spinyfin/mono/pull/2977")
        );
        assert_eq!(
            resolve_superseding_pr_url("spinyfin/mono#2977", remote, closed).as_deref(),
            Ok("https://github.com/spinyfin/mono/pull/2977")
        );
    }

    #[test]
    fn rejects_the_closed_pr_and_a_foreign_repo() {
        let remote = "https://github.com/spinyfin/mono.git";
        let closed = "https://github.com/spinyfin/mono/pull/2927";
        assert!(
            resolve_superseding_pr_url(closed, remote, closed)
                .unwrap_err()
                .contains("same as the closed PR")
        );
        assert!(
            resolve_superseding_pr_url("https://github.com/other/repo/pull/1", remote, closed)
                .unwrap_err()
                .contains("does not match")
        );
    }
}

enum MainRedFinalizeOutcome {
    Waiting,
    FallBackToFailure(String),
    DbError,
}

#[cfg(test)]
mod main_red_finalize_tests {
    use super::*;
    use boss_github::check_runs::{LeafVerdict, MainCheckSnapshot, MainCiProbe, MainCommitCheckLeaf, MainCommitChecks};
    use boss_protocol::{
        BLOCKED_REASON_WAITING_MAIN_CI, CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput,
        CreateProductInput, CreateRevisionInput, ExecutionKind, ExecutionStatus, ProposalKind, TaskStatus,
    };
    use boss_work_db::WorkDbTestCreators;

    struct StubMainCiProbe {
        result: std::sync::Mutex<Option<anyhow::Result<MainCheckSnapshot>>>,
    }

    impl StubMainCiProbe {
        fn ok(snapshot: MainCheckSnapshot) -> Self {
            Self {
                result: std::sync::Mutex::new(Some(Ok(snapshot))),
            }
        }
        fn err(msg: &str) -> Self {
            Self {
                result: std::sync::Mutex::new(Some(Err(anyhow::anyhow!("{msg}")))),
            }
        }
    }

    #[async_trait]
    impl MainCiProbe for StubMainCiProbe {
        async fn fetch_main_checks(&self, _repo_slug: &str) -> anyhow::Result<MainCheckSnapshot> {
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(anyhow::anyhow!("stub probe exhausted")))
        }
    }

    fn setup_ci_fix_declared_main_red() -> (
        Arc<WorkDb>,
        crate::tests::TestHarness,
        String,
        String,
        crate::work::WorkExecution,
    ) {
        let db = Arc::new(WorkDb::open_in_memory().unwrap());
        let product = db
            .create_product(CreateProductInput {
                name: "Mono".into(),
                repo_remote_url: Some("https://github.com/spinyfin/mono.git".into()),
                ..Default::default()
            })
            .unwrap();
        let parent = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Feature PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/500";
        db.update_work_item(
            &parent.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let attempt = db
            .insert_ci_remediation(crate::work::CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: parent.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 500,
                head_branch: "boss/feat".to_owned(),
                head_sha_at_trigger: "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111".to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: r#"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#.to_owned(),
                failure_kind: "pr_branch_ci".to_owned(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .description("Fix bazel-build-test")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                &checker,
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .pr_url(pr_url)
                    .build(),
            )
            .unwrap();
        let payload = serde_json::json!({
            "outcome": "blocked",
            "summary": "Unmodified main 98d12bff94ab reproduces board-query cap failure",
            "main_red": {
                "main_commit": "98d12bff94ab1234567890abcdef1234567890ab",
                "check_name": "bazel-build-test"
            }
        })
        .to_string();
        let submitted = db
            .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &revision.id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "main-red-test",
            })
            .unwrap()
            .unwrap();
        assert_eq!(submitted.proposal.state, ProposalState::Applied);
        let harness = crate::tests::TestHarness::new(Arc::clone(&db), crate::tests::StubPrDetector::ok(None));
        (db, harness, parent.id, revision.id, exec)
    }

    fn task_row(db: &WorkDb, id: &str) -> boss_protocol::Task {
        match db.get_work_item(id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected task/chore, got {other:?}"),
        }
    }

    fn main_snapshot(verdict: LeafVerdict, sha: &str, url: &str) -> MainCheckSnapshot {
        MainCheckSnapshot {
            default_branch: "main".to_owned(),
            commits: vec![MainCommitChecks {
                oid: sha.to_owned(),
                checks: vec![MainCommitCheckLeaf {
                    name: "bazel-build-test".to_owned(),
                    verdict,
                    timestamp: Some("2026-12-14T01:00:00Z".to_owned()),
                    url: Some(url.to_owned()),
                }],
                contexts_truncated: false,
            }],
        }
    }

    #[tokio::test]
    async fn verified_main_red_moves_revision_to_waiting_and_refunds_budget() {
        let (db, harness, parent_id, revision_id, exec) = setup_ci_fix_declared_main_red();
        assert_eq!(db.get_ci_attempts_used(&parent_id).unwrap(), 1);
        let probe = StubMainCiProbe::ok(main_snapshot(
            LeafVerdict::Fail {
                conclusion: "FAILURE".to_owned(),
            },
            "98d12bff94ab1234567890abcdef1234567890ab",
            "https://buildkite.com/spinyfin/mono/builds/36089",
        ));

        harness
            .handler
            .finalize_declared_blocked_with_main_probe(&exec, &probe)
            .await;

        let rev = task_row(&db, &revision_id);
        assert_eq!(rev.status, TaskStatus::Blocked);
        assert_eq!(rev.blocked_reason.as_deref(), Some(BLOCKED_REASON_WAITING_MAIN_CI));
        assert_eq!(rev.blocked_detail.as_deref(), Some("main red: bazel-build-test"));
        assert_eq!(db.get_ci_attempts_used(&parent_id).unwrap(), 0);
        // Failed attempt is preserved, not suppressed.
        let ended = db.get_execution(&exec.id).unwrap();
        assert_eq!(ended.status, ExecutionStatus::Failed);
        assert!(
            db.active_main_red_for_check("spinyfin/mono", "bazel-build-test")
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn unverified_main_green_falls_back_to_normal_failure_and_keeps_budget() {
        let (db, harness, parent_id, revision_id, exec) = setup_ci_fix_declared_main_red();
        let probe = StubMainCiProbe::ok(main_snapshot(
            LeafVerdict::Pass,
            "1111111111111111111111111111111111111111",
            "https://buildkite.com/spinyfin/mono/builds/36100",
        ));

        harness
            .handler
            .finalize_declared_blocked_with_main_probe(&exec, &probe)
            .await;

        let rev = task_row(&db, &revision_id);
        assert_eq!(rev.status, TaskStatus::Blocked);
        assert_eq!(rev.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert!(
            rev.operator_question.is_some(),
            "the unverified blocker needs a decision"
        );
        assert_eq!(db.get_ci_attempts_used(&parent_id).unwrap(), 1);
        assert!(
            db.active_main_red_for_check("spinyfin/mono", "bazel-build-test")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn unreadable_main_ci_fails_loudly_instead_of_silent_waiting() {
        let (db, harness, parent_id, revision_id, exec) = setup_ci_fix_declared_main_red();
        let probe = StubMainCiProbe::err("GitHub GraphQL 502 Bad Gateway");

        let outcome = harness
            .handler
            .finalize_declared_blocked_with_main_probe(&exec, &probe)
            .await;

        let rev = task_row(&db, &revision_id);
        assert_eq!(rev.status, TaskStatus::Blocked);
        assert_eq!(rev.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert!(
            rev.operator_question.is_some(),
            "the unverified blocker needs a decision"
        );
        assert_eq!(db.get_ci_attempts_used(&parent_id).unwrap(), 1);
        assert!(
            db.active_main_red_for_check("spinyfin/mono", "bazel-build-test")
                .unwrap()
                .is_none()
        );
        let StopOutcome::RunDoneDeclaredWithoutDelivery { detail } = outcome else {
            panic!("expected RunDoneDeclaredWithoutDelivery, got {outcome:?}");
        };
        assert!(
            detail.contains("Could not read main CI status"),
            "expected loud failure diagnostic, got: {detail}"
        );
        assert!(
            rev.blocked_detail
                .as_deref()
                .unwrap_or_default()
                .contains("Could not read main CI status"),
            "expected loud failure diagnostic on task, got: {:?}",
            rev.blocked_detail
        );
    }

    #[tokio::test]
    async fn design_question_revision_scan_requires_design_chain_and_flag() {
        use crate::work::CreateProjectInput;
        use boss_execution_contracts::NoopExecutionPublisher;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDetection(AtomicUsize);

        #[async_trait]
        impl boss_observation_contracts::AttentionsDetection for CountingDetection {
            async fn reconcile_design_doc_questions(
                &self,
                _: &crate::work::WorkDb,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> boss_observation_contracts::AttentionsCreated {
                self.0.fetch_add(1, Ordering::SeqCst);
                None
            }

            async fn reconcile_task_followups(
                &self,
                _: &crate::work::WorkDb,
                _: &str,
                _: &str,
                _: Option<&std::path::Path>,
            ) -> boss_observation_contracts::AttentionsCreated {
                None
            }
        }

        let db = Arc::new(WorkDb::open_in_memory().unwrap());
        let product = db
            .create_product(CreateProductInput {
                name: "Mono".into(),
                repo_remote_url: Some("https://github.com/spinyfin/mono.git".into()),
                ..Default::default()
            })
            .unwrap();
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Design")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let design = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == TaskKind::Design)
            .unwrap();
        let pr_url = "https://github.com/spinyfin/mono/pull/500";
        db.update_work_item(
            &design.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&design.id)
                    .description("design revision")
                    .build(),
                &checker,
            )
            .unwrap();
        let revision_execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();

        let detection = Arc::new(CountingDetection(AtomicUsize::new(0)));
        let mut collaborators = CompletionCollaborators::noop();
        collaborators.attentions_detection = detection.clone();
        let dir = tempfile::tempdir().unwrap();
        let flags = crate::feature_flags::FeatureFlagsStore::new(dir.path().join("feature-flags.toml"));
        let publisher = NoopExecutionPublisher;

        run_declared_delivery_doc_link_detection(
            &db,
            &collaborators,
            &publisher,
            &flags,
            dir.path(),
            &revision_execution,
            pr_url,
        )
        .await;
        assert_eq!(detection.0.load(Ordering::SeqCst), 1);

        db.set_metadata(boss_work_db::flags::DESIGN_QUESTION_CARDS.name, "false")
            .unwrap();
        run_declared_delivery_doc_link_detection(
            &db,
            &collaborators,
            &publisher,
            &flags,
            dir.path(),
            &revision_execution,
            pr_url,
        )
        .await;
        assert_eq!(
            detection.0.load(Ordering::SeqCst),
            1,
            "flag-off design revisions must not invoke the detector"
        );

        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Implementation")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            boss_protocol::WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(pr_url.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let implementation_revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore.id)
                    .description("implementation revision")
                    .build(),
                &checker,
            )
            .unwrap();
        let implementation_execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&implementation_revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        run_declared_delivery_doc_link_detection(
            &db,
            &collaborators,
            &publisher,
            &flags,
            dir.path(),
            &implementation_execution,
            pr_url,
        )
        .await;
        assert_eq!(
            detection.0.load(Ordering::SeqCst),
            1,
            "implementation revisions must not invoke the design detector"
        );
    }

    #[tokio::test]
    async fn needs_primary_head_gates_on_flag_or_unpublished_owned_draft() {
        let (db, _harness, parent_id, _revision_id, _exec) = setup_ci_fix_declared_main_red();
        let dir = tempfile::tempdir().unwrap();
        let flags = crate::feature_flags::FeatureFlagsStore::new(dir.path().join("feature-flags.toml"));
        let pr_url = "https://github.com/spinyfin/mono/pull/999";

        // Flag on -> always true.
        flags
            .set(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG, true)
            .unwrap();
        assert!(needs_primary_head_for(&db, &flags, pr_url));

        // Flag off with neither owned draft nor intent -> false.
        flags
            .set(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG, false)
            .unwrap();
        assert!(!needs_primary_head_for(&db, &flags, pr_url));

        // Flag off with intent only -> false (no owned publication row yet).
        db.record_draft_pr_intent(&parent_id, false).unwrap();
        assert!(!needs_primary_head_for(&db, &flags, pr_url));
        db.clear_draft_pr_intent(&parent_id).unwrap();

        // Flag off with owned unpublished non-manual draft -> true.
        db.record_draft_pr_created(pr_url, &parent_id, false).unwrap();
        assert!(needs_primary_head_for(&db, &flags, pr_url));

        // Flag off with owned manual draft -> false.
        db.require_manual_draft_publication(pr_url).unwrap();
        assert!(!needs_primary_head_for(&db, &flags, pr_url));

        // Flag off with owned already-published draft -> false.
        let published_url = "https://github.com/spinyfin/mono/pull/1000";
        db.record_draft_pr_created(published_url, &parent_id, false).unwrap();
        db.record_draft_pr_published(published_url, Some("abc"), "test")
            .unwrap();
        assert!(!needs_primary_head_for(&db, &flags, published_url));
    }
}
