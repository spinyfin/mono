//! The engine's one answer to "why is this work item waiting rather than
//! running?".
//!
//! Every surface that shows a wait reads it from here: the board's runtime
//! projection, `bossctl dispatch stuck`, `bossctl dispatch diagnose`, and the
//! scheduler heartbeat's unexplained-wait check. The classification is total:
//! a pending execution, a card the board queues with no execution at all, and
//! an `active` item with no run pending or live always get a reason from
//! `boss_engine_storage_values::dispatch_wait`. [`for_item`] is the entry
//! point that covers all three. When
//! no named condition holds the answer is
//! [`DISPATCH_WAIT_REASON_UNCLASSIFIED`], which is reported as an anomaly
//! rather than shown as a reason.
use super::unscheduled_wait::{self, Candidate, ClassifyCost};
use super::*;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AUTOSTART_OFF, DISPATCH_WAIT_REASON_AWAITING_DISPATCH, DISPATCH_WAIT_REASON_AWAITING_MERGE,
    DISPATCH_WAIT_REASON_BEDROCK_BUDGET, DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA, DISPATCH_WAIT_REASON_FAILURE_BACKOFF,
    DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_HOST_LEASE_PARK, DISPATCH_WAIT_REASON_INTERACTIVE_CAP,
    DISPATCH_WAIT_REASON_KIRO_CONCURRENCY, DISPATCH_WAIT_REASON_NOT_BEFORE, DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
    DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY, DISPATCH_WAIT_REASON_PLAN_CORRECTION,
    DISPATCH_WAIT_REASON_PROJECT_ORDER, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT, DISPATCH_WAIT_REASON_UNCLASSIFIED,
    DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, ReviewHeadReview, UnexplainedWait, actor_for_wait_reason,
    dispatch_wait_phrase, failure_backoff_wait_label, is_unlabelled_wait_code, review_head_wait_label,
};
use boss_protocol::{DispatchFailureAttempt, DispatchWaitBlocker, WaitBlockerRef};

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct DispatchWait {
    pub reason: Option<String>,
    /// The phrase for `reason`; set whenever `reason` is.
    pub label: Option<String>,
    pub not_before: Option<String>,
    pub blocker: Option<DispatchWaitBlocker>,
    /// Failed attempts that produced a [`DISPATCH_WAIT_REASON_FAILURE_BACKOFF`]
    /// wait. Empty for every other reason.
    pub failures: Vec<DispatchFailureAttempt>,
    /// The projection consulted state the item's own execution rows do not
    /// version: another work item (dependency gating, project order, a
    /// chain-hold blocker), the item's task row, or failure history (earlier
    /// executions and their start-failure events). Such a result is recomputed
    /// on every read and never retained by the board runtime cache.
    pub reads_other_items: bool,
    /// The label is already a full card caption; queued display and the app
    /// paint it as given instead of wrapping "Queued —".
    #[builder(default)]
    pub complete_caption: bool,
    /// Who acts next on the root blocker (`boss` / `human` / `external`).
    pub next_actor: Option<String>,
    /// Compact wait chain from the immediate parent to the root blocker.
    #[builder(default)]
    pub wait_chain: Vec<WaitBlockerRef>,
}

impl DispatchWait {
    pub(super) fn named(code: &str) -> Self {
        Self {
            reason: Some(code.to_owned()),
            label: Some(dispatch_wait_phrase(code)),
            ..Self::default()
        }
    }

    /// A plan-correction hold. `sentence` is the stored hold text, which
    /// names the correcting PR.
    pub(super) fn plan_correction(sentence: &str) -> Self {
        Self {
            reason: Some(DISPATCH_WAIT_REASON_PLAN_CORRECTION.to_owned()),
            label: Some(sentence.to_owned()),
            ..Self::default()
        }
    }

    /// A wait behind another work item, named in the phrase when it has a
    /// short id.
    fn behind(code: &str, blocker: Option<DispatchWaitBlocker>) -> Self {
        let named = blocker.as_ref().and_then(blocker_short_label);
        let label = match (code, blocker.as_ref()) {
            (DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, Some(blocker)) => {
                super::status_reason::waiting_dependency_wait_label(blocker)
                    .or_else(|| named.as_ref().map(|name| format!("waiting for {name}")))
                    .unwrap_or_else(|| dispatch_wait_phrase(code))
            }
            (DISPATCH_WAIT_REASON_PROJECT_ORDER, _) => match named {
                Some(name) => format!("waiting for {name}, an earlier task in its project"),
                None => dispatch_wait_phrase(code),
            },
            (_, Some(_)) => named
                .map(|name| format!("waiting for {name}"))
                .unwrap_or_else(|| dispatch_wait_phrase(code)),
            (_, None) => dispatch_wait_phrase(code),
        };
        Self {
            reason: Some(code.to_owned()),
            label: Some(label),
            blocker,
            ..Self::default()
        }
    }

    pub(super) fn is_unclassified(&self) -> bool {
        self.reason.as_deref() == Some(DISPATCH_WAIT_REASON_UNCLASSIFIED)
    }

    /// Overlay the walked root blocker onto this wait. Keeps the reason code
    /// and replaces the caption, blocker, chain, and next actor. A no-op when
    /// the walk found nothing (the item has no successors to follow).
    pub(super) fn apply_root(&mut self, resolved: &super::wait_root::WaitRoot) {
        if resolved.is_empty() {
            return;
        }
        let caption = resolved.caption_with_action();
        if caption.is_empty() {
            return;
        }
        self.label = Some(caption);
        self.complete_caption = true;
        self.next_actor = resolved.next_actor();
        self.wait_chain = resolved.chain_refs();
        if let Some(blocker) = resolved.first_blocker() {
            self.blocker = Some(blocker);
        }
        self.reads_other_items = true;
    }
}

