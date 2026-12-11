use super::*;

/// Legacy admission was refused because the batch retains the review hold.
#[derive(Debug)]
pub struct LiveReviewBatchOwnsCycle(pub String);

impl std::fmt::Display for LiveReviewBatchOwnsCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a live pre_merge review batch owns cycle {}", self.0)
    }
}

impl std::error::Error for LiveReviewBatchOwnsCycle {}

/// Legacy admission must check batch ownership under the same write lock as
/// insertion. Sweep-level checks alone race a concurrent batch admission.
pub(crate) fn ensure_no_live_review_batch(conn: &Connection, work_item_id: &str) -> Result<()> {
    let cycle_root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    if crate::review_batches::has_live_pre_merge_review_batch_in(conn, &cycle_root)? {
        return Err(LiveReviewBatchOwnsCycle(cycle_root).into());
    }
    Ok(())
}

/// Re-fire the automated review pipeline for `work_item_id` by enqueuing a
/// fresh `pr_review` execution. Shared by two callers:
///
/// - `boss_engine::pr_review_recovery`'s dead-review sweep, which calls this
///   when a prior `pr_review` execution died (host failure, cube-lease
///   reap, crash) without ever reaching `finalize_pr_review_pass` — a
///   review that silently vanished must not leave the PR unreviewed.
/// - the operator-facing `bossctl review start --pr <n>` verb, for a
///   deliberate re-review after an incident or significant new commits.
///
/// Unlike [`request_execution_in_tx_with_live_check`], this does NOT go
/// through [`execution_kind_for_work_item`] — that resolver only knows
/// about the task-kind-derived implementation kinds and has no notion of
/// `pr_review`, so a generic redispatch would wrongly spawn a fresh
/// implementer on top of an already-open PR instead of re-running the
/// reviewer. This function always creates `ExecutionKind::PrReview`.
///
/// Refuses (returns `Err`) when:
/// - the work item is unknown or soft-deleted,
/// - the work item's status is terminal (`done`/`archived`) —
///   nothing left to review,
/// - `pr_url` is unset — the item has no PR yet (for a revision, the PR is its
///   chain root's: a revision never owns one),
/// - the live PR-state probe reports the PR merged or closed — nothing to
///   review; the human enqueue path and the sweep both want this to fail
///   loudly rather than dispatch a reviewer at a dead PR,
/// - a live execution (`running`/`waiting_human`) of ANY kind already
///   claims the item — re-triggering would race that worker.
///
/// Idempotent when a non-terminal `pr_review` execution (`ready` /
/// `waiting_dependency`) is already the item's latest execution: returns
/// that row instead of creating a duplicate.
pub(crate) fn request_pr_review_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_checker: &dyn PrStateChecker,
) -> Result<WorkExecution> {
    request_pr_review_in_tx_body(conn, work_item_id, pr_checker, false)
}

