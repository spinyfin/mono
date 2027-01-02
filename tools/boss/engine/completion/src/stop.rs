//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;

/// How Stop attributed the live PR head seen through a staged or
/// proposal URL. The SHA-delta arm uses the same publication check.
enum StagedRevisionHeadAttribution {
    /// Live head matches a commit this run is known to have published.
    OwnPush,
    /// Live head is someone else's; the nudge baseline absorbed it.
    Absorbed,
    /// The live head could not be read; contributed head left unset.
    Unread,
    /// Live head equals the nudge baseline and is not a known publication.
    /// Do not stamp or absorb; still attempt finalize so the contribution
    /// gate can refuse an unchanged SHA.
    Unchanged,
}

impl WorkerCompletionHandler {
    /// Handle a worker turn ending for `execution_id`. Returns the outcome
    /// classification so callers can log/test what happened.
    ///
    /// The trigger is the **driver-supplied** turn boundary: the sole caller,
    /// `app::worker_events::dispatch_completion_on_stop`, gates on
    /// [`crate::driver::AgentDriver::turn_boundary`] rather than on the
    /// `WorkerEvent::Stop` variant that exists only because Claude Code fires
    /// a `Stop` hook into the `boss-event` shim. A driver whose turn ends via
    /// some other channel (Codex's native `turn.completed`) reaches this
    /// handler through that seam, unchanged.
    ///
    /// The `on_stop` / [`StopOutcome`] naming is deliberately kept: it is the
    /// vocabulary of the whole completion subsystem and its call sites, and
    /// renaming it would churn far more than it clarifies.
    pub async fn on_stop(&self, execution_id: &str) -> StopOutcome {
        self.on_stop_with_turn_end(execution_id, None).await
    }