/// `T<n>` / `P<n>` for a blocker that has a short id.
fn blocker_short_label(blocker: &DispatchWaitBlocker) -> Option<String> {
    let prefix = if blocker.kind == "project" { 'P' } else { 'T' };
    blocker.short_id.map(|n| format!("{prefix}{n}"))
}

/// Who names the wait of a run parked waiting for review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewNaming {
    /// The execution projection, by classifying the run's item now.
    Inline,
    /// The caller, which classifies every item with nothing pending as a set
    /// afterwards ([`annotate_unscheduled_many`]). That pass names a parked
    /// run from the same item row, so naming it here as well would only
    /// repeat the work once per card.
    Deferred,
}

/// Whether a `waiting_dependency` classification walks to the root blocker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootWalk {
    /// Overlay the walked caption, chain, and next actor.
    Apply,
    /// Classify the wait code only. The unexplained-wait heartbeat does not
    /// need the caption. Heartbeat `queued_displays` also skips: walking
    /// each pending run, even batched, grows with extra `blocks` edges and
    /// blows the VM-step pin. Board compute applies the walk; a heartbeat
    /// invalidation refetches through that path.
    Skip,
}

/// Classify a pending execution, including its claimed startup phase.
/// Live and finished runs never inherit an old dispatch hold.
pub(super) fn for_execution(conn: &Connection, execution: Option<&WorkExecution>, now: i64) -> Result<DispatchWait> {
    for_execution_naming(conn, execution, now, ReviewNaming::Inline, RootWalk::Apply)
}

/// [`for_execution`] with the naming of a review-parked run chosen by the
/// caller.
pub(super) fn for_execution_naming(
    conn: &Connection,
    execution: Option<&WorkExecution>,
    now: i64,
    review: ReviewNaming,
    walk: RootWalk,
) -> Result<DispatchWait> {
    let Some(execution) = execution else {
        return Ok(DispatchWait::default());
    };
    let mut wait = match execution.status {
        // The durable claim itself records that the dispatcher owns startup.
        // Preserve the prior queue hold until admission succeeds: a failed
        // pickup must not reset its age or notify the board on every pass.
        ExecutionStatus::Claimed => {
            use boss_engine_storage_values::dispatch_wait::{
                DISPATCH_WAIT_REASON_DISPATCHING, DISPATCH_WAIT_REASON_LEASING_WORKSPACE,
                DISPATCH_WAIT_REASON_PREPARING_WORKSPACE,
            };
            let reason = match execution.dispatch_wait_reason.as_deref() {
                Some(reason @ (DISPATCH_WAIT_REASON_LEASING_WORKSPACE | DISPATCH_WAIT_REASON_PREPARING_WORKSPACE)) => {
                    reason
                }
                Some(reason) if is_unlabelled_wait_code(reason) => DISPATCH_WAIT_REASON_UNCLASSIFIED,
                _ => DISPATCH_WAIT_REASON_DISPATCHING,
            };
            Ok(DispatchWait::named(reason))
        }
        ExecutionStatus::WaitingDependency => for_gated(conn, execution, walk),
        ExecutionStatus::Ready | ExecutionStatus::Queued => for_ready(conn, execution, now, walk),
        ExecutionStatus::WaitingReview if review == ReviewNaming::Deferred => Ok(DispatchWait::default()),
        ExecutionStatus::WaitingReview => review_wait(conn, &execution.work_item_id, walk),
        // The set-based pass that names review cards also says when a merge
        // wait hides a deferred conflict; a single-item read asks here.
        ExecutionStatus::WaitingMerge if review == ReviewNaming::Deferred => {
            Ok(DispatchWait::named(DISPATCH_WAIT_REASON_AWAITING_MERGE))
        }
        ExecutionStatus::WaitingMerge => unscheduled_wait::merge_wait(conn, &execution.work_item_id),
        _ => Ok(DispatchWait::default()),
    }?;
    if execution.kind == ExecutionKind::PrReview
        && matches!(execution.status, ExecutionStatus::Ready | ExecutionStatus::Queued)
    {
        let label: Option<String> = conn
            .query_row(
                &crate::review::light_review_fallback::queued_label_sql("?1"),
                [&execution.id],
                |row| row.get(0),
            )
            .optional()?;
        // Member routing changes independently of the execution's wait fields.
        wait.reads_other_items = true;
        if let Some(label) = label {
            wait.label = Some(
                if wait.reason.as_deref() == Some(DISPATCH_WAIT_REASON_AWAITING_DISPATCH) {
                    wait.reason =
                        Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_REVIEW_BATCH.to_owned());
                    label
                } else {
                    format!("{}; {label}", wait.label.unwrap_or_default())
                },
            );
            wait.complete_caption = true;
        }
    }
    if wait.is_unclassified() {
        super::wait_diagnostics::log_unclassified(
            conn,
            &[super::wait_diagnostics::Unclassified {
                work_item_id: &execution.work_item_id,
                execution_id: Some(&execution.id),
                execution_status: Some(execution.status.as_str()),
            }],
        );
    }
    Ok(wait)
}