/// Board preparation shares review validation and deduplication while leaving
/// attention resolution to the accepted launch transaction.
pub(crate) fn request_pr_review_in_tx_body(
    conn: &Connection,
    work_item_id: &str,
    pr_checker: &dyn PrStateChecker,
    defer_start_effects: bool,
) -> Result<WorkExecution> {
    let task = query_task(conn, work_item_id)?
        .filter(|t| t.deleted_at.is_none())
        .with_context(|| format!("unknown task: {work_item_id}"))?;

    if crate::parking::is_parked(conn, work_item_id)? {
        bail!("cannot review {work_item_id}: item is parked; un-park it first");
    }

    if task.status.is_terminal() {
        bail!(
            "cannot review {work_item_id}: task is `{}` — terminal work items have no open PR to review",
            task.status
        );
    }

    ensure_no_live_review_batch(conn, work_item_id)?;

    // A revision never owns a PR: it pushes onto its chain root's, so that is
    // the PR a review of the revision looks at (as `get_revision_chain_root_pr_url`
    // resolves it for the revision's own worker).
    let own_pr_url = task.pr_url.as_deref().filter(|s| !s.is_empty()).map(str::to_owned);
    let pr_url = match own_pr_url {
        Some(url) => url,
        None if task.kind == TaskKind::Revision => get_chain_root_task(conn, work_item_id)?
            .and_then(|root| root.pr_url)
            .filter(|s| !s.is_empty())
            .with_context(|| {
                format!("cannot review {work_item_id}: revision's chain root has no open PR (pr_url unset)")
            })?,
        None => bail!("cannot review {work_item_id}: task has no open PR (pr_url unset)"),
    };

    match pr_checker.check(&pr_url)? {
        PrOpenState::Merged => bail!("cannot review {work_item_id}: PR {pr_url} is already merged"),
        PrOpenState::ClosedUnmerged => bail!("cannot review {work_item_id}: PR {pr_url} is closed (not merged)"),
        PrOpenState::Open => {}
    }

    if let Some(live) = query_live_execution_for_work_item(conn, work_item_id)? {
        bail!(
            "cannot review {work_item_id}: execution {} ({}) is already live for this item — \
             wait for it to finish or cancel it first",
            live.id,
            live.kind,
        );
    }

    let execution = if let Some(existing) = existing_nonterminal_pr_review_execution(conn, work_item_id)? {
        // Same reasoning as the analogous clear in
        // `request_execution_in_tx_with_live_check`: reaching this point
        // means a review is (still) live for this item, so any stale
        // `churn_guard_parked` attention filed by `pr_review_recovery`
        // is resolved unconditionally — this is what makes the park
        // clear automatically once the recovery sweep's trailing window
        // drains enough to re-fire the review.
        existing
    } else {
        insert_execution(
            conn,
            CreateExecutionInput::builder()
                .work_item_id(work_item_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )?
    };

    // A row that has already reached `in_review` stays there for as long as
    // work continues against its PR, including while this fresh review pass
    // runs — per `tools/boss/docs/designs/work-kanban.md`'s cycle-root
    // status contract. There is deliberately no `tasks.status` write here:
    // "the Doing lane never appears workerless" was the old rationale for
    // pulling the row back to `active`, but that is a rendering concern,
    // solved by the Review-lane card reading `ai_reviewing`/`ai_review_state`
    // (`attach_ai_reviewing_flag` / `attach_ai_review_state` in
    // `revision_helpers.rs`), not by rewriting the canonical status.
    if !defer_start_effects {
        resolve_attention_kind_in_tx(conn, work_item_id, CHURN_GUARD_PARKED_ATTENTION_KIND)?;
    }
    Ok(execution)
}

/// Returns the work item's latest execution when it is a non-terminal
/// `pr_review` (`ready` / `waiting_dependency` / `running` / etc.) — the
/// shared idempotency check for every path that enqueues an automated
/// review, so a caller never inserts a second `pr_review` execution on top
/// of one that is already enqueued or in flight for the same item.
///
/// Used by [`request_pr_review_in_tx`] (operator/recovery re-review) and by
/// [`WorkDb::create_pr_review_execution_dedup`] (the automatic
/// reviewer-enqueue path in `finalize_pr_transition`). The latter closes a
/// race where two independent PR-completion triggers (the Stop-hook path
/// and the merge-poller's `pr_recheck` sweep) could each observe the
/// producing execution as not-yet-terminal and independently enqueue a
/// `pr_review` execution for the same unchanged head sha, minting two
/// findings revisions from two redundant reviews. Callers MUST run this check and
/// the subsequent insert inside the same `Immediate` transaction — sqlite
/// then serialises concurrent callers on the write lock, closing the
/// check-then-insert race instead of merely narrowing it.
pub(crate) fn existing_nonterminal_pr_review_execution(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<WorkExecution>> {
    match query_latest_execution_for_work_item(conn, work_item_id)? {
        Some(latest) if latest.kind == ExecutionKind::PrReview && !latest.status.is_terminal() => Ok(Some(latest)),
        _ => Ok(None),
    }
}