    /// The per-execution lock serializing Stop boundary decisions and
    /// `run_done` declaration finalizes. Weak entries let the lock go away
    /// after the last in-flight holder finishes.
    pub(super) fn boundary_lock(&self, execution_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.stop_locks.lock().expect("stop locks poisoned");
        locks.retain(|_, lock| lock.strong_count() > 0);
        match locks.get(execution_id).and_then(std::sync::Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(execution_id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        }
    }

    /// Same as [`Self::on_stop`], but additionally takes the driver-resolved
    /// [`crate::driver::TurnEnd`] for the Stop that triggered this call —
    /// the production call site
    /// (`app::worker_events::dispatch_completion_on_stop`) always
    /// has one via `events_socket::IncomingHookEvent::turn_boundary`;
    /// `on_stop` passes `None` for every existing (pre-Codex) caller that
    /// has no such signal to offer, which preserves their behaviour exactly.
    ///
    /// `turn_end` is consulted only for
    /// [`boss_protocol::StopReason::Other`] — the driver's own signal that
    /// this Stop is an unrecoverable error, not a clean completion or an
    /// awaiting-input pause — see `on_stop_inner`'s early gate.
    pub async fn on_stop_with_turn_end(
        &self,
        execution_id: &str,
        turn_end: Option<&crate::driver::TurnEnd>,
    ) -> StopOutcome {
        self.on_stop_with_turn_end_deferrable(execution_id, turn_end, false)
            .await
    }

    /// Same as [`Self::on_stop_with_turn_end`], but lets the caller withhold
    /// only the terminal PR-detection/nudge/park decision inside
    /// `on_stop_inner` — everything upstream of that decision (the
    /// stale-Stop guard, the `stop_seen` stamp, `StopReason::Other`
    /// handling, and the kind-specific finalizers) still runs.
    ///
    /// `defer_finalization` is `true` only when the pre-completion probe
    /// pass in
    /// `app::worker_events::dispatch_worker_event_fanout` delivered
    /// a probe for this same boundary — see that function's doc comment for
    /// why the terminal decision (and only the terminal decision) must wait
    /// for the turn the delivered probe earns the worker.
    pub async fn on_stop_with_turn_end_deferrable(
        &self,
        execution_id: &str,
        turn_end: Option<&crate::driver::TurnEnd>,
        defer_finalization: bool,
    ) -> StopOutcome {
        // Serialize boundary decisions for each execution, including refusal
        // (which consumes a declaration) and acceptance. Weak entries let the
        // lock go away after the last in-flight boundary finishes.
        let lock = self.boundary_lock(execution_id);
        let _boundary = lock.lock().await;
        // Keep the completion decision's large future out of each caller's
        // state machine and stack frame, including hook fanout paths with
        // many awaits.
        let outcome = on_heap(|| self.on_stop_inner(execution_id, turn_end, defer_finalization)).await;
        // `ci_remediation` (retrigger-kind only; fix-kind now dispatches through
        // revision_implementation) gets the catch-all finalizer on Stop.
        if let Ok(execution) = self.work_db.get_execution(execution_id) {
            if execution.kind == ExecutionKind::CiRemediation {
                on_heap(|| self.finalize_ci_remediation_attempt(&execution, &outcome)).await;
            }
            // Conflict resolution now dispatches through
            // `revision_implementation` (the legacy `conflict_resolution`
            // kind is kept for fallback). Either kind that stops without a
            // push must retire its `conflict_resolutions` ledger row, or
            // the attempt strands `pending` forever — the stall the
            // operator sees as "revision tasks that do nothing", and the
            // reason the engine later re-mints a fresh conflict revision
            // once `main` moves again.
            if matches!(
                execution.kind,
                ExecutionKind::RevisionImplementation | ExecutionKind::ConflictResolution
            ) {
                on_heap(|| self.finalize_conflict_resolution_attempt(&execution, &outcome)).await;
            }
        }
        outcome
    }

    /// Layer-2 defence-in-depth for the staged-PR-URL primary path:
    /// choose a staged PR belonging to a primary execution of this work item,
    /// preferring the current execution's branch over a predecessor's branch.
    ///
    /// Shared by `on_stop_inner`'s primary path, `recheck_for_pr`'s mirror
    /// of it, the capture-time verification the hook dispatcher spawns, and
    /// the `run_done` declaration path; `log_ctx` is the message prefix
    /// distinguishing them. Returns `None` when nothing is staged, when
    /// every candidate definitively fails the branch check (each is evicted
    /// from the cache and `PR_RECHECK_STAGED_BRANCH_MISMATCH` incremented),
    /// or when verification fails transiently for every remaining candidate
    /// (those are KEPT so the next pass can retry).
    ///
    /// A publish command's output can carry several PR URLs (a follow-up
    /// body cites its origin PR), so the cache stages all of them and this
    /// is the only place that chooses: by `headRefName`, never by text
    /// position. The chosen URL is recorded as branch-verified so later
    /// consumers — the declaration path in particular — need no further
    /// GitHub call.
    pub(super) async fn verified_staged_pr_url(
        &self,
        execution_id: &str,
        execution: &crate::work::WorkExecution,
        log_ctx: &str,
    ) -> Option<String> {
        let entry = self.staged_pr_urls.get_entry(execution_id)?;
        // A live toggle also excludes reports staged before the toggle.
        // Keep the original cache intact so rollback can still read them.
        let candidates: Vec<_> = entry
            .candidates()
            .into_iter()
            .filter(|url| {
                !self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
                    || entry.origin_for(url) == crate::pr_url_capture::StagedPrUrlOrigin::Hook
            })
            .collect();
        if entry.branch_verified && candidates.contains(&entry.pr_url) {
            return Some(entry.pr_url);
        }
        // `RevisionImplementation` executions push to the CHAIN ROOT's
        // existing branch, never one derived from their own execution
        // id. `expected_branch_name(execution_id, ...)` computes a
        // branch that structurally never exists for a revision, so the
        // work-item-suffix check below would always "mismatch" and
        // discard a legitimate staged URL (2026-07-14 incident,
        // exec_18c2124d2f06d768_106d: `cube pr update`'s printed URL —
        // the chain root's real PR — was dropped here, and the
        // fallthrough to the SHA-delta gate is what actually caused the
        // stall). Verify against the resolved bound PR instead: the
        // URL a compliant `cube pr update` call prints for a revision
        // IS the chain root's PR.
        if execution.kind == ExecutionKind::RevisionImplementation {
            return match self.resolve_bound_pr_url(execution) {
                Some(bound_url) => {
                    let mut matched = None;
                    for staged_url in &candidates {
                        match self.check_pr_url_deliverable(execution, staged_url, log_ctx).await {
                            PrUrlDeliverable::Associated { .. } => {
                                matched = Some(staged_url.clone());
                                break;
                            }
                            PrUrlDeliverable::Unassociated | PrUrlDeliverable::Undecided => {}
                        }
                    }
                    if let Some(url) = matched {
                        self.staged_pr_urls.mark_branch_verified(execution_id, &url);
                        Some(url)
                    } else {
                        tracing::warn!(
                            execution_id,
                            staged_pr_urls = ?candidates,
                            bound_pr_url = %bound_url,
                            "pr_recheck_staged_branch_mismatch: no staged PR URL matches the revision's bound (chain root) PR; dropping staged URLs",
                        );
                        PR_RECHECK_STAGED_BRANCH_MISMATCH.inc(&self.metrics);
                        self.staged_pr_urls.forget(execution_id);
                        None
                    }
                }
                None => {
                    // No bound PR resolvable (execution.pr_url not
                    // stamped and the chain-root lookup failed). A lone
                    // candidate is unambiguous; with several there is
                    // nothing to choose by except text position, which
                    // is exactly how an echoed origin PR gets bound — so
                    // treat them as unverifiable and leave recovery to
                    // the SHA-delta and Stop paths.
                    match candidates.as_slice() {
                        [only] => Some(only.clone()),
                        _ => None,
                    }
                }
            };
        }

        let expected_branch = expected_branch_name(
            execution_id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        );
        // A resumed execution's PR is on its predecessor's branch: accept any
        // primary execution branch of the same work item. The per-candidate
        // check is shared with the `pr_created` proposal path.
        let mut own_candidate = None;
        let mut predecessor_candidate = None;
        let mut rejected_candidates = Vec::new();
        for staged_url in candidates {
            match self.check_pr_url_deliverable(execution, &staged_url, log_ctx).await {
                PrUrlDeliverable::Associated { head_ref } => {
                    let is_own = head_ref
                        .as_deref()
                        .is_some_and(|head| super::branches_identify_same_work_item(head, &expected_branch));
                    if is_own {
                        own_candidate.get_or_insert(staged_url);
                    } else {
                        predecessor_candidate.get_or_insert(staged_url);
                    }
                }
                PrUrlDeliverable::Unassociated => {
                    PR_RECHECK_STAGED_BRANCH_MISMATCH.inc(&self.metrics);
                    rejected_candidates.push(staged_url);
                }
                PrUrlDeliverable::Undecided => {
                    // Transient API failure: cannot verify this candidate on
                    // this pass, but do NOT discard it. On the next pass the
                    // candidate is still staged and verification is retried —
                    // dropping here would strand the worker if the cold path
                    // also fails. A definitive mismatch (Unassociated) evicts
                    // after selection.
                }
            }
        }
        let selected = own_candidate.or(predecessor_candidate);
        for rejected in rejected_candidates {
            self.staged_pr_urls.evict_candidate(execution_id, &rejected);
        }
        if let Some(ref url) = selected {
            self.staged_pr_urls.mark_branch_verified(execution_id, url);
        }
        selected
    }

    /// Capture-time branch verification, spawned by the `PostToolUse` hook
    /// dispatcher right after it stages the URL candidate(s) a `gh pr` /
    /// `cube pr` command printed. Runs off the hook path so a slow GitHub
    /// call never delays event fan-out.
    ///
    /// Resolves the binding early — the candidate whose PR head is this
    /// execution's branch is marked verified and the rest are evicted — so
    /// the `run_done` declaration path usually finds an already-verified
    /// entry and needs no GitHub call of its own. For a publishing command
    /// (`finalization_armed`) it then captures review-guide source material
    /// for the *verified* PR; capturing for an unverified URL is what
    /// produced the "canonical PR … is already associated with root task …"
    /// warning on the mis-bound follow-ups.
    pub async fn verify_staged_pr_url_after_capture(&self, execution_id: &str, finalization_armed: bool) {
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "pr_url_capture: execution unknown; skipping capture-time branch verification",
                );
                return;
            }
        };
        let Some(verified_url) = self
            .verified_staged_pr_url(execution_id, &execution, "capture-time verification")
            .await
        else {
            tracing::info!(
                execution_id,
                "pr_url_capture: no staged candidate verified against this execution's branch yet",
            );
            return;
        };
        tracing::info!(
            execution_id,
            pr_url = %verified_url,
            "pr_url_capture: staged PR URL verified against this execution's branch",
        );
        if let Some(states) = &self.live_worker_states {
            states.set_pr_url_for_run(execution_id, Some(verified_url.clone()));
        }
        if finalization_armed {
            // Publication must bind before review outcomes: outcomes need the
            // remediation PR, and run_done cannot proceed without outcomes.
            if execution.kind != ExecutionKind::RevisionImplementation
                && let Err(err) = self
                    .bind_published_pr_url(&execution.work_item_id, Some(execution_id), &verified_url)
                    .await
            {
                tracing::warn!(execution_id, ?err, "publication PR binding failed; retained for retry");
            }
            self.reconcile_review_guide_source_for_execution(
                execution_id,
                &verified_url,
                crate::work::PrSourceCaptureTrigger::Creation,
            );
        }
    }

    async fn bind_published_pr_url(&self, task_id: &str, execution_id: Option<&str>, url: &str) -> Result<()> {
        let proof = self
            .work_db
            .verify_published_pr(task_id, url, false, self.pr_state_checker.clone())
            .await?;
        match execution_id {
            Some(exec_id) => {
                self.work_db.bind_published_pr_for_execution(&proof, exec_id)?;
            }
            None => {
                self.work_db.bind_published_pr(&proof)?;
            }
        }
        Ok(())
    }

    /// Recover publication before outcome validation, including after a missed
    /// hook or engine restart. This binds evidence only; the worker stays live.
    pub async fn bind_published_pr_before_outcomes(&self, execution_id: &str) -> Result<()> {
        let execution = self.work_db.get_execution(execution_id)?;
        if execution.kind == ExecutionKind::RevisionImplementation || self.resolve_bound_pr_url(&execution).is_some() {
            return Ok(());
        }
        self.stage_pr_url_from_artifact(&execution);
        if let Some(url) = self
            .verified_staged_pr_url(execution_id, &execution, "review outcomes publication")
            .await
        {
            return self
                .bind_published_pr_url(&execution.work_item_id, Some(execution_id), &url)
                .await;
        }
        // An outcome submission can precede hook delivery, and a restart can
        // lose the cache. Recover only through recorded execution branches.
        for branch in self.work_item_branches(&execution) {
            if let PrStatus::Fresh { url } = tokio::time::timeout(
                crate::work::PR_QUERY_TIMEOUT,
                self.pr_detector.detect_pr(&execution.repo_remote_url, &branch),
            )
            .await
            .context("Publication lookup timed out")??
            {
                return self
                    .bind_published_pr_url(&execution.work_item_id, Some(execution_id), &url)
                    .await;
            }
        }
        Ok(())
    }

    /// Commits this workspace is known to have: working copy, its parent, and
    /// the execution's publication bookmarks. Empty when the workspace is
    /// missing or `jj` cannot answer, so callers fall back to staged-push
    /// evidence.
    async fn local_published_heads(&self, execution: &crate::work::WorkExecution) -> Vec<String> {
        let Some(path) = execution.workspace_path.as_deref().filter(|path| !path.is_empty()) else {
            return Vec::new();
        };
        let path = std::path::Path::new(path);
        if !path.is_dir() {
            return Vec::new();
        }
        let mut revsets = vec!["@".to_owned(), "@-".to_owned()];
        for branch in self.work_item_branches(execution) {
            if !revsets.contains(&branch) {
                revsets.push(branch);
            }
        }
        const LOCAL_HEAD_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        tokio::time::timeout(LOCAL_HEAD_LOOKUP_TIMEOUT, async {
            use boss_engine_recovery::execution_bookmark::{Jj, LocalJj};
            let mut heads = Vec::new();
            for revset in &revsets {
                if let Ok(sha) = LocalJj
                    .run(path, &["log", "-r", revset, "--no-graph", "-T", "commit_id"])
                    .await
                {
                    let sha = sha.trim();
                    if !sha.is_empty() && !heads.iter().any(|head| head == sha) {
                        heads.push(sha.to_owned());
                    }
                }
            }
            heads
        })
        .await
        .unwrap_or_default()
    }

    /// Whether `live_head` is a commit this run is known to have published.
    async fn revision_head_is_known_publication(
        &self,
        execution: &crate::work::WorkExecution,
        live_head: &str,
        push_staged: bool,
        retained_head: Option<&str>,
    ) -> bool {
        if retained_head == Some(live_head) {
            return true;
        }
        if self
            .local_published_heads(execution)
            .await
            .iter()
            .any(|head| head == live_head)
        {
            return true;
        }
        // Staged push stands in for the push output's new ref; the cache
        // does not store that SHA. An overwrite after the worker's own
        // push can still match this boolean.
        push_staged
    }

    /// Best-effort: resolve the PR head the given staged URL is about to be
    /// finalized against and stamp `revision_stop_contributed_head` only when
    /// that head is a commit this run published. An unmatched live head is
    /// absorbed as an outside push so later SHA-delta / no-op checks do not
    /// treat it as this run's contribution. Mirrors the stamp the SHA-delta
    /// arm performs for its own path; the staged-URL arm needs its own copy
    /// because — for a revision — it is the dominant Stop path and the
    /// SHA-delta arm is never reached from it.
    async fn stamp_revision_stop_contributed_head_from_staged_url(
        &self,
        execution_id: &str,
        execution: &crate::work::WorkExecution,
        staged_url: &str,
    ) -> StagedRevisionHeadAttribution {
        let repo_slug = match parse_repo_slug(&execution.repo_remote_url) {
            Ok(slug) => slug,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "stop event: cannot parse repo slug; revision_stop_contributed_head not stamped",
                );
                return StagedRevisionHeadAttribution::Unread;
            }
        };
        let Some(pr_number) = pr_number_from_url(staged_url) else {
            tracing::warn!(
                execution_id,
                staged_pr_url = %staged_url,
                "stop event: cannot parse PR number from staged URL; revision_stop_contributed_head not stamped",
            );
            return StagedRevisionHeadAttribution::Unread;
        };
        let head_now = match self.branch_verifier.fetch_pr_head_oid(&repo_slug, pr_number).await {
            Ok(oid) => oid,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    staged_pr_url = %staged_url,
                    ?err,
                    "stop event: failed to fetch PR head for revision_stop_contributed_head stamp",
                );
                return StagedRevisionHeadAttribution::Unread;
            }
        };
        let attribute_to_known_publication = self
            .feature_flags
            .is_enabled(&crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION);
        if attribute_to_known_publication {
            let push_staged = self.staged_revision_pushes.contains(execution_id);
            let retained_head = if self
                .feature_flags
                .is_enabled(&crate::flags::RETAIN_REPAIR_PUSH_EVIDENCE)
            {
                match self.work_db.get_revision_stop_contributed_head(execution_id) {
                    Ok(head) => head,
                    Err(err) => {
                        tracing::warn!(execution_id, ?err, "stop event: could not read durable push evidence");
                        return StagedRevisionHeadAttribution::Unread;
                    }
                }
            } else {
                None
            };
            if !self
                .revision_head_is_known_publication(execution, &head_now, push_staged, retained_head.as_deref())
                .await
            {
                let baseline = match self.work_db.execution_pr_nudge_baseline(execution_id) {
                    Ok(head) => head,
                    Err(err) => {
                        tracing::warn!(
                            execution_id,
                            ?err,
                            "stop event: could not read nudge baseline for head attribution"
                        );
                        return StagedRevisionHeadAttribution::Unread;
                    }
                };
                if baseline.as_deref() == Some(head_now.as_str()) {
                    tracing::info!(
                        execution_id,
                        staged_pr_url = %staged_url,
                        head_now = %head_now,
                        "stop event: staged-URL live head is unchanged and not this run's publication"
                    );
                    return StagedRevisionHeadAttribution::Unchanged;
                }
                if let Err(err) = self.work_db.absorb_execution_pr_nudge_baseline(execution_id, &head_now) {
                    tracing::warn!(
                        execution_id,
                        ?err,
                        "stop event: could not record unattributed head movement"
                    );
                    return StagedRevisionHeadAttribution::Unread;
                }
                tracing::info!(
                    execution_id,
                    staged_pr_url = %staged_url,
                    head_now = %head_now,
                    "stop event: staged-URL live head is not this run's publication; absorbing"
                );
                return StagedRevisionHeadAttribution::Absorbed;
            }
        }
        if let Err(err) = self.work_db.set_revision_stop_contributed_head(execution_id, &head_now) {
            tracing::warn!(
                execution_id,
                ?err,
                "stop event: failed to stamp revision_stop_contributed_head; \
                 recheck_for_pr transient-failure recovery may not fire",
            );
        }
        StagedRevisionHeadAttribution::OwnPush
    }

    /// Stage a PR URL the worker delivered over the **structured-output file
    /// contract**, retained for runtime rollback. Returns `true` when a URL
    /// was newly staged.
    ///
    /// The artifact is read and gated exactly like a hook-captured URL
    /// (product-repo check here, branch verification in
    /// [`Self::verified_staged_pr_url`]), then handed to the same staging
    /// cache, so everything downstream is identical no matter which channel
    /// produced it. First-writer-wins is preserved: a URL the `PostToolUse`
    /// stream already captured from `gh pr create`'s own stdout is stronger
    /// evidence than a file the worker wrote by hand, and stays.
    pub(super) fn stage_pr_url_from_artifact(&self, execution: &crate::work::WorkExecution) -> bool {
        if self.feature_flags.worker_terminal_policy().proposal_only_pr_reports {
            return false;
        }
        let payload = match crate::structured_output::read_json::<crate::structured_output::PrUrlPayload>(
            &self.structured_output_dir,
            &execution.id,
            crate::structured_output::StructuredOutputKind::PrUrl,
        ) {
            Ok(Some(payload)) => payload,
            Ok(None) => return false,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    error = %err,
                    "pr_url_capture: PR-URL artifact present but did not validate; ignoring",
                );
                return false;
            }
        };
        if !self.stage_validated_pr_url(
            execution,
            &payload.pr_url,
            "structured-output artifact",
            crate::pr_url_capture::StagedPrUrlOrigin::Artifact,
        ) {
            return false;
        }
        PR_URL_CAPTURE_ARTIFACT_HIT.inc(&self.metrics);
        true
    }

    /// Stage a PR URL recovered from the worker's prose by the **run's own
    /// driver's** fallback producer — for Claude, the "print the PR URL on
    /// its own line as the final thing in your final response" convention.
    /// Returns `true` when a URL was newly staged.
    ///
    /// Consulted only after the artifact and the hook stream have both come up
    /// empty, and only for a parked worker, because it costs a transcript read
    /// and the alternative it competes with is the far more expensive cold-path
    /// `detect_pr` reconstruction.
    async fn stage_pr_url_from_driver_prose(&self, execution: &crate::work::WorkExecution) -> bool {
        if self.feature_flags.worker_terminal_policy().proposal_only_pr_reports {
            return false;
        }
        let (driver, transcript) = self.read_final_triage_message_with_driver(&execution.id).await;
        let Some(text) = transcript.into_message() else {
            return false;
        };
        let candidates = crate::driver_transcript::driver_or_default(driver.as_deref())
            .structured_output_fallback(crate::structured_output::StructuredOutputKind::PrUrl, &text);
        let staged = candidates
            .iter()
            .filter_map(|c| serde_json::from_str::<crate::structured_output::PrUrlPayload>(&c.payload).ok())
            .any(|payload| {
                self.stage_validated_pr_url(
                    execution,
                    &payload.pr_url,
                    "driver final-message producer",
                    crate::pr_url_capture::StagedPrUrlOrigin::DriverProse,
                )
            });
        if staged {
            PR_URL_CAPTURE_DRIVER_FALLBACK_HIT.inc(&self.metrics);
        }
        staged
    }

    /// Gate a **self-reported** `pr_url` (artifact or final message) and stage
    /// it. Returns `true` only when this call is what put a URL in the cache.
    ///
    /// Two gates, then the shared staging cache:
    ///
    /// 1. **Never for a revision.** A `revision_implementation` worker pushes
    ///    to the chain root's existing PR, so it can name that URL truthfully
    ///    while having pushed nothing — and a staged URL finalises the
    ///    revision. Push evidence for a revision comes from the SHA-delta gate
    ///    comparing GitHub's head SHA, which is exactly the "revision tasks
    ///    that do nothing" stall these channels must not reopen. The
    ///    `PostToolUse` capture is different in kind: it sees a real
    ///    `cube pr update` invocation, not a claim about one.
    /// 2. **Product-repo gate**, mirroring the `PostToolUse` capture path: a
    ///    worker running tests can emit fixture URLs, and without this check
    ///    those would bind to the work item as if they were real PRs.
    fn stage_validated_pr_url(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        source: &str,
        origin: crate::pr_url_capture::StagedPrUrlOrigin,
    ) -> bool {
        if execution.kind == ExecutionKind::RevisionImplementation {
            tracing::debug!(
                execution_id = %execution.id,
                pr_url = %pr_url,
                source,
                "pr_url_capture: ignoring self-reported URL for a revision — push evidence comes from the SHA-delta gate",
            );
            return false;
        }
        if let Err(reason) = crate::pr_url_capture::validate_pr_url(pr_url, &execution.repo_remote_url) {
            tracing::info!(
                execution_id = %execution.id,
                rejected_url = %pr_url,
                %reason,
                source,
                "pr_url_capture: dropping URL — failed product-repo gate",
            );
            return false;
        }
        // Artifact / driver-prose URLs are self-reported publish evidence and
        // must arm finalization. Use the arming path so a prior binding-only
        // observation (`gh pr view`) cannot leave the entry permanently
        // unarmed — `record_if_unset` would return AlreadyStaged and change
        // nothing in that case.
        match self
            .staged_pr_urls
            .record_command_observation_with_origin(&execution.id, pr_url, true, origin)
        {
            crate::pr_url_capture::RecordCommandObservationOutcome::Bound
            | crate::pr_url_capture::RecordCommandObservationOutcome::Armed
            | crate::pr_url_capture::RecordCommandObservationOutcome::CandidateAdded => {
                tracing::info!(
                    execution_id = %execution.id,
                    pr_url = %pr_url,
                    source,
                    "pr_url_capture: staged PR URL candidate (binding decided by branch verification)",
                );
                true
            }
            crate::pr_url_capture::RecordCommandObservationOutcome::Unchanged => {
                tracing::debug!(
                    execution_id = %execution.id,
                    pr_url = %pr_url,
                    source,
                    "pr_url_capture: ignoring URL (one is already staged for this execution)",
                );
                false
            }
        }
    }

    /// Detect a retired `[effort-escalation]` text marker and send the
    /// corrective nudge. Used by kind-specific finalizers that return before
    /// the generic detect/nudge path, without invoking PR-production logic.
    async fn nudge_legacy_effort_escalation_marker_if_present(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> Option<StopOutcome> {
        let legacy = on_heap(|| self.detect_legacy_effort_escalation_marker(execution)).await;
        if !legacy {
            return None;
        }
        Some(
            on_heap(|| {
                self.nudge_or_park(
                    execution,
                    PROBE_LEGACY_EFFORT_ESCALATION_MARKER,
                    LEGACY_EFFORT_ESCALATION_MARKER_FINGERPRINT,
                    None,
                    StopOutcome::AwaitingInput,
                )
            })
            .await,
        )
    }

    /// Decide what one turn boundary means for `execution_id`.
    ///
    /// Every future awaited here is built by [`on_heap`]. This function has
    /// about sixty await points and a call takes one route through them, but
    /// an unoptimised build reserves stack for all of them at once: each
    /// future awaited in place gets its own slots in this function's frame.
    /// Large callees can exhaust the thread stack before any callee runs.
    /// `Box::pin(child()).await` still builds the child in this frame; see
    /// [`boss_engine_utils::heap_future`]. Await new callees through `on_heap`.
    pub(super) async fn on_stop_inner(
        &self,
        execution_id: &str,
        turn_end: Option<&crate::driver::TurnEnd>,
        defer_finalization: bool,
    ) -> StopOutcome {
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::debug!(
                    execution_id,
                    ?err,
                    "stop event: execution unknown — likely a non-execution worker run"
                );
                return StopOutcome::UnknownExecution;
            }
        };

        // Already completed/failed/cancelled — nothing more to do.
        if !execution.status.is_live() {
            return StopOutcome::AlreadyTerminal;
        }

        // Stale-Stop guard (reused-workspace hook leak): if a newer live
        // execution now occupies this execution's cube workspace, this
        // Stop leaked from a stale `boss-event` hook registration left in
        // the warm-cached workspace. Finalizing here would mis-attribute
        // completion to the wrong run and could release the live run's
        // re-leased workspace. Ignore it; the newest execution's own Stop
        // drives its completion. Belt-and-suspenders with
        // `worker_setup::purge_leaked_worker_hooks`, which stops the leak
        // at the source.
        match self.work_db.execution_superseded_in_workspace(&execution) {
            Ok(true) => {
                tracing::warn!(
                    execution_id,
                    cube_workspace_id = ?execution.cube_workspace_id,
                    "stop event: execution superseded by a newer live execution in the same reused workspace — ignoring stale Stop (reused-workspace hook leak)",
                );
                return StopOutcome::SupersededInWorkspace;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "stop event: superseded-in-workspace check failed; proceeding with completion",
                );
            }
        }

        // Capture whether stop_seen was already set BEFORE stamping it so the
        // SHA-delta gate below can distinguish "first stop" from "subsequent
        // stop" when `attribute_repair_head_to_known_publication` is off.
        // With the flag on, attribution uses known publication instead.
        let already_stop_seen = self.work_db.execution_stop_seen(execution_id).unwrap_or(false);

        // Also cover runs that were already live when the schema upgraded.
        // A Stop is worker activity; a launch timestamp alone is not, because
        // failed pre-start attempts retain it while awaiting another attempt.
        if self
            .feature_flags
            .is_enabled(&crate::flags::PIN_EXECUTION_PR_HEAD_START)
            && let Err(err) = self.work_db.pin_execution_pr_head_before(execution_id)
        {
            tracing::warn!(execution_id, ?err, "stop event: could not pin starting commit");
            return StopOutcome::DbError;
        }

        // Stamp the stop_seen marker so the merge poller's SHA-delta gate
        // knows at least one Stop boundary has been observed for this
        // execution. Best-effort — failure does not block the rest of
        // on_stop_inner.
        //
        // Note: waiting_human is set immediately at pane spawn
        // (PaneSpawnRunner), so it does NOT indicate a terminal worker. The
        // Stop hook fires after every assistant turn. stop_seen = true means
        // "at least one turn boundary has been observed" — not "worker is done."
        if let Err(err) = self.work_db.set_execution_stop_seen(execution_id) {
            tracing::warn!(
                execution_id,
                ?err,
                "stop event: failed to stamp stop_seen; SHA-delta recovery gate may not fire"
            );
        }

        // A `progression` execution holds no checkout and never opens a PR. Its
        // Stop only finalizes the run; the stuck item it was sent to diagnose
        // must not enter PR detection, the nudge loop, the driver-error
        // finalizer (which files an attention that resolves onto the item) or
        // the no-op finalizer (which can close a PR-less item as done), so this
        // branch precedes all of them. A driver-reported fatal error is
        // recorded as a failed progression run, never against the item.
        if execution.kind == ExecutionKind::Progression {
            if let Some(outcome) = on_heap(|| self.nudge_legacy_effort_escalation_marker_if_present(&execution)).await {
                return outcome;
            }
            let driver_error = if turn_end.map(|end| end.reason) == Some(boss_protocol::StopReason::Other) {
                let recovered = on_heap(|| self.recover_fatal_driver_detail(execution_id)).await;
                if let (Some(signal), Some(driver)) = (&recovered.signal, recovered.driver_name.as_deref())
                    && let Err(err) =
                        self.work_db
                            .record_driver_exhaustion(driver, &execution.id, signal, recovered.now_epoch_s)
                {
                    tracing::warn!(
                        execution_id,
                        ?err,
                        "could not record driver exhaustion for a failed progression run"
                    );
                }
                Some(recovered.detail_for_progression())
            } else {
                None
            };
            return on_heap(|| self.finalize_progression(&execution, driver_error.as_deref())).await;
        }

        // Driver-reported fatal error (StopReason::Other): the run's driver
        // — today, Codex's rollout `task_complete.error` or a stdout
        // `turn.failed` / fatal `error` envelope — has told us this Stop is
        // not a clean completion, an interruption, or an awaiting-input
        // pause, but an unrecoverable error the worker process already
        // exited on. Fail loudly here, before ANY kind-specific finalizer
        // (automation triage, answer-agent, pr_review) or the generic nudge
        // loop below gets a chance to treat the dead process as idle and
        // either wait for a result it can never produce or re-prompt a pane
        // that is no longer there. This is the fix for the incident where a
        // codex pr_review worker died on an HTTP 400, the engine read the
        // clean turn boundary as a normal idle worker, and nudged (and kept
        // renudging) an already-exited process while its cube lease leaked.
        if turn_end.map(|end| end.reason) == Some(boss_protocol::StopReason::Other) {
            let recovered = on_heap(|| self.recover_fatal_driver_detail(execution_id)).await;
            if recovered.signal.is_some() {
                return on_heap(|| self.finalize_provider_limited(&execution, &recovered)).await;
            }
            if execution.kind == ExecutionKind::PrReview
                && let Some(driver) = recovered.driver_name.as_deref()
                && let Ok(Some(reconciled)) = self.work_db.park_review_batch_if_hard_driver_refusal(
                    &execution.id,
                    driver,
                    &recovered.raw,
                    recovered.now_epoch_s,
                )
            {
                let detail = recovered.detail.clone();
                tracing::warn!(
                    execution_id,
                    driver,
                    parked = reconciled.parked,
                    detail,
                    "stop event: review member hit a hard driver refusal; parked batch and released pool reservation",
                );
                let teardown = self.begin_teardown(&execution.id);
                self.staged_pr_urls.forget(&execution.id);
                self.nudge_breaker.forget(&execution.id);
                self.build_wait_tracker.forget(&execution.id);
                self.background_children_tracker.forget(&execution.id);
                self.hold_registry.release(&execution.id);
                crate::structured_output::clear_all(&self.structured_output_dir, &execution.id);
                self.finish_worker_teardown(
                    &execution.id,
                    &execution.work_item_id,
                    execution.cube_lease_id.as_deref(),
                    execution.workspace_path.as_deref().map(std::path::Path::new),
                    "review_driver_refusal_parked",
                    teardown,
                )
                .await;
                self.publisher
                    .publish(
                        &execution.id,
                        &execution.work_item_id,
                        "ready",
                        "review_driver_refusal_parked",
                    )
                    .await;
                return StopOutcome::ProviderLimitRequeued { detail };
            }
            let detail = recovered.detail.clone();
            tracing::error!(
                execution_id,
                kind = %execution.kind,
                detail,
                "stop event: driver reported this turn boundary as an unrecoverable error; \
                 failing the execution instead of nudging a dead process",
            );
            // This early gate runs before `finalize_review_guide` below ever
            // gets a chance to fail the bound attempt (a fatal driver error
            // — e.g. an unavailable Astra/`high` configuration with no
            // fallback — is exactly a "retryable generation failure" per the
            // design, not a state that may leave the attempt stuck
            // `running` forever). Best-effort and non-blocking: the generic
            // execution-row teardown below is the authoritative outcome
            // either way.
            if execution.kind == ExecutionKind::PrReviewGuide
                && let Ok(Some(attempt)) = self.work_db.pr_review_guide_attempt_for_execution(execution_id)
                && let Err(err) = self.work_db.fail_pr_review_guide_attempt(&attempt.id, &detail)
            {
                tracing::warn!(execution_id, attempt_id = %attempt.id, ?err, "review-guide finalizer: failed to record the driver-terminal-error failure");
            }
            return on_heap(|| self.finalize_driver_terminal_error(&execution, &detail)).await;
        }

        // No-op submission waits for this boundary so the driver's abandoned
        // command notifications have been staged. Read the durable declaration
        // here, never a payload cached by an in-flight submit finalizer.
        // Revisions are excluded: they reach `try_revision_no_op` only after
        // the SHA-delta gate, the conflict refusal and the satisfied-deliverable
        // gate, so a declaration can never launder a conflict GitHub still reports.
        if !defer_finalization
            && execution.kind != ExecutionKind::RevisionImplementation
            && self.worker_signalled_no_op(execution_id)
        {
            on_heap(|| self.detect_and_file_unobserved_command_signal(&execution)).await;
            if let Some(refusal) = self.refuse_no_op_declaration(&execution) {
                return on_heap(|| self.nudge_refused_no_op(&execution, refusal)).await;
            }
            let (contribution, attention) = self.declared_run_done_no_op_inputs(&execution);
            return on_heap(|| self.finalize_no_op_completion_retaining(&execution, contribution, attention)).await;
        }

        // Kind-specific finalizers return before the generic detect/nudge
        // path. Catch a retired effort-escalation text marker here so those
        // workers still get the corrective reply, without PR production.
        if matches!(
            execution.kind,
            ExecutionKind::AutomationTriage
                | ExecutionKind::AnswerAgent
                | ExecutionKind::PrReviewGuide
                | ExecutionKind::PrReview
        ) && let Some(outcome) = on_heap(|| self.nudge_legacy_effort_escalation_marker_if_present(&execution)).await
        {
            return outcome;
        }

        // Maint task 6: an `automation_triage` execution never opens a PR.
        // Its Stop is resolved by the marker-protocol outcome detector
        // (`automation: task <id>` / `automation: skip — …`), not by PR
        // detection or the nudge path below. Branch out before any of that.
        if execution.kind == ExecutionKind::AutomationTriage {
            return on_heap(|| self.finalize_automation_triage(&execution)).await;
        }

        // P3b: an `answer_agent` execution never opens a PR either. Its
        // reply — if any — was already posted mid-session via
        // `CommentsPostAnswer` (the `boss comment reply` command), which
        // already completed the `answer_agent_runs` row and transitioned the
        // comment. This just finalises the execution/run rows and, if the
        // agent's session ended without ever posting a reply, resolves the
        // stranded `running` run so the comment doesn't sit in `answering`
        // forever.
        if execution.kind == ExecutionKind::AnswerAgent {
            return on_heap(|| self.finalize_answer_agent(&execution)).await;
        }

        // A `pr_review_guide` execution never opens a PR either. The
        // finalizer publishes the applied `review_guide` proposal bound to
        // this execution's attempt, or fails the attempt if the run ended
        // without a submission.
        if execution.kind == ExecutionKind::PrReviewGuide {
            return on_heap(|| self.finalize_review_guide(&execution)).await;
        }

        // A `pr_review` reviewer execution never opens a PR. It reads
        // the PR diff and emits structured findings; the producing task already
        // advanced to `in_review` on PR-open, so the Stop handler just finalises
        // the reviewer execution (which also parses the ReviewResult and
        // enqueues revisions when warranted).
        if execution.kind == ExecutionKind::PrReview {
            return on_heap(|| self.finalize_pr_review_pass(&execution)).await;
        }

        // Concrete unfinished work must not wait through the generic silence
        // horizon, which live descendants can extend indefinitely. A durable
        // declaration still belongs to the submit finalizer/recovery paths.
        if !defer_finalization
            && self.staged_unobserved_commands.has_unobserved_proposal(execution_id)
            && matches!(self.work_db.execution_run_done_outcome(execution_id), Ok(None))
        {
            on_heap(|| self.detect_and_file_unobserved_command_signal(&execution)).await;
            return on_heap(|| {
                self.nudge_or_park(
                    &execution,
                    "Your turn ended with an unobserved boss propose command. Poll its existing session or cell until it exits and inspect the printed result. If it failed or the session is gone, check the proposal status and retry the submission if needed. Do not infer acceptance from your final summary. Run boss propose commands to completion, including pr-created, wait, and done; if your work is finished, submit the appropriate done outcome as your last action.",
                    crate::nudge::PROPOSAL_OBSERVATION_FINGERPRINT,
                    None,
                    StopOutcome::AwaitingInput,
                )
            })
            .await;
        }

        // Flaky/infra retrigger park (issue #1205): a `ci_remediation`
        // worker that diagnosed the CI failure as infra and re-ran the job
        // (`mark-retriggered`) stamped the `ci_flaky_retriggered` signal on
        // the parent. There is nothing to push, so we MUST NOT fall through
        // to PR detection or the nudge loop — every probe would just
        // re-derive the same verdict and burn worker turns. Park the worker
        // awaiting the CI retry / a human decision. The merge-poller clears
        // the signal and snaps the parent to Review once CI goes green.
        if execution.kind == ExecutionKind::CiRemediation {
            match self
                .work_db
                .has_active_ci_flaky_retrigger_signal(&execution.work_item_id)
            {
                Ok(true) => {
                    let pr_url = self.resolve_bound_pr_url(&execution).unwrap_or_default();
                    tracing::info!(
                        execution_id,
                        work_item_id = %execution.work_item_id,
                        %pr_url,
                        "stop event: parent carries ci_flaky_retriggered signal — parking worker (awaiting CI retry / human decision), not nudging",
                    );
                    return StopOutcome::FlakyRetriggered { pr_url };
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        work_item_id = %execution.work_item_id,
                        ?err,
                        "stop event: flaky-retrigger signal check failed; proceeding with normal completion",
                    );
                }
            }
        }

        // Deferred-for-probe-turn: the pre-completion probe pass delivered a
        // probe into the pane for this same boundary, so the worker is
        // entitled to a turn to act on it before the generic
        // PR-detection/nudge/park decision below runs — that decision is
        // re-evaluated fresh at the `Stop` the granted turn produces.
        // Everything above this point (the stale-Stop guard, the
        // `stop_seen` stamp, `StopReason::Other` handling, and every
        // kind-specific finalizer) has already run unconditionally for this
        // boundary; only the terminal decision below is withheld. See
        // `app::worker_events::dispatch_worker_event_fanout`'s doc
        // comment for the full rationale.
        if defer_finalization {
            tracing::info!(
                execution_id,
                "stop event: deferring the PR-detection/nudge/park decision to the Stop the \
                 just-delivered probe's turn produces",
            );
            return StopOutcome::DeferredForProbeTurn;
        }

        // proposal_channel_error: a `boss propose` submission failed during
        // this execution's Stop-boundary window. File an attention and
        // count it — design §"Failure semantics": "the completion path
        // records proposal_channel_error on the run outcome and files an
        // engine-side attention, so the degradation is recorded, not
        // inferred from prose." Runs ahead of the running-status gate
        // below: read-only against staged in-memory state, never touches
        // PR state. Blockers, effort requests, and deferred-scope records
        // arrive through `boss propose` (applied synchronously at
        // submission); `nudge_or_park` still consults unresolved
        // worker-signal attention items from those proposals.
        on_heap(|| self.detect_and_file_proposal_channel_error(&execution)).await;

        // Codex unobserved-command detection: a `command_execution` that
        // started with no observed completion before this turn boundary
        // (probe 6, exit-code investigation). Read-only against staged
        // in-memory state, never touches PR state, so — like the
        // proposal-channel-error pass above — it is safe ahead of the
        // running-status gate below.
        on_heap(|| self.detect_and_file_unobserved_command_signal(&execution)).await;

        // A probe minted on an earlier Stop can still be sitting undelivered in
        // the run's pending-probe queue (e.g. a `PROBE_NO_PR` nudge whose
        // pane write failed and was requeued for retry on the next
        // Stop). `dispatch_probe_on_stop` pops whatever is queued for a
        // run on *every* Stop, independent of what this Stop's own
        // completion decision was — so without this, a stale nudge could
        // still fire on the very Stop where the worker just reported a
        // blocker or effort-escalation, even though `nudge_or_park`
        // below correctly refuses to queue a *new* one. Drop any stale
        // queued probe now, before the event loop's `dispatch_probe_on_stop`
        // gets a chance to pop it.
        //
        // The discard is recorded against each probe (`Dropped`, with this
        // reason) rather than performed silently: this path is where a
        // coordinator-issued probe accepted with a `next_turn_boundary`
        // commitment can legitimately be thrown away, so it is exactly the
        // path that must be able to explain itself afterwards.
        if let Some(signal) = self.unresolved_worker_signal_reason(&execution) {
            self.probe_queuer.clear_pending_probes(
                execution_id,
                &format!("discarded at a Stop that suppressed nudging: {signal}"),
            );
        }
        // The turn is over: a blocker the worker reported is now all that
        // stands between this run and its slot.
        if let Some(outcome) = on_heap(|| self.settle_worker_signal(&execution, true)).await {
            return outcome;
        }

        if let Some(outcome) = self.hold_for_expired_wait(execution_id) {
            return outcome;
        }
        // PR publication is progress, not completion: an accepted wait must
        // hold before proposal, staged-URL, or SHA-delta inference can close us.
        if let Some(outcome) = self.hold_for_declared_wait(&execution, self.resolve_bound_pr_url(&execution).as_deref())
        {
            // Preserve operator/escalation precedence and publish the wait through
            // the ordinary nudge hold path, retaining the expiry intent above.
            let Some(intent) = self.background_children_tracker.intent(execution_id) else {
                // A concurrent recheck may have retired the expiry intent.
                return outcome;
            };
            return on_heap(|| {
                self.nudge_or_park(
                    &execution,
                    &intent.probe_text,
                    &intent.fingerprint,
                    intent.bound_pr_url.as_deref(),
                    intent.proceed_outcome,
                )
            })
            .await;
        }

        let (proposed_pr_url, pr_created_proposal_row_existed) =
            on_heap(|| self.pr_created_from_proposal(&execution)).await;
        // A stamped delivery must use the same verified report requirement
        // at submission, Stop, and poller recovery, including revisions.
        if proposed_pr_url.is_none()
            && self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
            && matches!(
                self.work_db.execution_run_done_outcome(execution_id),
                Ok(Some(boss_protocol::RunDoneOutcome::Delivered))
            )
        {
            return on_heap(|| self.finalize_declared_delivery(&execution)).await;
        }

        if let Some(proposed_pr_url) = proposed_pr_url {
            tracing::info!(
                execution_id,
                pr_url = %proposed_pr_url,
                "stop event: using PR URL from pr_created worker-proposal row; skipping the staging \
                 cache / cold-reconstruction ladder",
            );
            // A verified declared PR is the progress the produce-a-PR
            // fingerprint exists to detect. Retire that cycle before the
            // run_done hold or finalization, matching the staged-URL arm.
            self.retire_produce_pr_nudge(execution_id);
            let skip_revision_url_finalize = if execution.kind == ExecutionKind::RevisionImplementation {
                match on_heap(|| {
                    self.stamp_revision_stop_contributed_head_from_staged_url(
                        execution_id,
                        &execution,
                        &proposed_pr_url,
                    )
                })
                .await
                {
                    StagedRevisionHeadAttribution::OwnPush | StagedRevisionHeadAttribution::Unchanged => false,
                    StagedRevisionHeadAttribution::Absorbed | StagedRevisionHeadAttribution::Unread => {
                        tracing::info!(
                            execution_id,
                            pr_url = %proposed_pr_url,
                            "stop event: proposal-URL live head is not this run's publication; \
                             falling through to SHA-delta / no-op / nudge path",
                        );
                        true
                    }
                }
            } else if !self.primary_staged_url_may_finalize(
                execution_id,
                &proposed_pr_url,
                crate::recovery::RecoverySource::Proposal,
            ) {
                // A declared PR URL is evidence the PR exists, never that
                // the worker declared the run over. Same gate the staged-URL
                // arm below enforces for a primary execution.
                tracing::info!(
                    execution_id,
                    pr_url = %proposed_pr_url,
                    "stop event: pr_created proposal URL present but no `delivered` run_done \
                     declaration yet; declaration remains required — deferring proposal \
                     finalization",
                );
                return on_heap(|| self.await_run_done_declaration(&execution, &proposed_pr_url, true)).await;
            } else {
                false
            };
            if !skip_revision_url_finalize {
                let proposal_outcome = on_heap(|| {
                    self.finalize_automatic_pr_transition(
                        execution_id,
                        proposed_pr_url.clone(),
                        WorkerPrCompletionTarget::InReview,
                        PR_CREATED_PROPOSAL_STOP_SOURCE,
                    )
                })
                .await;
                if execution.kind != ExecutionKind::RevisionImplementation
                    || !matches!(proposal_outcome, StopOutcome::AwaitingInput)
                {
                    return proposal_outcome;
                }
                tracing::info!(
                    execution_id,
                    pr_url = %proposed_pr_url,
                    "stop event: proposal-URL finalize refused by revision contribution gate; falling through to SHA-delta / no-op / nudge path (incident-004 AI-3)",
                );
            }
        }

        // A remote worker writes this artifact on its own host; collect it
        // before reading so the primary channel remains usable off-host.
        let _ = on_heap(|| {
            self.collect_remote_structured_output(&execution, crate::structured_output::StructuredOutputKind::PrUrl)
        })
        .await;
        // Primary channel: the structured-output PR-URL artifact the worker
        // wrote (file contract — no transcript or hook-stream knowledge
        // needed, so every driver can satisfy it). It fills the same staging
        // cache the hook path does, and loses to an already-staged URL, so
        // this only takes effect where the hook stream produced nothing.
        self.stage_pr_url_from_artifact(&execution);

        // Next: a PR URL already captured from a `PostToolUse` Bash hook
        // event while the worker was still running — but only when that
        // observation was *finalization-armed* (publish/push evidence:
        // `gh pr create`, `cube pr create|update|ensure`, `jj git push`).
        // A bare `gh pr view|list|edit` binds the URL without arming, so
        // Stop must not finalize a revision that only inspected its parent
        // PR and pushed nothing. Layer-2 defence-in-depth: verify the staged
        // PR's headRefName matches this execution's expected branch before
        // finalizing — a mismatch means the URL was captured from an
        // unrelated Bash invocation and must be discarded.
        //
        // The cold-path fallback below remains for engine-restart
        // recovery: if the engine was down when the worker ran
        // `gh pr create`, the in-memory staging cache is empty here
        // and we fall through to `detect_pr` to reconstruct the URL
        // via the GitHub API.
        let staged_armed = self
            .staged_pr_urls
            .get_entry(execution_id)
            .is_none_or(|entry| entry.finalization_armed);
        if staged_armed
            && let Some(staged_url) =
                on_heap(|| self.verified_staged_pr_url(execution_id, &execution, "stop event")).await
        {
            // A verified staged PR is the progress the produce-a-PR
            // fingerprint exists to detect. Retire that cycle before the
            // run_done hold or finalization so a later quiet sweep cannot
            // replay a stale `no_pr` intent.
            self.retire_produce_pr_nudge(execution_id);
            tracing::info!(
                execution_id,
                pr_url = %staged_url,
                "stop event: using PR URL captured from worker hook stream (primary path); skipping detector",
            );
            PR_URL_CAPTURE_PRIMARY_HIT.inc(&self.metrics);
            // This arm is the dominant Stop path for a revision (the
            // prompt has it run `gh pr edit`/`gh pr view`, both of which
            // stage a URL), so it must stamp
            // `revision_stop_contributed_head` itself rather than relying
            // on the SHA-delta arm below, which this staged-URL return
            // never reaches. Without this stamp, a transient
            // `finalize_pr_transition` failure here strands the revision:
            // `recheck_for_pr` defers a revision's retained staged URL only
            // while its worker is observed mid-turn (bounded by
            // `DEFAULT_STAGED_PR_MID_TURN_DEFER_SECS`), so once that horizon
            // expires it needs the stamped head to recover promptly rather
            // than finalizing against stale evidence.
            if execution.kind == ExecutionKind::RevisionImplementation {
                let skip_revision_url_finalize = match on_heap(|| {
                    self.stamp_revision_stop_contributed_head_from_staged_url(execution_id, &execution, &staged_url)
                })
                .await
                {
                    StagedRevisionHeadAttribution::OwnPush | StagedRevisionHeadAttribution::Unchanged => false,
                    StagedRevisionHeadAttribution::Absorbed | StagedRevisionHeadAttribution::Unread => {
                        tracing::info!(
                            execution_id,
                            pr_url = %staged_url,
                            "stop event: staged-URL live head is not this run's publication; \
                             falling through to SHA-delta / no-op / nudge path",
                        );
                        true
                    }
                };
                if !skip_revision_url_finalize {
                    // incident-004 AI-3: staged URL + publish arm is not enough.
                    // If the contribution gate refuses (sha_unchanged, no
                    // metadata, no explicit no-op), fall through to the SHA-delta
                    // / no-op / nudge path rather than returning a quiet
                    // AwaitingInput that strands the worker without a probe.
                    let staged_outcome = on_heap(|| {
                        self.finalize_automatic_pr_transition(
                            execution_id,
                            staged_url.clone(),
                            WorkerPrCompletionTarget::InReview,
                            "stop_staged",
                        )
                    })
                    .await;
                    self.record_pr_created_fallback_after_success(
                        &execution,
                        "stop_staged",
                        pr_created_proposal_row_existed,
                        &staged_outcome,
                    );
                    if !matches!(staged_outcome, StopOutcome::AwaitingInput) {
                        return staged_outcome;
                    }
                    tracing::info!(
                        execution_id,
                        pr_url = %staged_url,
                        "stop event: staged-URL finalize refused by revision contribution gate; \
                         falling through to SHA-delta / no-op / nudge path (incident-004 AI-3)",
                    );
                }
            } else {
                // The declaration remains required (design doc, "Run
                // completion"): a captured/verified PR URL is evidence the
                // PR exists, never that the worker declared the run over.
                // Mirrors `recheck_for_pr`'s identical primary-arm gate and
                // `evaluate_satisfied_deliverable_on_stop`'s health-alone gate.
                if !self.primary_staged_url_may_finalize(
                    execution_id,
                    &staged_url,
                    crate::recovery::RecoverySource::Hook,
                ) {
                    tracing::info!(
                        execution_id,
                        pr_url = %staged_url,
                        "stop event: staged PR URL present but no `delivered` run_done \
                         declaration yet; declaration remains required — deferring staged \
                         finalization",
                    );
                    return on_heap(|| self.await_run_done_declaration(&execution, &staged_url, true)).await;
                }
                let staged_outcome = on_heap(|| {
                    self.finalize_automatic_pr_transition(
                        execution_id,
                        staged_url,
                        WorkerPrCompletionTarget::InReview,
                        "stop_staged",
                    )
                })
                .await;
                self.record_pr_created_fallback_after_success(
                    &execution,
                    "stop_staged",
                    pr_created_proposal_row_existed,
                    &staged_outcome,
                );
                return staged_outcome;
            }
        }

        // A retired `[effort-escalation]` text marker on the final message
        // gets a corrective reply, sent below once the turn-loop gate passes.
        let legacy_effort_escalation_marker = on_heap(|| self.detect_legacy_effort_escalation_marker(&execution)).await;

        // AI #6 turn-loop gate (incident 001 §5): in Claude Code the
        // `Stop` hook fires after every assistant turn, not just at
        // worker exit. The cold-path fallback below (a jj revset plus a
        // GitHub walk) is only meaningful for a live worker that owns its
        // own turn loop; see [`super::worker_owns_turn_loop`] for why this
        // used to be spelled `status == waiting_human` and what it always
        // actually meant.
        //
        // Defense-in-depth on THIS path: both of the predicate's halves are
        // already enforced upstream in `on_stop_inner` — the non-live
        // statuses return `AlreadyTerminal`, and `pr_review` diverts to
        // `finalize_pr_review_pass` — so a hit here means one of those
        // funnels moved. It is load-bearing on the predicate's other caller,
        // `recheck_for_pr`, which the merge poller reaches by query rather
        // than by hook and which has no such funnel.
        //
        // Proposal-filed worker-signal attention is independent of this
        // gate, so a `boss propose blocked` / `effort-escalation` /
        // `deferred-scope` record remains visible even when this Stop
        // parks here as a no-op.
        if !super::worker_owns_turn_loop(&execution) {
            tracing::debug!(
                execution_id,
                status = %execution.status,
                kind = %execution.kind,
                "stop event: no staged URL and this execution does not own a live worker turn loop — skipping fallback",
            );
            return StopOutcome::RunningNoStagedPr;
        }

        // Retired legacy `[effort-escalation]` text marker: never parse or
        // apply it; reply on this nudge telling the worker the marker is not
        // supported and to call `boss propose effort-escalation`. Routed
        // through `nudge_or_park` so unresolved blocker holds and the nudge
        // circuit breaker still govern it uniformly.
        if legacy_effort_escalation_marker {
            return on_heap(|| {
                self.nudge_or_park(
                    &execution,
                    PROBE_LEGACY_EFFORT_ESCALATION_MARKER,
                    LEGACY_EFFORT_ESCALATION_MARKER_FINGERPRINT,
                    None,
                    StopOutcome::AwaitingInput,
                )
            })
            .await;
        }

        // Neither the artifact nor the hook stream carried a URL, and the
        // worker is parked. Ask the driver whether its final message did — for
        // Claude, the "print the PR URL on its own line" convention. This runs
        // ahead of the cold-path `detect_pr` reconstruction (jj revset + a
        // GitHub API walk) because it is strictly cheaper and reads evidence
        // the worker itself produced.
        if on_heap(|| self.stage_pr_url_from_driver_prose(&execution)).await
            && let Some(recovered_url) =
                on_heap(|| self.verified_staged_pr_url(execution_id, &execution, "stop event (driver fallback)")).await
        {
            tracing::info!(
                execution_id,
                pr_url = %recovered_url,
                "stop event: using PR URL recovered by the driver's final-message producer; skipping detector",
            );
            let driver_outcome = on_heap(|| {
                self.finalize_automatic_pr_transition(
                    execution_id,
                    recovered_url,
                    WorkerPrCompletionTarget::InReview,
                    "stop_driver_fallback",
                )
            })
            .await;
            self.record_pr_created_fallback_after_success(
                &execution,
                "stop_driver_fallback",
                pr_created_proposal_row_existed,
                &driver_outcome,
            );
            return driver_outcome;
        }

        // Resume-bounce SHA-delta gate: when the chore already has a
        // PR bound to it (`task.pr_url` populated by an earlier run's
        // on-Stop machinery), use that URL as the authoritative
        // identifier — never branch-search. If the bound PR's head
        // SHA moved since the last Stop boundary (captured in
        // the separate nudge baseline) AND that live head is a commit
        // this run is known to have published (workspace, bookmark,
        // staged push, or a previously stamped contribution), stamp
        // `revision_stop_contributed_head` and finalize. An unmatched
        // live head is absorbed as an outside push. The first-stop
        // auto-credit (`!already_stop_seen`) is restored only when
        // `attribute_repair_head_to_known_publication` is off.
        match on_heap(|| self.evaluate_sha_delta_gate(execution_id, &execution)).await {
            ShaDeltaGateOutcome::Contributed { pr_url, head_now } => {
                if execution.kind == ExecutionKind::RevisionImplementation {
                    let push_staged = self.staged_revision_pushes.take(execution_id);
                    // A prior Stop may have consumed the event and then failed
                    // finalization. Reuse only that exact durable head, never a
                    // push flag for an arbitrary later commit.
                    let retained_head = if self
                        .feature_flags
                        .is_enabled(&crate::flags::RETAIN_REPAIR_PUSH_EVIDENCE)
                    {
                        match self.work_db.get_revision_stop_contributed_head(execution_id) {
                            Ok(head) => head,
                            Err(err) => {
                                tracing::warn!(execution_id, ?err, "stop event: could not read durable push evidence");
                                return StopOutcome::DbError;
                            }
                        }
                    } else {
                        None
                    };
                    let is_revision_contribution = if self
                        .feature_flags
                        .is_enabled(&crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION)
                    {
                        self.revision_head_is_known_publication(
                            &execution,
                            &head_now,
                            push_staged,
                            retained_head.as_deref(),
                        )
                        .await
                    } else {
                        // Off: first stop auto-credits any moved head; later
                        // stops still need a staged push or the retained SHA.
                        push_staged || !already_stop_seen || retained_head.as_deref() == Some(head_now.as_str())
                    };
                    if is_revision_contribution {
                        // Stamp the head we're about to finalize on; recheck_for_pr
                        // uses this to recover if finalization fails transiently.
                        if let Err(err) = self.work_db.set_revision_stop_contributed_head(execution_id, &head_now) {
                            tracing::warn!(
                                execution_id,
                                ?err,
                                "stop event: failed to stamp revision_stop_contributed_head; \
                                 recheck_for_pr transient-failure recovery may not fire",
                            );
                        }
                        let sha_outcome = on_heap(|| {
                            self.finalize_automatic_pr_transition(
                                execution_id,
                                pr_url,
                                WorkerPrCompletionTarget::InReview,
                                "stop_sha_delta",
                            )
                        })
                        .await;
                        self.record_pr_created_fallback_after_success(
                            &execution,
                            "stop_sha_delta",
                            pr_created_proposal_row_existed,
                            &sha_outcome,
                        );
                        return sha_outcome;
                    }
                    // No evidence for this exact head: retain the immutable
                    // start and advance only the nudge baseline. This also
                    // records an outside/unknown movement for merge evidence.
                    if let Err(err) = self.work_db.absorb_execution_pr_nudge_baseline(execution_id, &head_now) {
                        tracing::warn!(
                            execution_id,
                            ?err,
                            "stop event: could not record unattributed head movement"
                        );
                        return StopOutcome::DbError;
                    }
                    // Fall through to the NoContribution arm's nudge logic.
                    // We reach the nudge_or_park below directly.
                    let _pr_url_for_nudge = pr_url;
                    // Restructure: fall through by using a shared helper.
                    // Inline the NoContribution nudge path here.
                    let conflict_prefetch = match on_heap(|| {
                        self.try_retire_cleared_blocking_signal(execution_id, &execution, &_pr_url_for_nudge)
                    })
                    .await
                    {
                        BlockingSignalOutcome::Handled(outcome) => return outcome,
                        BlockingSignalOutcome::NotRetired(prefetch) => prefetch,
                    };
                    if let Some(outcome) = on_heap(|| {
                        self.try_finalize_metadata_only_fix_on_stop(execution_id, &execution, &_pr_url_for_nudge)
                    })
                    .await
                    {
                        return outcome;
                    }
                    // The parent's push is not this revision's conflict
                    // resolution — verify against GitHub before the generic
                    // nudge invites a "nothing left to do" reply.
                    let (probe_text, fingerprint) = match on_heap(|| {
                        self.conflict_revision_stop_refusal(
                            execution_id,
                            &execution,
                            &_pr_url_for_nudge,
                            conflict_prefetch,
                        )
                    })
                    .await
                    {
                        Some(refusal) => refusal,
                        None => {
                            // An absorbed parent head cannot prove this
                            // revision made no contribution.
                            if let Some(outcome) = on_heap(|| {
                                self.try_revision_no_op(
                                    &execution,
                                    &_pr_url_for_nudge,
                                    ContributionEvidence::Indeterminate,
                                )
                            })
                            .await
                            {
                                return outcome;
                            }
                            (
                                probe_push_to_existing_pr(&_pr_url_for_nudge),
                                format!("nocontribution:{_pr_url_for_nudge}"),
                            )
                        }
                    };
                    tracing::info!(
                        execution_id,
                        bound_pr_url = %_pr_url_for_nudge,
                        "stop event: revision absorbed parent push — nudging to push to the existing PR",
                    );
                    return on_heap(|| {
                        self.nudge_or_park(
                            &execution,
                            &probe_text,
                            &fingerprint,
                            Some(&_pr_url_for_nudge),
                            StopOutcome::AwaitingInput,
                        )
                    })
                    .await;
                }
                let sha_outcome = on_heap(|| {
                    self.finalize_automatic_pr_transition(
                        execution_id,
                        pr_url,
                        WorkerPrCompletionTarget::InReview,
                        "stop_sha_delta",
                    )
                })
                .await;
                self.record_pr_created_fallback_after_success(
                    &execution,
                    "stop_sha_delta",
                    pr_created_proposal_row_existed,
                    &sha_outcome,
                );
                return sha_outcome;
            }
            ShaDeltaGateOutcome::NoContribution { pr_url, head_now: _ } => {
                // Before nudging, check whether the blocking signal (conflict /
                // CI) is already cleared — e.g. a sibling resolver fixed the
                // conflict before this run started. If so, retire the attempt
                // and finalise the execution without nudging.
                let conflict_prefetch = match on_heap(|| {
                    self.try_retire_cleared_blocking_signal(execution_id, &execution, &pr_url)
                })
                .await
                {
                    BlockingSignalOutcome::Handled(outcome) => return outcome,
                    BlockingSignalOutcome::NotRetired(prefetch) => prefetch,
                };
                // Positive-evidence metadata-only CI-fix gate (issue #1252):
                // a revision can legitimately finish WITHOUT moving the head
                // when it repairs a PR-description validator via
                // `gh pr edit --body` (no commit). Because we are inside the
                // on-Stop handler, this is a *real* Stop boundary — a dead /
                // cut-off worker emits no Stop hook and never reaches here.
                // If this run also produced an operator-visible PR-metadata
                // delta, record that positive evidence and finalize (now, if
                // CI is already green; otherwise the merge poller finalizes
                // it once CI goes green — see `recheck_for_pr`). Without a
                // delta we fall through to the normal nudge: head unchanged
                // AND body unchanged means the worker contributed nothing.
                if let Some(outcome) =
                    on_heap(|| self.try_finalize_metadata_only_fix_on_stop(execution_id, &execution, &pr_url)).await
                {
                    return outcome;
                }
                // GitHub-authoritative conflict gate. A merge-conflict
                // revision that pushed nothing is claiming, implicitly or
                // explicitly, that the conflict is already gone. That claim
                // is objectively checkable and the engine holds the bound PR
                // URL — so check it here, BEFORE the satisfied-deliverable
                // gate and the generic nudge, and refuse the claim outright
                // when GitHub still reports the PR conflicting (or has not
                // finished deciding). Placed ahead of the satisfied gate so
                // a refusal costs one probe round rather than two.
                let conflict_refusal = on_heap(|| {
                    self.conflict_revision_stop_refusal(execution_id, &execution, &pr_url, conflict_prefetch)
                })
                .await;
                if let Some((probe_text, fingerprint)) = conflict_refusal {
                    return on_heap(|| {
                        self.nudge_or_park(
                            &execution,
                            &probe_text,
                            &fingerprint,
                            Some(&pr_url),
                            StopOutcome::AwaitingInput,
                        )
                    })
                    .await;
                }
                // Deliverable-satisfied gate (zombie-worker fix): if the
                // bound PR is already in a satisfactory state at this Stop
                // boundary — CI clean and no merge conflict, or already
                // merged — the worker's deliverable is complete regardless
                // of whether it pushed new commits this run. Finalize now
                // instead of nudging, preventing the "nothing left to do"
                // spin loop where workers park in waiting_for_input and
                // hold their pool slot indefinitely.
                //
                // `ProvenAbsent` carries THIS arm's finding — the bound
                // PR's head is byte-identical to the snapshot taken when
                // this run started — into that gate, where it is
                // load-bearing on the finalize decision. Without it, the
                // gate's "open + mergeable + CI clean" predicate is
                // trivially true at t=0 for every revision (that is the
                // state a reviewer pass dispatches one into) and any Stop
                // boundary terminalizes the run as delivered. See
                // `health_alone_satisfies_deliverable`.
                //
                // Once an unattributed head has been absorbed into the
                // separate nudge baseline, unchanged no longer means unchanged
                // since dispatch. The original starting commit remains intact.
                let contribution_evidence = match self.work_db.execution_pr_head_baseline_absorbed(execution_id) {
                    Ok(true) => ContributionEvidence::Indeterminate,
                    Ok(false) => ContributionEvidence::ProvenAbsent,
                    Err(err) => {
                        tracing::warn!(
                            execution_id,
                            ?err,
                            "stop event: failed to read pr_head_baseline_absorbed; treating as \
                             absorbed (Indeterminate) to avoid a false ProvenAbsent refusal",
                        );
                        ContributionEvidence::Indeterminate
                    }
                };
                //
                // IMPORTANT: this gate is intentionally placed only in
                // on_stop, not in recheck_for_pr. The merge-poller sweep
                // runs for waiting_human executions even when the worker
                // died without a clean Stop (crash, API cut). Applying
                // "head unchanged + CI clean → finalize" there would reap
                // dead workers that still need reconciliation — the exact
                // race rolled back in #1262. The on_stop path is safe
                // because the Stop hook fires only when the worker
                // completed a turn (real activity boundary, not a crash).
                let awaiting_declaration = match on_heap(|| {
                    self.evaluate_satisfied_deliverable_on_stop(
                        execution_id,
                        &execution,
                        &pr_url,
                        contribution_evidence,
                    )
                })
                .await
                {
                    SatisfiedDeliverableOutcome::Finalized(outcome) => return outcome,
                    // The PR is healthy and nothing contradicts delivery,
                    // but the run has not said it is finished. Hand it to
                    // the backstop instead of the nudge below: a worker
                    // that is mid-investigation is exactly what must not be
                    // dogged here, and the backstop's first move is to hold
                    // quietly.
                    SatisfiedDeliverableOutcome::AwaitingDeclaration => true,
                    SatisfiedDeliverableOutcome::NotSatisfied => false,
                };
                // Sanctioned no-op terminal for a revision (the honest exit
                // the gate above deliberately no longer manufactures). A
                // revision that pushed nothing and declared no-changes-needed
                // is making an explicit, checkable claim — "the finding I
                // was dispatched for needs no code change" — rather than
                // having that conclusion inferred for it from a PR whose
                // health predates the run. Placed AFTER the conflict
                // refusal above so the claim can never launder a conflict
                // GitHub still reports, and after the satisfied gate so the
                // stronger evidence (merged / queued / conflict cleared)
                // wins where it applies.
                if execution.kind == ExecutionKind::RevisionImplementation
                    && let Some(outcome) =
                        on_heap(|| self.try_revision_no_op(&execution, &pr_url, contribution_evidence)).await
                {
                    return outcome;
                }
                if awaiting_declaration {
                    return on_heap(|| self.await_run_done_declaration(&execution, &pr_url, true)).await;
                }
                tracing::info!(
                    execution_id,
                    bound_pr_url = %pr_url,
                    "stop event: bound PR did not move during this run — nudging to push to the existing PR"
                );
                // A PR is already bound: never tell the worker to create
                // one. Nudge it to push to the existing branch, bounded
                // by the circuit breaker.
                let probe_text = probe_push_to_existing_pr(&pr_url);
                let fingerprint = format!("nocontribution:{pr_url}");
                return on_heap(|| {
                    self.nudge_or_park(
                        &execution,
                        &probe_text,
                        &fingerprint,
                        Some(&pr_url),
                        StopOutcome::AwaitingInput,
                    )
                })
                .await;
            }
            ShaDeltaGateOutcome::Inapplicable => {
                // A `revision_implementation` execution with a resolvable
                // bound PR (via `execution.pr_url` / chain-root lookup) but
                // an inconclusive SHA-delta gate. This covers two distinct
                // causes that must be handled the same way:
                //   (a) `pr_head_before` WAS captured but today's fetch of
                //       the current head failed transiently, or
                //   (b) `pr_head_before` was NEVER captured at all — the
                //       dispatch-time snapshot in `on_execution_started`
                //       failed (or the execution predates reliable
                //       snapshotting) — so there is no baseline to compare
                //       against, ever, for the lifetime of this execution.
                // Either way we cannot tell via SHA comparison whether this
                // run contributed a new commit. The cold-path branch-keyed
                // detector always returns None for revisions (they push to
                // the parent PR's branch and never open their own), so
                // falling through to it lands on `resolve_bound_pr_url` →
                // nudge "push to existing PR". For case (b) that nudge is a
                // dead end: if the worker already pushed, there is nothing
                // new to push, so the same nudge fires on every Stop until
                // the circuit breaker trips and stamps the revision
                // permanently stuck in `waiting_human` — never reaching a
                // terminal status even though the commit landed (the
                // stuck-revision incident this branch exists to close; see
                // the sibling fix elsewhere in this module that covered only case (a)).
                //
                // Instead, fall back to the CI-state-based satisfied-
                // deliverable gate: if the bound PR is currently open with
                // clean CI and no conflict (or already merged), that is
                // direct, SHA-independent evidence the deliverable is
                // satisfied — finalize now. Safe to run from the on-Stop
                // boundary for the same reason
                // `try_finalize_satisfied_deliverable_on_stop` is safe
                // elsewhere: a Stop event only fires on real worker
                // activity, never a crash. When the PR isn't satisfied yet
                // (CI in flight/failing, or a conflict), return
                // a bounded completion-recheck probe. A silent return cannot
                // rely on another natural Stop: the worker may have finished.
                // `recheck_for_pr` (the periodic merge-poller sweep) does
                // NOT run this check — it can't rule out a crashed worker —
                // so it stays gated to the on-Stop path here.
                if execution.kind == ExecutionKind::RevisionImplementation
                    && let Some(bound_pr_url) = self.resolve_bound_pr_url(&execution)
                {
                    // Same GitHub-authoritative gate as the NoContribution
                    // arm, and for the same reason: a merge-conflict
                    // revision that pushed its resolution commonly lands
                    // here with GitHub's mergeability recompute still
                    // in-flight (`mergeable: UNKNOWN`), which
                    // `mergeability_satisfies_deliverable` below never
                    // treats as satisfied for this kind. Resolve `UNKNOWN`
                    // to a definite answer (bounded retry) before falling
                    // through to the satisfied-deliverable check, so a
                    // pushed resolution does not strand in `AwaitingInput`
                    // with no nudge.
                    let conflict_refusal =
                        on_heap(|| self.conflict_revision_stop_refusal(execution_id, &execution, &bound_pr_url, None))
                            .await;
                    if let Some((probe_text, fingerprint)) = conflict_refusal {
                        return on_heap(|| {
                            self.nudge_or_park(
                                &execution,
                                &probe_text,
                                &fingerprint,
                                Some(&bound_pr_url),
                                StopOutcome::AwaitingInput,
                            )
                        })
                        .await;
                    }
                    // `Indeterminate`, not `ProvenAbsent`: this arm is
                    // reached precisely because the SHA comparison could
                    // not be made (no baseline, or the head fetch failed).
                    // "We could not measure" is a different claim from "we
                    // measured, and it did not move" — the gate still
                    // accepts PR health here, and logs loudly that it did,
                    // because refusing would strand any revision whose
                    // dispatch-time snapshot failed in a state no Stop can
                    // ever finalize (the stuck-revision dead end).
                    let awaiting_declaration = match on_heap(|| {
                        self.evaluate_satisfied_deliverable_on_stop(
                            execution_id,
                            &execution,
                            &bound_pr_url,
                            ContributionEvidence::Indeterminate,
                        )
                    })
                    .await
                    {
                        SatisfiedDeliverableOutcome::Finalized(outcome) => return outcome,
                        SatisfiedDeliverableOutcome::AwaitingDeclaration => true,
                        SatisfiedDeliverableOutcome::NotSatisfied => false,
                    };
                    // Keep merged/queued completion precedence, but read the run_done
                    // declaration before either waiting for proposals or requesting a retry.
                    tracing::info!(
                        execution_id,
                        awaiting_declaration,
                        "stop event: SHA delta inconclusive; checking revision no-op after PR-health gate and before waiting"
                    );
                    if let Some(outcome) = on_heap(|| {
                        self.try_revision_no_op(&execution, &bound_pr_url, ContributionEvidence::Indeterminate)
                    })
                    .await
                    {
                        return outcome;
                    }
                    if awaiting_declaration {
                        return on_heap(|| self.await_run_done_declaration(&execution, &bound_pr_url, true)).await;
                    }
                    tracing::warn!(
                        execution_id, %bound_pr_url,
                        pr_head_before_captured = execution.pr_head_before.is_some(),
                        "stop event: completion evidence inconclusive after no-op check; scheduling bounded recheck probe"
                    );
                    let probe_text = format!(
                        "The engine could not confirm completion for {bound_pr_url}: its head check was inconclusive and its deliverable check was not satisfied. Recheck the existing PR and report your current outcome. Do not create an empty commit or push unchanged code to satisfy this probe."
                    );
                    let fingerprint = format!("completion-inconclusive:{bound_pr_url}");
                    return on_heap(|| {
                        self.nudge_or_park(
                            &execution,
                            &probe_text,
                            &fingerprint,
                            Some(&bound_pr_url),
                            StopOutcome::AwaitingInput,
                        )
                    })
                    .await;
                }
                // No bound `chore.pr_url` resolvable. Fall through to the
                // existing branch-keyed cold-path detector (new-PR flow).
            }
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
                // Do NOT probe the worker on a detector failure.  The failure
                // is usually a transient `gh`/network issue; probing here
                // creates a re-entrancy loop: worker receives the probe,
                // responds, stops, detection fails again, probe again…
                // The merge-poller's recheck sweep will recover the
                // transition once the failure clears.
                tracing::warn!(
                    execution_id,
                    expected_branch = %expected_branch,
                    ?err,
                    "stop event: PR detection failed; will retry on next merge-poller sweep"
                );
                PR_URL_CAPTURE_RECONSTRUCTION_FAILED.inc(&self.metrics);
                return StopOutcome::DetectorFailed;
            }
        };

        let (pr_url, target) = match pr_status {
            PrStatus::None | PrStatus::Closed { .. } => {
                // The branch-keyed detector found no PR on *this*
                // execution's branch. Before concluding "no PR, nudge to
                // create one", resolve whether the chore already has a
                // PR bound on a sibling execution (the `ci_remediation`
                // / resume case the cold-path search structurally
                // misses). If so, never say `gh pr create` — nudge to
                // push to the existing PR instead.
                if let Some(bound_pr_url) = self.resolve_bound_pr_url(&execution) {
                    tracing::info!(
                        execution_id,
                        expected_branch = %expected_branch,
                        %bound_pr_url,
                        kind = %execution.kind,
                        "stop event: chore already has a bound PR the branch search missed — nudging to push to it, not create"
                    );
                    let probe_text = probe_push_to_existing_pr(&bound_pr_url);
                    let fingerprint = format!("push_existing:{bound_pr_url}");
                    return on_heap(|| {
                        self.nudge_or_park(
                            &execution,
                            &probe_text,
                            &fingerprint,
                            Some(&bound_pr_url),
                            StopOutcome::AwaitingInput,
                        )
                    })
                    .await;
                }
                // No bound PR resolvable. A `ci_remediation` worker must
                // NEVER be told to create a PR — if it somehow has no
                // bound PR, that is an anomalous upstream state; fail the
                // execution as a visible worker failure rather than
                // nudging it to `gh pr create`. The parent task's
                // recovery-owned status (`in_review` / `blocked:ci_failure`)
                // is left intact by `record_worker_failure`.
                if execution.kind == ExecutionKind::CiRemediation {
                    tracing::warn!(
                        execution_id,
                        kind = %execution.kind,
                        "stop event: ci_remediation execution has no resolvable bound PR — failing the execution instead of nudging it to create one"
                    );
                    return on_heap(|| {
                        self.fail_for_unproductive_nudges(
                            &execution,
                            0,
                            None,
                            "ci_remediation execution has no bound PR to push to; it must not be \
asked to open one",
                        )
                    })
                    .await;
                }
                // `revision_implementation` workers must NEVER be told to
                // create a PR — their deliverable is a commit on the parent
                // task's existing PR branch.  The chain-root lookup above
                // covers the common case; if we still have no resolvable PR
                // it is an upstream data anomaly.  Fail the execution as a
                // visible worker failure instead of contradicting the
                // worker's own task instructions. The parent task's
                // recovery-owned status (`in_review` / `blocked:merge_conflict`)
                // is left intact by `record_worker_failure`.
                if execution.kind == ExecutionKind::RevisionImplementation {
                    tracing::warn!(
                        execution_id,
                        kind = %execution.kind,
                        "stop event: revision_implementation execution has no resolvable bound PR — failing the execution instead of nudging it to create one"
                    );
                    return on_heap(|| {
                        self.fail_for_unproductive_nudges(
                            &execution,
                            0,
                            None,
                            "revision_implementation execution has no bound PR to push to; it \
must not be asked to open one",
                        )
                    })
                    .await;
                }
                // Sanctioned no-op terminal: a primary-implementation
                // worker (chore / task) that investigated and found the work
                // ALREADY DONE. The declaration is a self-report: alongside the real
                // Stop boundary (`waiting_human`), no PR on this branch
                // (PrStatus::None), and none bound to the chore (the
                // resolve_bound_pr_url branch above returned), we require positive
                // `workspace_diff_verifier` evidence of no workspace contribution
                // beyond trunk or their common ancestor. Negative or unavailable
                // evidence refuses the claim. If all checks pass, the sanctioned
                // no-changes-needed declaration is a SUCCESS, not a failure to be
                // nudged: close the task as done without a PR.
                //
                // Requiring the explicit declaration is what distinguishes "verified
                // already done" from "gave up without trying": a worker that
                // stopped with no declaration still falls through to the legitimate
                // produce-a-PR nudge below (and the breaker that bounds it). We
                // must NOT globally suppress that nudge, and we must NOT push an
                // empty PR — both are the band-aids the incident forbids.
                if should_enqueue_reviewer_for_primary(&execution.kind) && self.worker_signalled_no_op(execution_id) {
                    // "validation passed / nothing to do" is exactly the
                    // claim an unobserved command undermines: Boss never saw
                    // whether that command actually succeeded, so it cannot
                    // trust the worker's verification. Refuse the no-op
                    // claim and fall through to the normal produce-a-PR
                    // nudge rather than closing the task as done.
                    //
                    // `take_unresolved` (not `list`) is the
                    // right read here. For Codex it answers "has a command gone
                    // unobserved since the last time this gate fired?" and
                    // clears that flag so a later clean turn gets a fair
                    // no-changes-needed evaluation — see
                    // `codex_unobserved_command::UnobservedCommandTracker`.
                    // Antigravity refused tools use the same read-and-clear
                    // policy; its permanent audit trail stays visible. The
                    // exception is a still-running `run_command`, which keeps
                    // refusing until it exits.
                    if let Some(refusal) = self.refuse_no_op_declaration(&execution) {
                        return on_heap(|| self.nudge_refused_no_op(&execution, refusal)).await;
                    }
                    return on_heap(|| self.finalize_no_op_completion(&execution, None, None)).await;
                }
                tracing::info!(
                    execution_id,
                    expected_branch = %expected_branch,
                    "stop event: worker idle without an active PR — probing to push and open one"
                );
                return on_heap(|| {
                    self.nudge_or_park(
                        &execution,
                        PROBE_NO_PR,
                        NO_PR_FINGERPRINT,
                        None,
                        StopOutcome::AwaitingInput,
                    )
                })
                .await;
            }
            PrStatus::Stale { url, reason } => {
                tracing::info!(
                    execution_id,
                    expected_branch = %expected_branch,
                    pr_url = %url,
                    %reason,
                    "stop event: PR exists but local commits are unpushed — probing to push"
                );
                let fingerprint = format!("stale:{url}");
                return on_heap(|| {
                    self.nudge_or_park(
                        &execution,
                        PROBE_STALE_PR,
                        &fingerprint,
                        Some(&url),
                        StopOutcome::StalePr {
                            pr_url: url.clone(),
                            reason,
                        },
                    )
                })
                .await;
            }
            PrStatus::EmptyDiff { url } => {
                tracing::warn!(
                    execution_id,
                    expected_branch = %expected_branch,
                    pr_url = %url,
                    "stop event: PR has an empty diff — worker pushed a no-op change; probing to fix or close"
                );
                let fingerprint = format!("empty:{url}");
                return on_heap(|| {
                    self.nudge_or_park(
                        &execution,
                        PROBE_EMPTY_PR,
                        &fingerprint,
                        Some(&url),
                        StopOutcome::EmptyDiffPr { pr_url: url.clone() },
                    )
                })
                .await;
            }
            PrStatus::Fresh { url } => (url, WorkerPrCompletionTarget::InReview),
            PrStatus::Merged { url } => (url, WorkerPrCompletionTarget::Done),
        };
        let outcome = on_heap(|| self.finalize_automatic_pr_transition(execution_id, pr_url, target, "stop")).await;
        self.record_pr_created_fallback_after_success(&execution, "stop", pr_created_proposal_row_existed, &outcome);
        outcome
    }

    /// Recover a fatal-driver diagnostic. The driver's own error text wins:
    /// transcript error rows ([`AgentDriver::extract_error_from_transcript`]),
    /// the driver's private log tail, and a final `Codex reported a fatal
    /// error:` turn. Only when none exists does the last assistant prose turn
    /// stand in, and only when that is absent too is the no-diagnostic
    /// sentence used. Quota detection runs on the driver error text alone,
    /// never on assistant prose, so a worker merely discussing quotas cannot
    /// be recorded as quota-exhausted.
    ///
    /// [`AgentDriver::extract_error_from_transcript`]: crate::driver::AgentDriver::extract_error_from_transcript
    pub(super) async fn recover_fatal_driver_detail(&self, execution_id: &str) -> RecoveredFatalDriverDetail {
        let view = self.read_transcript_for_fatal_recovery(execution_id).await;
        let driver = view.driver;

        let mut error_parts: Vec<String> = Vec::new();
        if let Some(driver) = driver.as_deref()
            && let Some(text) = driver.extract_error_from_transcript(&view.rows)
        {
            error_parts.push(text);
        }
        if let Some(fatal) = view
            .assistant_turns
            .iter()
            .rev()
            .find_map(|text| {
                text.trim()
                    .strip_prefix(crate::driver::codex::FATAL_ERROR_PREFIX)
                    .map(str::trim)
            })
            .filter(|text| !text.is_empty())
        {
            error_parts.push(fatal.to_owned());
        }
        let last_prose = view
            .assistant_turns
            .iter()
            .rev()
            .map(|text| text.trim())
            .find(|text| !text.is_empty())
            .map(crate::driver::redact_diagnostic);
        let redact_dedupe = |parts: Vec<String>| -> Vec<String> {
            let mut deduped: Vec<String> = Vec::new();
            for part in parts {
                let part = crate::driver::redact_diagnostic(part.trim());
                if !part.is_empty() && !deduped.contains(&part) {
                    deduped.push(part);
                }
            }
            deduped
        };
        let transcript_parts = redact_dedupe(error_parts);
        let log_parts = redact_dedupe(
            driver
                .as_ref()
                .and_then(|d| d.last_error_lines(execution_id))
                .into_iter()
                .collect(),
        );
        // The transcript's terminal error is the current error when it exists;
        // the driver log is consulted only when the transcript has none. The
        // signal is derived from that one source so concatenation order never
        // decides which record is "latest". Both sources still appear in the
        // stored diagnostic text.
        let signal_source = if transcript_parts.is_empty() {
            &log_parts
        } else {
            &transcript_parts
        };
        let signal_text = (!signal_source.is_empty()).then(|| signal_source.join("\n"));
        let mut deduped = transcript_parts;
        for part in log_parts {
            if !deduped.contains(&part) {
                deduped.push(part);
            }
        }
        let driver_error = (!deduped.is_empty()).then(|| deduped.join("\n"));

        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = signal_text
            .as_deref()
            .and_then(|text| driver.as_ref().and_then(|d| d.extract_provider_limit(text, now)))
            .filter(|signal| {
                !driver.as_ref().is_some_and(|d| {
                    self.work_db
                        .provider_limit_suppressed(d.descriptor().name, signal)
                        .unwrap_or(false)
                })
            });
        let driver_name = driver.as_ref().map(|d| d.descriptor().name.to_owned());
        let had_diagnostic = driver_error.is_some() || last_prose.is_some();
        let raw = driver_error
            .or(last_prose)
            .unwrap_or_else(|| NO_FATAL_DIAGNOSTIC.to_owned());
        let detail = match signal.as_ref() {
            Some(signal) if signal.worker_error_class(now) == crate::driver::WorkerErrorClass::QuotaExhausted => {
                crate::driver::format_quota_terminal_detail(driver_name.as_deref().unwrap_or("worker"), signal)
            }
            _ => raw.clone(),
        };
        RecoveredFatalDriverDetail::builder()
            .detail(detail)
            .raw(raw)
            .maybe_signal(signal)
            .maybe_driver_name(driver_name)
            .now_epoch_s(now)
            .had_diagnostic(had_diagnostic)
            .build()
    }
}

/// Detail recorded when a fatal boundary carried no recoverable text.
const NO_FATAL_DIAGNOSTIC: &str = "the driver reported a fatal error but no diagnostic text was recovered from \
     the transcript or the driver's log";

/// Diagnostic recovered for a `StopReason::Other` boundary.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct RecoveredFatalDriverDetail {
    pub detail: String,
    pub raw: String,
    pub signal: Option<crate::driver::ProviderLimitSignal>,
    pub driver_name: Option<String>,
    pub now_epoch_s: i64,
    /// False when `detail` is the no-diagnostic placeholder.
    pub had_diagnostic: bool,
}

impl RecoveredFatalDriverDetail {
    pub(super) fn detail_for_progression(&self) -> String {
        if self.had_diagnostic {
            self.detail.clone()
        } else {
            "the driver reported a fatal error".to_owned()
        }
    }
}