/// A `waiting_dependency` row is off the scheduler's walk, so a hold a drain
/// pass recorded while it was `ready` no longer says anything about it. It is
/// waiting behind an unmet prerequisite, behind its project's order, or (with
/// automatic start off) for an explicit start. Anything else is a row nothing
/// will promote.
fn for_gated(conn: &Connection, execution: &WorkExecution, walk: RootWalk) -> Result<DispatchWait> {
    // Reuse dispatch's revision-aware satisfaction rules, including same-PR
    // sequencing. A missing prerequisite row still gates.
    let mut wait = if let Some(id) = deps::gating_prereqs_for(conn, &execution.work_item_id)?.first() {
        DispatchWait::behind(DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, blocker_for(conn, id)?)
    } else {
        match query_task(conn, &execution.work_item_id)? {
            Some(task) => match project_order_head(conn, &task)? {
                Some(head) => DispatchWait::behind(DISPATCH_WAIT_REASON_PROJECT_ORDER, blocker_for(conn, &head)?),
                None if task.status == TaskStatus::Todo && !task.autostart => {
                    DispatchWait::named(DISPATCH_WAIT_REASON_AUTOSTART_OFF)
                }
                None => DispatchWait::named(DISPATCH_WAIT_REASON_UNCLASSIFIED),
            },
            None => DispatchWait::named(DISPATCH_WAIT_REASON_UNCLASSIFIED),
        }
    };
    wait.reads_other_items = true;
    if walk == RootWalk::Apply && wait.reason.as_deref() == Some(DISPATCH_WAIT_REASON_WAITING_DEPENDENCY) {
        wait.apply_root(&super::wait_root::resolve(conn, &execution.work_item_id)?);
    }
    Ok(wait)
}

/// Batch the direct dependency inputs before the board overlays its shared
/// root walk. Ungated parked executions still use the project-order/start rule.
pub(super) fn for_gated_many(
    conn: &Connection,
    executions: &[WorkExecution],
    roots: &HashMap<String, super::wait_root::WaitRoot>,
    now: i64,
) -> Result<HashMap<String, DispatchWait>> {
    let gated: Vec<_> = executions
        .iter()
        .filter(|e| e.status == ExecutionStatus::WaitingDependency)
        .collect();
    let ids: Vec<_> = gated.iter().map(|e| e.work_item_id.as_str()).collect();
    let prerequisites = deps::gating_prereqs_many(conn, &ids)?;
    // The root overlay replaces the immediate blocker. Reuse its already
    // projected blocker instead of computing a review-family projection that
    // would immediately be discarded. Empty roots/cycles retain the direct one.
    let root_blockers: HashMap<_, _> = roots
        .iter()
        .filter_map(|(id, root)| root.first_blocker().map(|blocker| (id, blocker)))
        .collect();
    let blocker_ids: Vec<_> = prerequisites
        .iter()
        .filter(|(id, _)| !root_blockers.contains_key(id))
        .filter_map(|(_, ids)| ids.first().map(String::as_str))
        .collect();
    let blockers = super::status_reason::dispatch_blockers_many(conn, &blocker_ids)?;
    let mut waits = HashMap::new();
    for execution in gated {
        let wait = if let Some(first) = prerequisites.get(&execution.work_item_id).and_then(|ids| ids.first()) {
            let blocker = root_blockers
                .get(&execution.work_item_id)
                .or_else(|| blockers.get(first))
                .cloned();
            let mut wait = DispatchWait::behind(DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, blocker);
            wait.reads_other_items = true;
            wait
        } else {
            for_execution_naming(conn, Some(execution), now, ReviewNaming::Deferred, RootWalk::Skip)?
        };
        waits.insert(execution.work_item_id.clone(), wait);
    }
    Ok(waits)
}

/// Codes that describe a claimed run's startup. A row that left `claimed` by a
/// path that does not clear them must not render them as a recorded hold.
fn is_startup_phase_code(reason: &str) -> bool {
    use boss_engine_storage_values::dispatch_wait::{
        DISPATCH_WAIT_REASON_DISPATCHING, DISPATCH_WAIT_REASON_LEASING_WORKSPACE,
        DISPATCH_WAIT_REASON_PREPARING_WORKSPACE,
    };
    matches!(
        reason,
        DISPATCH_WAIT_REASON_DISPATCHING
            | DISPATCH_WAIT_REASON_LEASING_WORKSPACE
            | DISPATCH_WAIT_REASON_PREPARING_WORKSPACE
    )
}

/// A `ready` row waits out a dispatch deadline, sits behind a hold the
/// scheduler recorded on its last pass, or has not been reached by a pass yet.
fn for_ready(conn: &Connection, execution: &WorkExecution, now: i64, walk: RootWalk) -> Result<DispatchWait> {
    if let Some(epoch) = execution
        .dispatch_not_before
        .as_deref()
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|epoch| *epoch > now)
    {
        let mut wait = not_before_wait(conn, execution)?;
        wait.not_before = Some(epoch.to_string());
        return Ok(wait);
    }
    if let Some(reason) = execution
        .dispatch_wait_reason
        .as_ref()
        .filter(|reason| !reason.trim().is_empty() && !is_startup_phase_code(reason))
    {
        let blocker_id = wait_snapshot(conn, &execution.id)?.blocker_id;
        match blocker_id {
            // A persisted chain hold is only current while its named writer/reviewer is live.
            // Do not carry its prose or link through the gap before the next scheduler pass.
            Some(id) if !blocker_is_live(conn, &id)? => {
                let mut wait = unheld(execution);
                wait.reads_other_items = true;
                return Ok(wait);
            }
            Some(id) => {
                let mut wait = recorded(reason);
                wait.blocker = blocker_for(conn, &id)?;
                wait.reads_other_items = true;
                return Ok(wait);
            }
            None => return recorded_ready(conn, execution, reason, walk),
        }
    }
    Ok(unheld(execution))
}

/// A recorded hold, with a composed caption when a pending PR review is held
/// by dispatch focus. The reason stays the scheduler's own code; the phrase
/// names that hold (and outstanding CI) for the card.
fn recorded_ready(conn: &Connection, execution: &WorkExecution, reason: &str, walk: RootWalk) -> Result<DispatchWait> {
    if execution.kind == ExecutionKind::PrReview && reason == DISPATCH_WAIT_REASON_FOCUS_MODE {
        // These fallbacks read task, batch, verdict and focus state that the
        // board runtime epoch does not version, so the result must not be cached.
        if unscheduled_wait::review_targets_earlier_pre_merge_head(conn, execution)? {
            let mut wait = review_wait(conn, &execution.work_item_id, walk)?;
            wait.reads_other_items = true;
            return Ok(wait);
        }
        // A post-merge or otherwise non-current-head review keeps the
        // scheduler's own focus hold; only a current-head review is composed.
        let focus = super::dispatch_focus::load_dispatch_focus_on(conn)?;
        if !focus.is_active() || !unscheduled_wait::review_targets_current_head(conn, execution)? {
            let mut wait = recorded(reason);
            wait.reads_other_items = true;
            return Ok(wait);
        }
        let task = query_task(conn, &execution.work_item_id)?;
        let ci = match task.as_ref() {
            Some(task) => owner_ci_for(conn, task)?,
            None => None,
        };
        let names = super::dispatch_focus::focus_target_names_for(conn, &focus)?;
        return Ok(DispatchWait {
            reason: Some(reason.to_owned()),
            label: Some(review_head_wait_label(
                ci.as_deref(),
                ReviewHeadReview::FocusHeld { names },
            )),
            reads_other_items: true,
            complete_caption: true,
            ..DispatchWait::default()
        });
    }
    Ok(recorded(reason))
}

/// CI names from the PR owner root, matching [`super::unscheduled_wait`]'s
/// Review-lane classifier.
fn owner_ci_for(conn: &Connection, task: &Task) -> Result<Option<Vec<String>>> {
    let roots = chain_roots(conn, &[task.id.as_str()])?;
    let owner_id = roots.get(&task.id).map(String::as_str).unwrap_or(task.id.as_str());
    if owner_id == task.id {
        return Ok(super::unscheduled_wait::ci_names_if_outstanding(task));
    }
    Ok(query_task(conn, owner_id)?
        .as_ref()
        .and_then(super::unscheduled_wait::ci_names_if_outstanding))
}

/// A hold the scheduler recorded. A code nobody gave a phrase is not shown as
/// an identifier: it is the unclassified anomaly.
fn recorded(reason: &str) -> DispatchWait {
    if is_unlabelled_wait_code(reason) {
        return DispatchWait {
            reason: Some(DISPATCH_WAIT_REASON_UNCLASSIFIED.to_owned()),
            label: Some(dispatch_wait_phrase(reason)),
            ..DispatchWait::default()
        };
    }
    DispatchWait {
        reason: Some(reason.to_owned()),
        label: Some(dispatch_wait_phrase(reason)),
        ..DispatchWait::default()
    }
}

/// A pending row with no hold on it. `ready` means the scheduler's next pass
/// claims it or records what stops it. A `queued` row is waiting for an
/// interactive worker slot — the mint-time budget left it off the ready
/// walk — so name the capacity wait even if the reconciler has not yet
/// stamped a sentence.
fn unheld(execution: &WorkExecution) -> DispatchWait {
    if execution.status == ExecutionStatus::Ready {
        DispatchWait::named(DISPATCH_WAIT_REASON_AWAITING_DISPATCH)
    } else if execution.status == ExecutionStatus::Queued {
        DispatchWait::named(DISPATCH_WAIT_REASON_INTERACTIVE_CAP)
    } else {
        DispatchWait::named(DISPATCH_WAIT_REASON_UNCLASSIFIED)
    }
}

/// Classify the current deadline by its writer.
fn not_before_wait(conn: &Connection, execution: &WorkExecution) -> Result<DispatchWait> {
    let source: Option<String> = conn.query_row(
        "SELECT dispatch_not_before_source FROM work_executions WHERE id = ?1",
        [&execution.id],
        |row| row.get(0),
    )?;
    if matches!(
        source.as_deref(),
        Some(
            DISPATCH_WAIT_REASON_DRIVER_QUOTA
                | DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
                | DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
                | DISPATCH_WAIT_REASON_KIRO_CONCURRENCY
                | DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY
                | DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY
                | DISPATCH_WAIT_REASON_BEDROCK_BUDGET
                | DISPATCH_WAIT_REASON_OPENROUTER_BUDGET
        )
    ) {
        let label = execution
            .dispatch_wait_reason
            .clone()
            .unwrap_or_else(|| "Waiting for provider limit".to_owned());
        return Ok(DispatchWait::builder()
            .reason(if source.as_deref() == Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA) {
                crate::review_batch_quota::parked_wait_code(&label).to_owned()
            } else {
                source.unwrap()
            })
            .label(label)
            .failures(Vec::new())
            .reads_other_items(false)
            .build());
    }
    if source.as_deref() == Some(DISPATCH_WAIT_REASON_FAILURE_BACKOFF) {
        let failures = collect_dispatch_failures(conn, execution)?;
        return Ok(DispatchWait::builder()
            .reason(DISPATCH_WAIT_REASON_FAILURE_BACKOFF)
            .label(failure_backoff_wait_label(attempt_number(&failures, execution)))
            .failures(failures)
            // Failure details have no runtime epoch triggers.
            .reads_other_items(true)
            .build());
    }
    Ok(DispatchWait::named(not_before_reason(source.as_deref())))
}

/// Classify a future dispatch hold from the scheduler's source, shared with
/// batched wait-root classification.
pub(super) fn not_before_reason(source: Option<&str>) -> &'static str {
    match source {
        Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA) => DISPATCH_WAIT_REASON_DRIVER_QUOTA,
        Some(DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT) => DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
        Some(DISPATCH_WAIT_REASON_KIRO_CONCURRENCY) => DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
        Some(DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY) => DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
        Some(DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY) => DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
        Some(DISPATCH_WAIT_REASON_BEDROCK_BUDGET) => DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
        Some(DISPATCH_WAIT_REASON_OPENROUTER_BUDGET) => DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
        Some(DISPATCH_WAIT_REASON_FAILURE_BACKOFF) => DISPATCH_WAIT_REASON_FAILURE_BACKOFF,
        Some(DISPATCH_WAIT_REASON_HOST_LEASE_PARK) => DISPATCH_WAIT_REASON_HOST_LEASE_PARK,
        _ => DISPATCH_WAIT_REASON_NOT_BEFORE,
    }
}

fn nonempty_text(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

/// One entry per failed start or failed execution in the current retry sequence.
fn collect_dispatch_failures(conn: &Connection, execution: &WorkExecution) -> Result<Vec<DispatchFailureAttempt>> {
    let work_item_id = execution.work_item_id.as_str();
    let current_execution_id = execution.id.as_str();
    // Read-only kinds (PR review batch members) share a work item, so another
    // member's failures are siblings, never earlier attempts of this one.
    let own_history_only = execution.kind.never_writes_pr_branch();
    let mut stmt = conn.prepare_cached(
        "SELECT e.id, e.last_error, e.finished_at, e.created_at, r.error_text, r.finished_at
         FROM work_executions e
         LEFT JOIN work_runs r ON r.id = (
             SELECT id FROM work_runs WHERE execution_id = e.id ORDER BY created_at DESC, id DESC LIMIT 1)
         WHERE e.work_item_id = ?1
           AND e.kind = (SELECT kind FROM work_executions WHERE id = ?2)
           AND e.rowid <= (SELECT rowid FROM work_executions WHERE id = ?2)
           AND e.rowid > COALESCE((SELECT MAX(done.rowid) FROM work_executions done
               WHERE done.work_item_id = ?1 AND done.kind = e.kind
                 AND done.rowid < (SELECT rowid FROM work_executions WHERE id = ?2)
                 AND done.status NOT IN ('failed', 'orphaned') AND done.finished_at IS NOT NULL), 0)
           AND (e.status IN ('failed', 'orphaned') OR e.id = ?2)
           AND (?3 = 0 OR e.id = ?2)
         ORDER BY e.rowid",
    )?;
    let rows = stmt
        .query_map(params![work_item_id, current_execution_id, own_history_only], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut failures = Vec::new();
    sql_table_mapper! {
        const DISPATCH_FAILURE_ATTEMPT_COLUMNS columns;
        fn map_dispatch_failure_attempt -> DispatchFailureAttempt { error_text, happened_at }
    }
    for (id, last_error, finished, created, run_error, run_finished) in rows {
        let mut starts = conn.prepare_cached(&format!(
            "SELECT {DISPATCH_FAILURE_ATTEMPT_COLUMNS} FROM dispatch_start_failures WHERE execution_id = ?1 ORDER BY rowid"
        ))?;
        let recorded = starts
            .query_map([&id], map_dispatch_failure_attempt)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        failures.extend(recorded);
        if id == current_execution_id {
            continue;
        }
        let error = nonempty_text(run_error).or_else(|| nonempty_text(last_error));
        if let Some(error_text) = error {
            failures.push(DispatchFailureAttempt {
                error_text,
                happened_at: finished.or(run_finished).unwrap_or(created),
            });
        }
    }
    Ok(failures)
}

/// The earlier task of `task`'s project that the reconciler's ordinal chain
/// holds it behind, or `None` when the chain does not hold it.
///
/// Mirrors `reconcile_tasks`: the project's `project_task` / `design` rows
/// in `(ordinal, created_at, id)` order, where only the first one that still
/// accepts an execution is `ready`. Plan-recovery designs sit outside the
/// chain. A task that is already `active`, or that
/// does not accept an execution itself, is not held by the chain.
pub(crate) fn project_order_head(conn: &Connection, task: &Task) -> Result<Option<String>> {
    if !matches!(task.kind, TaskKind::ProjectTask | TaskKind::Design)
        || task.status == TaskStatus::Active
        || task.created_via == boss_protocol::CREATED_VIA_PLAN_RECOVERY
        || !task_accepts_execution(task)
    {
        return Ok(None);
    }
    let Some(project_id) = task.project_id.as_deref() else {
        return Ok(None);
    };
    // Rows that can never accept an execution are dropped in SQL; the rest go
    // through the reconciler's own predicate.
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM tasks
         WHERE project_id = ?1 AND deleted_at IS NULL
           AND kind IN ('project_task', 'design')
           AND status NOT IN ('done', 'archived', 'in_review')
           AND created_via != ?2
         ORDER BY ordinal IS NULL, ordinal ASC, created_at ASC, id ASC",
    )?;
    let ids = stmt
        .query_map([project_id, boss_protocol::CREATED_VIA_PLAN_RECOVERY], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        if id == task.id {
            return Ok(None);
        }
        if query_task(conn, &id)?.is_some_and(|earlier| task_accepts_execution(&earlier)) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The one item-level classification: why `task` is waiting rather than
/// running, or the default (no reason) when it is not waiting on dispatch.
/// `latest` is the item's most recent execution.
///
/// A pending latest execution is classified from that row; otherwise the
/// item is classified from its own row ([`for_unscheduled`]). Every surface
/// that names a wait goes through here, so they cannot disagree.
pub(super) fn for_item(
    conn: &Connection,
    task: &Task,
    latest: Option<&WorkExecution>,
    now: i64,
) -> Result<DispatchWait> {
    if crate::project_plans::correction_enabled(conn)?
        && let Some(reason) = crate::project_plans::hold_reason_for_task(conn, &task.id)?
    {
        return Ok(DispatchWait::plan_correction(&reason));
    }
    if latest.is_some_and(|execution| {
        matches!(
            execution.status,
            ExecutionStatus::WaitingDependency
                | ExecutionStatus::Ready
                | ExecutionStatus::Queued
                | ExecutionStatus::Claimed
                | ExecutionStatus::WaitingReview
                | ExecutionStatus::WaitingMerge
        )
    }) {
        return for_execution(conn, latest, now);
    }
    Ok(for_unscheduled(
        conn,
        task,
        latest.map(|execution| &execution.status),
        latest.map(|execution| execution.id.as_str()),
    )?
    .unwrap_or_default())
}

/// Classify an item with nothing pending for it: a card the board lists as
/// queued (`todo` with automatic start on), an `active` item with no run
/// pending or live, or an item in review. `latest` is the status of the
/// item's most recent execution. Returns `None` when the item is in none of
/// those states.
///
/// This is [`unscheduled_wait::classify`] for one item; a caller holding many
/// items passes them all to [`annotate_unscheduled_many`] instead, which
/// costs the same statements as one.
pub(super) fn for_unscheduled(
    conn: &Connection,
    task: &Task,
    latest: Option<&ExecutionStatus>,
    execution_id: Option<&str>,
) -> Result<Option<DispatchWait>> {
    let (mut waits, _) = unscheduled_wait::classify(
        conn,
        &[Candidate {
            task,
            latest,
            execution_id,
        }],
        None,
        RootWalk::Apply,
    )?;
    Ok(waits.remove(&task.id))
}

/// The wait of a run parked waiting for review, named from its item's row.
fn review_wait(conn: &Connection, id: &str, walk: RootWalk) -> Result<DispatchWait> {
    match query_task(conn, id)? {
        Some(task) => unscheduled_wait::review_wait(conn, &task, walk),
        None => Ok(DispatchWait::named(DISPATCH_WAIT_REASON_UNCLASSIFIED)),
    }
}

/// Write [`for_unscheduled`]'s answer onto `runtime`, for a caller that holds
/// one task row.
pub(super) fn annotate_unscheduled(conn: &Connection, task: &Task, runtime: &mut TaskRuntime) -> Result<()> {
    annotate_unscheduled_many(conn, [(task, runtime)], None).map(|_| ())
}

/// Write [`for_unscheduled`]'s answer onto every card's runtime with a number
/// of statements that does not depend on how many cards there are. Applied
/// after the execution-keyed projection and after any board runtime cache
/// hit, because the answer comes from the task row, which that cache does not
/// version.
///
/// Inputs include the task and parent chain, executions, project/product,
/// recovery attention, deliberate parks, pause metadata and review batches.
/// The board journal invalidates these inputs, including cycle-root holds;
/// this annotation is recomputed after every execution-cache hit.
///
/// `counter`, when given, attributes statements to the returned branch costs.
pub(super) fn annotate_unscheduled_many<'a>(
    conn: &Connection,
    cards: impl IntoIterator<Item = (&'a Task, &'a mut TaskRuntime)>,
    counter: Option<&super::db_diagnostics::StatementCounter<'_>>,
) -> Result<ClassifyCost> {
    let mut cards: Vec<(&Task, &mut TaskRuntime)> = cards.into_iter().collect();
    let (mut waits, cost) = {
        let candidates: Vec<Candidate<'_>> = cards
            .iter()
            .map(|(task, runtime)| Candidate {
                task,
                latest: runtime.execution_status.as_ref(),
                execution_id: runtime.execution_id.as_deref(),
            })
            .collect();
        unscheduled_wait::classify(conn, &candidates, counter, RootWalk::Apply)?
    };
    for (task, runtime) in &mut cards {
        if let Some(wait) = waits.remove(&task.id) {
            if wait.complete_caption
                && runtime.queued_display.is_none()
                && let Some(label) = wait.label.clone().filter(|label| !label.trim().is_empty())
            {
                runtime.queued_display = Some(boss_protocol::QueuedDisplay {
                    text: label,
                    next_up_text: None,
                    tooltip_times: Vec::new(),
                });
            }
            runtime.next_actor = wait.next_actor.or_else(|| {
                wait.reason
                    .as_deref()
                    .map(|reason| actor_for_wait_reason(reason).to_owned())
            });
            runtime.dispatch_wait_reason = wait.reason;
            runtime.dispatch_wait_label = wait.label;
            if wait.not_before.is_some() {
                runtime.dispatch_not_before = wait.not_before;
            }
            runtime.dispatch_wait_blocker = wait.blocker.map(Box::new);
            runtime.wait_chain = wait.wait_chain;
        }
    }
    Ok(cost)
}

/// Whether a recorded chain-hold blocker still holds the chain: running, waiting on a human,
/// or claimed (in-flight, cube setup not yet committed to `running`). The scheduler holds on
/// in-flight siblings too, so `query_live_execution_for_work_item` alone would drop that window.
fn blocker_is_live(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions
         WHERE work_item_id = ?1 AND status IN ('claimed', 'running', 'waiting_human'))",
        [work_item_id],
        |row| row.get(0),
    )?)
}

fn blocker_for(conn: &Connection, id: &str) -> Result<Option<DispatchWaitBlocker>> {
    super::status_reason::dispatch_blocker_for(conn, id)
}

/// Persisted dispatch hold, read together from the execution row.
#[derive(Debug, PartialEq, Eq)]
pub struct DispatchWaitSnapshot {
    pub reason: Option<String>,
    pub blocker_id: Option<String>,
    pub since: Option<String>,
}

fn wait_snapshot(conn: &Connection, execution_id: &str) -> Result<DispatchWaitSnapshot> {
    Ok(conn.query_row(
        "SELECT dispatch_wait_reason, dispatch_wait_blocker_id, dispatch_wait_since
         FROM work_executions WHERE id = ?1",
        [execution_id],
        |row| {
            Ok(DispatchWaitSnapshot {
                reason: row.get(0)?,
                blocker_id: row.get(1)?,
                since: row.get(2)?,
            })
        },
    )?)
}

fn attempt_number(failures: &[DispatchFailureAttempt], execution: &WorkExecution) -> i64 {
    // Terminal pre-start failures include the current attempt in the counter,
    // but do not append it to history. Started runs keep the usual +1.
    let terminal_start = execution.status == ExecutionStatus::Failed
        && execution.started_at.is_none()
        && execution.pre_start_failure_count > 0;
    let preceding_starts = execution.pre_start_failure_count - i64::from(terminal_start);
    (failures.len() as i64).max(preceding_starts.max(execution.transient_failure_count)) + 1
}

/// What one [`WorkDb::list_unexplained_dispatch_waits`] pass read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UnexplainedWaitCost {
    /// Pending executions projected one by one.
    pub pending_executions: usize,
    /// Queued, idle `active` and in-review items listed for classification.
    pub unscheduled_items: usize,
    /// The set-based classification of those items, by branch.
    pub classified: ClassifyCost,
    /// Every statement the pass ran.
    pub statements: u64,
    pub millis: f64,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The persisted dispatch reason, blocker and timestamp from one row read.
    pub fn dispatch_wait_snapshot(&self, execution_id: &str) -> Result<DispatchWaitSnapshot> {
        let conn = self.connect()?;
        wait_snapshot(&conn, execution_id)
    }

    /// Current dispatch attempt, including failures that never created a run row.
    pub fn dispatch_attempt_number(&self, execution: &WorkExecution) -> Result<i64> {
        let conn = self.connect()?;
        let failures = collect_dispatch_failures(&conn, execution)?;
        Ok(attempt_number(&failures, execution))
    }

    /// Every wait the engine has not explained, for the scheduler heartbeat.
    ///
    /// Two kinds of row come back. An unclassified wait is one the classifier
    /// could not name: a pending execution with no hold, gate or order behind
    /// it, or a card queued on the board with no execution and no reason for
    /// the reconciler to have withheld one. An `awaiting_dispatch` wait is a
    /// `ready` row no scheduler pass has claimed or held yet, which is
    /// expected for a moment and unexplained if it lasts. The caller decides
    /// how long is too long.
    ///
    /// A `waiting_dependency` row only counts while its task is one the board
    /// shows as waiting (`active`, or `todo` with automatic start on).
    ///
    /// The read holds the engine's one database connection, so what it costs
    /// is what every other writer waits behind on each beat. Items with
    /// nothing pending are classified as sets: the statements this runs do
    /// not grow with the number of queued, idle or in-review items, and only
    /// a pending execution still costs its own projection. Each pass logs
    /// its cost at `debug`.
    pub fn list_unexplained_dispatch_waits(&self) -> Result<Vec<UnexplainedWait>> {
        let (waits, cost) = self.list_unexplained_dispatch_waits_measured()?;
        tracing::debug!(
            duration_ms = cost.millis,
            statements = cost.statements,
            pending_executions = cost.pending_executions,
            unscheduled_items = cost.unscheduled_items,
            classify_statements = cost.classified.statements(),
            queued = cost.classified.queued.cards,
            idle_active = cost.classified.idle_active.cards,
            review = cost.classified.review.cards,
            unexplained = waits.len(),
            "unexplained dispatch waits: pass complete",
        );
        Ok(waits)
    }

    /// [`Self::list_unexplained_dispatch_waits`] with what the pass cost.
    pub(crate) fn list_unexplained_dispatch_waits_measured(
        &self,
    ) -> Result<(Vec<UnexplainedWait>, UnexplainedWaitCost)> {
        let conn = self.connect()?;
        let started = std::time::Instant::now();
        let counter = super::db_diagnostics::StatementCounter::install(&conn);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut waits = Vec::new();

        let pending: Vec<WorkExecution> = {
            let mut stmt = conn.prepare(&format!(
                // The status index is named: with the statistics an upgraded
                // database carries, the planner otherwise walks every
                // execution ever recorded on each scheduler beat.
                "SELECT {} FROM work_executions we INDEXED BY work_executions_ready_idx
                 WHERE we.status IN ('queued', 'ready', 'claimed', 'waiting_dependency', 'waiting_review', 'waiting_merge')
                 ORDER BY we.created_at ASC, we.id ASC",
                EXECUTION_COLUMNS
            ))?;
            let rows = stmt.query_map([], map_execution)?;
            collect_rows(rows)?
        };
        // Runs parked for review are named from their items' rows, together.
        let mut parked: Vec<&str> = pending
            .iter()
            .filter(|execution| execution.status == ExecutionStatus::WaitingReview)
            .map(|execution| execution.work_item_id.as_str())
            .collect();
        parked.sort_unstable();
        parked.dedup();
        let parked_tasks = query_tasks(&conn, &parked)?;
        let parked_waits =
            unscheduled_wait::review_waits(&conn, &parked_tasks.iter().collect::<Vec<_>>(), RootWalk::Skip)?;
        let pending_count = pending.len();
        for execution in pending {
            let reason = if execution.status == ExecutionStatus::WaitingReview {
                // A run whose item no longer exists has nothing to name it.
                parked_waits
                    .get(&execution.work_item_id)
                    .is_none_or(DispatchWait::is_unclassified)
                    .then(|| DISPATCH_WAIT_REASON_UNCLASSIFIED.to_owned())
            } else {
                let wait = for_execution_naming(&conn, Some(&execution), now, ReviewNaming::Inline, RootWalk::Skip)?;
                let awaiting = wait.reason.as_deref() == Some(DISPATCH_WAIT_REASON_AWAITING_DISPATCH);
                (wait.is_unclassified() || awaiting).then(|| wait.reason.unwrap_or_default())
            };
            let Some(reason) = reason else {
                continue;
            };
            let task = query_task(&conn, &execution.work_item_id)?;
            let board_waiting = task.as_ref().is_none_or(|task| {
                task.deleted_at.is_none()
                    && (task.status == TaskStatus::Active || (task.status == TaskStatus::Todo && task.autostart))
            });
            if execution.status == ExecutionStatus::WaitingDependency && !board_waiting {
                continue;
            }
            waits.push(UnexplainedWait {
                work_item_id: execution.work_item_id.clone(),
                reason,
                task_status: task.map(|task| task.status.as_str().to_owned()),
                execution: Some(execution),
            });
        }

        // Every item with nothing pending, with its row and the status of its
        // latest run, in one read: queued cards first, then `active` and
        // in-review items, each by id. Queued rows whose own columns already
        // name the hold (deferred, human-driven, parked) are skipped in SQL:
        // this runs on every heartbeat and a product can carry many of them.
        // Most idle `active` items are `awaiting_redispatch`, because the
        // orphan sweep starts a replacement. The classifier decides them all
        // together; any it cannot name is reported.
        let unscheduled: Vec<(Task, Option<ExecutionStatus>, Option<String>)> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT {columns},
                        (SELECT e.status FROM work_executions e
                         WHERE e.work_item_id = tasks.id AND e.kind <> 'progression'
                         ORDER BY e.status = 'abandoned', e.created_at DESC, e.id DESC
                         LIMIT 1),
                        (SELECT e.id FROM work_executions e
                         WHERE e.work_item_id = tasks.id AND e.kind <> 'progression'
                         ORDER BY e.status = 'abandoned', e.created_at DESC, e.id DESC
                         LIMIT 1)
                 FROM tasks
                 WHERE deleted_at IS NULL
                   AND ((status = 'todo' AND autostart = 1
                         AND COALESCE(deferred, 0) = 0 AND COALESCE(human_driven, 0) = 0
                         AND parked_at IS NULL)
                        OR status IN ('active', 'in_review'))
                   AND NOT EXISTS (
                       SELECT 1 FROM work_executions we
                       WHERE we.work_item_id = tasks.id
                         AND we.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned'))
                 ORDER BY status = 'todo' DESC, id ASC",
                columns = super::query_ensure::TASK_COLUMNS
            ))?;
            let rows = stmt.query_map([], |row| {
                let task = map_task(row)?;
                let column = row.as_ref().column_count() - 2;
                let latest: Option<String> = row.get(column)?;
                let latest = latest
                    .map(|raw| parse_text_column::<ExecutionStatus>(column, &raw))
                    .transpose()?;
                let execution_id: Option<String> = row.get(column + 1)?;
                Ok((task, latest, execution_id))
            })?;
            collect_rows(rows)?
        };
        let candidates: Vec<Candidate<'_>> = unscheduled
            .iter()
            .map(|(task, latest, execution_id)| Candidate {
                task,
                latest: latest.as_ref(),
                execution_id: execution_id.as_deref(),
            })
            .collect();
        let (classified, cost) = unscheduled_wait::classify(&conn, &candidates, Some(&counter), RootWalk::Skip)?;
        for (task, _, _) in &unscheduled {
            if classified.get(&task.id).is_some_and(DispatchWait::is_unclassified) {
                waits.push(UnexplainedWait {
                    work_item_id: task.id.clone(),
                    execution: None,
                    reason: DISPATCH_WAIT_REASON_UNCLASSIFIED.to_owned(),
                    task_status: Some(task.status.as_str().to_owned()),
                });
            }
        }
        let cost = UnexplainedWaitCost {
            pending_executions: pending_count,
            unscheduled_items: unscheduled.len(),
            classified: cost,
            statements: counter.total(),
            millis: started.elapsed().as_secs_f64() * 1000.0,
        };
        Ok((waits, cost))
    }

    /// Reclassify a `ready` row that scheduler passes have left unexplained as
    /// [`DISPATCH_WAIT_REASON_UNCLASSIFIED`], so its card stops saying it is
    /// about to be dispatched. `observed_reason` is the recorded hold the
    /// caller classified from; the write is skipped (returning `false`) when
    /// the row has since been claimed or given a hold. The next pass that
    /// claims the row or records a real hold replaces this value.
    pub fn mark_dispatch_wait_unclassified(&self, execution_id: &str, observed_reason: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE work_executions
             SET dispatch_wait_reason = ?2, dispatch_wait_since = ?3, dispatch_wait_blocker_id = NULL
             WHERE id = ?1 AND status = 'ready' AND dispatch_wait_reason IS ?4",
            params![
                execution_id,
                DISPATCH_WAIT_REASON_UNCLASSIFIED,
                now_string(),
                observed_reason
            ],
        )?;
        Ok(changed > 0)
    }
}
