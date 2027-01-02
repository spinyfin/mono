//! One current merge outcome, rather than a concatenation of historical facts.
//!
//! Every status is built by [`build`], which has to be told who acts next.
//! A status that waits on a person therefore always carries the step the
//! popover offers as a button, and one that waits on Boss or on something
//! outside Boss says so. `merge_popover_invariant_tests.rs` holds that across
//! every reason a merge request can end.
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_DISPATCH_PAUSED, DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
    DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT, actor_for_wait_reason,
};
#[path = "merge_popover_states.rs"]
mod states;
use boss_protocol::{
    MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_ATTEMPT_ENDED,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
    MERGE_INTENT_REASON_BLOCKED, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
    MERGE_INTENT_REASON_CHANGES_REQUESTED, MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED, MERGE_INTENT_REASON_REMERGE_LIMIT,
    MERGE_INTENT_REASON_REMERGE_REFUSED, MERGE_INTENT_REASON_REMERGE_UNANSWERED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
    MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST, MERGE_POPOVER_ACTION_OPEN_REVISION,
    MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS, MERGE_POPOVER_ACTION_REQUEST_MERGE,
    MERGE_POPOVER_ACTION_RESUME_DISPATCH, MERGE_POPOVER_ACTION_START_REVIEW, MERGE_POPOVER_ACTION_UNPARK,
    MERGE_POPOVER_ACTION_UNPARK_PROJECT, MergeIntent, MergePopoverStatus, NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL,
    NEXT_ACTOR_HUMAN, Task, TaskRuntime, TaskStatus,
};
use states::Presentation;
use std::collections::HashMap;

fn delta_review_failure_popover(intent: &MergeIntent) -> Option<(Presentation, &'static str, MergeStep)> {
    if !intent.is_active() || intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
        return None;
    }
    let detail = intent.detail.as_deref().map(str::trim).filter(|d| !d.is_empty())?;
    if detail == crate::merge_intent_continuation::DELTA_REVIEW_IN_PROGRESS_DETAIL
        || crate::merge_intent_continuation::is_review_fix_hold(detail)
    {
        return None;
    }
    if detail.contains("found issues") {
        Some((
            Presentation::ReviewFindingsNeedAttention,
            "The AI review found issues that were not addressed. Open the review findings and address them before the merge can continue.",
            MergeStep::Human(MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS),
        ))
    } else {
        Some((
            Presentation::AutomaticRepairReviewNeedsAttention,
            "Automatic repair review could not complete. Open the pull request and resolve the review failure. The merge request stays active and Boss will retry the automatic review when it can start.",
            ON_PULL_REQUEST,
        ))
    }
}

fn is_review_fix_review(card: &Task) -> bool {
    card.merge_intent
        .as_ref()
        .and_then(|intent| intent.detail.as_deref())
        .is_some_and(|detail| detail.starts_with(crate::merge_intent_continuation::REVIEW_FIX_REVIEW_PREFIX))
}

/// Merge-specific presentation and offered controls. Dispatch waits obtain
/// their owner from the shared `actor_for_wait_reason` projection.
#[derive(Debug, Clone, Copy)]
enum MergeStep {
    /// No step is pending on this card: the merge is finished, was never
    /// requested on a card that cannot take a request yet, or is shown on
    /// another card.
    Nobody,
    /// Boss takes the next step without being asked.
    Boss,
    /// Something outside Boss, named in plain words. Boss resumes when it moves.
    External(&'static str),
    /// A person, with the step the popover offers them as a button.
    Human(&'static str),
}

/// The person decides in Boss: requesting the merge again is the recorded
/// decision that lets a stopped merge continue.
const ASK_AGAIN: MergeStep = MergeStep::Human(MERGE_POPOVER_ACTION_REQUEST_MERGE);
/// The person's first step is on the pull request itself.
const ON_PULL_REQUEST: MergeStep = MergeStep::Human(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST);

/// The pull request still conflicts, so pressing merge retries the conflict fix
/// even when a standing merge request is already pending.
fn still_conflicted(task: &Task) -> bool {
    task.pr_mergeable_state.as_deref() == Some("conflicting")
        || (task.blocked_reason.as_deref() == Some("merge_conflict")
            && task.pr_mergeable_state.as_deref() != Some("mergeable"))
        || task
            .merge_blocking_state
            .as_ref()
            .is_some_and(|blocking| matches!(blocking.kind.as_str(), "conflict" | "queue_rejected_conflict"))
}

/// Whether the card can take a merge request right now. Mirrors the request
/// handler and the card's own merge control: an open pull request that is not
/// already queued, on an item in review or blocked only on failed checks or a
/// merge conflict. A standing merge request that is still conflicted can be
/// pressed again to retry the conflict fix; the request stays pending.
fn can_request_merge(task: &Task) -> bool {
    if task.pr_url.as_deref().is_none_or(|url| url.is_empty()) {
        return false;
    }
    if task
        .design_plan_signoff
        .as_ref()
        .is_some_and(|signoff| signoff.blocks_merge)
    {
        return false;
    }
    // The projection marks a standing request held in Merging; nothing has
    // been submitted to a queue for it.
    if task
        .merge_queue_state
        .as_deref()
        .is_some_and(|state| state != crate::merge_intent_board::REQUESTED)
    {
        return false;
    }
    // A conflict that has already cleared returns to review on the next check
    // of the pull request; the popover names Boss, not a request.
    if task.status == TaskStatus::Blocked
        && task.blocked_reason.as_deref() == Some("merge_conflict")
        && task.pr_mergeable_state.as_deref() == Some("mergeable")
    {
        return false;
    }
    let status_ok = task.status == TaskStatus::InReview
        || (task.status == TaskStatus::Blocked
            && matches!(
                task.blocked_reason.as_deref(),
                Some("ci_failure" | "ci_failure_exhausted" | "merge_conflict")
            ));
    if !status_ok {
        return false;
    }
    task.merge_intent.as_ref().is_none_or(|intent| !intent.is_active()) || still_conflicted(task)
}

/// The only place a [`MergePopoverStatus`] is built.
fn build(
    task: &Task,
    summary: Presentation,
    detail: impl Into<String>,
    tone: &str,
    next: MergeStep,
) -> MergePopoverStatus {
    let status = MergePopoverStatus::builder()
        .request_merge(false)
        .stage(summary.stage())
        .summary(summary.summary())
        .detail(detail)
        .tone(tone);
    match next {
        MergeStep::Nobody => status.build(),
        MergeStep::Boss => status
            .next_actor(NEXT_ACTOR_BOSS)
            .next_step("Waiting on Boss. Nothing is needed from you.")
            .build(),
        MergeStep::External(what) => status
            .next_actor(NEXT_ACTOR_EXTERNAL)
            .next_step(format!("Waiting on {what}. Nothing is needed from you."))
            .build(),
        MergeStep::Human(action) => {
            // A card that cannot take a merge request never offers one: the
            // pull request is where the person can act instead.
            let action = if action == MERGE_POPOVER_ACTION_REQUEST_MERGE && !can_request_merge(task) {
                MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST
            } else {
                action
            };
            status
                .next_actor(NEXT_ACTOR_HUMAN)
                .next_step("Waiting on you.")
                .action(action)
                .build()
        }
    }
}

/// A merge that has not been requested waits on the person when the card can
/// take the request. On a card that cannot (the item is not in review yet),
/// nothing is pending, and the text must not suggest a request it would refuse.
fn unrequested(task: &Task, summary: Presentation, detail: &str, tone: &str) -> MergePopoverStatus {
    if let Some(signoff) = task.design_plan_signoff.as_ref().filter(|signoff| signoff.blocks_merge) {
        return build(
            task,
            Presentation::PlanReviewPending,
            format!("Plan: {}\n{}", signoff.size_summary, signoff.approval_statement),
            "progress",
            MergeStep::Boss,
        );
    }
    if can_request_merge(task) {
        return build(task, summary, detail, tone, ASK_AGAIN);
    }
    // An item blocked on a conflict returns to review on the next check of
    // its pull request once that pull request merges cleanly again. Parked
    // items are not checked, so nothing is promised for them.
    if task.status == TaskStatus::Blocked
        && task.blocked_reason.as_deref() == Some("merge_conflict")
        && task.pr_mergeable_state.as_deref() == Some("mergeable")
        && task.merge_queue_state.is_none()
        && !task.is_parked()
    {
        return build(
            task,
            Presentation::ConflictCleared,
            "The pull request no longer conflicts. Boss is returning this item to review, where the merge can be requested.",
            "progress",
            MergeStep::Boss,
        );
    }
    build(
        task,
        summary,
        "The merge can be requested once this item is in review.",
        tone,
        MergeStep::Nobody,
    )
}

/// Who clears a hold that keeps the AI review from starting, the sentence
/// that says so, and the tone.
fn review_hold_next(reason: &str) -> (MergeStep, &'static str, &'static str) {
    match reason {
        DISPATCH_WAIT_REASON_DISPATCH_PAUSED => (
            MergeStep::Human(MERGE_POPOVER_ACTION_RESUME_DISPATCH),
            "Resume dispatch to let the review start.",
            "attention",
        ),
        // The actor follows `actor_for_wait_reason`; the sentence tells the
        // person what clears the hold.
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION => (
            MergeStep::Boss,
            "The review starts once a driver's CLI is admitted.",
            "progress",
        ),
        DISPATCH_WAIT_REASON_FOCUS_MODE => (
            MergeStep::Human(MERGE_POPOVER_ACTION_START_REVIEW),
            "Start AI review explicitly to review this pull request outside the focus set.",
            "attention",
        ),
        _ => match actor_for_wait_reason(reason) {
            NEXT_ACTOR_HUMAN => (
                MergeStep::Human(MERGE_POPOVER_ACTION_START_REVIEW),
                "Start AI review explicitly for this pull request.",
                "attention",
            ),
            NEXT_ACTOR_EXTERNAL => (
                MergeStep::External("the dispatch hold"),
                if matches!(
                    reason,
                    DISPATCH_WAIT_REASON_DRIVER_QUOTA | DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
                ) {
                    "The review starts when provider quota is available."
                } else {
                    "Boss starts the review when the dispatch hold clears."
                },
                "attention",
            ),
            _ => (MergeStep::Boss, "Boss is checking review admission.", "progress"),
        },
    }
}

pub(crate) fn attach(
    conn: &rusqlite::Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    runtimes: &HashMap<&str, &TaskRuntime>,
) {
    let review_triggers = attach_background_review(conn, tasks, chores);
    let scoped_reviewer =
        crate::placement_switch::enabled(conn, crate::flags::SCOPED_MERGE_REVIEWER_STATUS.name).unwrap_or(true);
    let heads = load_current_heads(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "could not load pr heads for merge popovers");
        HashMap::new()
    });
    let reviews = load_reviews(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "could not load compact repair reviews");
        HashMap::new()
    });
    let ended_notes = crate::merge_request_ended::load_notes(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "could not load ended merge request explanations");
        HashMap::new()
    });
    let ids: Vec<_> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|card| {
            !card.status.is_terminal()
                && card.pr_url.is_some()
                && crate::merge_blocking::has_requested_merge(card)
                && matches!(card.ai_review_state.as_deref(), Some("stale" | "not_reviewed"))
        })
        .map(|card| card.id.as_str())
        .collect();
    let admissions = if ids.is_empty() {
        Vec::new()
    } else {
        crate::WorkDb::pre_merge_review_admission_candidates_in(conn, Some(&ids)).unwrap_or_else(|error| {
            tracing::warn!(?error, "could not load pending review admissions for merge popovers");
            Vec::new()
        })
    };
    let running_repairs = super::merge_intent_board::running_repairs(conn, tasks, chores);
    let repairs_with_their_own_card: std::collections::HashSet<&str> = running_repairs
        .values()
        .map(String::as_str)
        .filter(|id| {
            tasks
                .iter()
                .chain(chores.iter())
                .find(|task| task.id == *id)
                .is_some_and(|task| !task.board_folded_revision)
        })
        .collect();
    for card in tasks.iter_mut().chain(chores.iter_mut()) {
        let hold = runtimes.get(card.id.as_str()).copied();
        let current_head = heads.get(card.id.as_str()).map(String::as_str);
        let ended_note = card
            .merge_intent
            .as_ref()
            .and_then(|intent| ended_notes.get(&intent.id));
        card.merge_popover_status = ((card.pr_url.is_some() || card.revision_parent_pr_url.is_some())
            && !card.status.is_terminal())
        .then(|| {
            let mut status = resolve_with_reviewer_scope(
                card,
                hold,
                current_head,
                admissions.iter().any(|candidate| candidate.task_id == card.id),
                ended_note,
                scoped_reviewer,
                review_triggers.get(&card.id).copied(),
            );
            if let Some(repair) = running_repairs.get(&card.id)
                && (status.running_revision_id.is_none() || repairs_with_their_own_card.contains(repair.as_str()))
            {
                // The blocking state may name a queued conflict fix while a
                // different repair is running with its own Doing card; send
                // "Show running revision" to the card that is actually running.
                status.running_revision_id = Some(repair.clone());
            }
            if status.repair_review.is_some()
                && let Some(review) = card.merge_intent.as_ref().and_then(|i| reviews.get(&i.id))
            {
                let mut reviewed = review_status_for_kind(card, review.clone(), is_review_fix_review(card));
                if ended_intent_under_revision(card, current_head).is_some() {
                    status.repair_review = reviewed.repair_review;
                } else {
                    if !is_review_fix_review(card) && !reviewed.detail.starts_with(REPAIR_UNCONFIRMED) {
                        reviewed.detail = format!("{REPAIR_UNCONFIRMED}\n{}", reviewed.detail);
                    }
                    status = reviewed;
                }
            }
            if let Some(intent) = card.merge_intent.as_ref()
                && intent.is_active()
                && intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
                && let Some(bounce) = intent
                    .head_bounce
                    .as_ref()
                    .filter(|bounce| Some(bounce.current_head.as_str()) == current_head)
            {
                status.detail = format!("{}\n{}", bounce.explanation(), status.detail);
            }
            if let Some(signoff) = card.design_plan_signoff.as_ref()
                && !status.detail.contains(&signoff.approval_statement)
            {
                status.detail = format!(
                    "{}\nPlan: {}\n{}",
                    status.detail, signoff.size_summary, signoff.approval_statement
                );
            }
            if let Ok(Some(summary)) = crate::project_plans::correction_summary_for_work_item(conn, &card.id)
                && !status.detail.contains(&summary)
            {
                status.detail = format!("{}\nPlan correction: {summary}", status.detail);
            }
            status
        });
    }
    let conflict_files = load_conflict_files(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, "could not load conflict files for merge popovers");
        HashMap::new()
    });
    if !conflict_files.is_empty() {
        for card in tasks.iter_mut().chain(chores.iter_mut()) {
            if is_review_fix_review(card) {
                continue;
            }
            let current_head = heads.get(card.id.as_str()).map(String::as_str);
            let keeps_wording = ended_intent_under_revision(card, current_head).is_some();
            let Some(status) = card.merge_popover_status.as_mut() else {
                continue;
            };
            let Some(mut review) = status.repair_review.clone() else {
                continue;
            };
            if review.items.is_empty()
                && let Some(files) = conflict_files.get(card.id.as_str())
                && !files.is_empty()
            {
                let recovered_concern = review
                    .primary_concern
                    .as_deref()
                    .filter(|concern| *concern != boss_protocol::MISSING_REVIEW_DETAIL_CONCERN);
                let enriched = boss_protocol::MergeRepairReview::missing_detail_with_conflict_files_and_concern(
                    files,
                    recovered_concern,
                );
                if enriched.items.is_empty() {
                    continue;
                }
                if review.summary == boss_protocol::MISSING_REVIEW_DETAIL_SUMMARY {
                    review = enriched;
                } else {
                    review.items = enriched.items;
                }
                let review_fix = card
                    .merge_intent
                    .as_ref()
                    .and_then(|intent| intent.detail.as_deref())
                    .is_some_and(|detail| {
                        detail.starts_with(crate::merge_intent_continuation::REVIEW_FIX_REVIEW_PREFIX)
                    });
                if keeps_wording {
                    let payload = review_status_for_kind(card, review, review_fix).repair_review;
                    if let Some(status) = card.merge_popover_status.as_mut() {
                        status.repair_review = payload;
                    }
                    continue;
                }
                let unconfirmed = status.detail.starts_with(REPAIR_UNCONFIRMED);
                let mut enriched_status = review_status_for_kind(card, review, review_fix);
                if unconfirmed && !enriched_status.detail.starts_with(REPAIR_UNCONFIRMED) {
                    enriched_status.detail = format!("{REPAIR_UNCONFIRMED}\n{}", enriched_status.detail);
                }
                card.merge_popover_status = Some(enriched_status);
            }
        }
    }
}

/// Reuse the active-event index in one batch over the displayed cards. This
/// projection runs on the response copy, including incremental board reads,
/// so a resolved event cannot leave a cached card waiting for the reviewer.
fn attach_background_review(
    conn: &rusqlite::Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> HashMap<String, boss_protocol::GatekeeperTriggerKind> {
    let load = || -> anyhow::Result<HashMap<String, (boss_protocol::GatekeeperEventState, boss_protocol::GatekeeperTriggerKind)>> {
        if !crate::schema_init::table_exists(conn, "gatekeeper_events")? {
            return Ok(HashMap::new());
        }
        let ids: Vec<_> = tasks
            .iter()
            .chain(chores.iter())
            .filter(|card| !card.status.is_terminal())
            .map(|card| &card.id)
            .collect();
        let mut stmt = conn.prepare(
            "SELECT e.work_item_id, e.state, e.trigger_kind FROM json_each(?1) wanted
             JOIN gatekeeper_events e ON e.work_item_id = wanted.value
             WHERE e.state IN ('queued', 'evaluating')",
        )?;
        let rows = stmt.query_map([serde_json::to_string(&ids)?], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut states = HashMap::new();
        for row in rows {
            let (id, state, trigger) = row?;
            let trigger: boss_protocol::GatekeeperTriggerKind = trigger.parse().map_err(anyhow::Error::msg)?;
            // A blocking CI judgement must survive unrelated queued triage.
            if !states.get(&id).is_some_and(|(_, kind): &(_, boss_protocol::GatekeeperTriggerKind)| kind.is_ci_judgement()) {
                states.insert(id, (state.parse().map_err(anyhow::Error::msg)?, trigger));
            }
        }
        Ok(states)
    };
    let states = load().unwrap_or_else(|error| {
        tracing::warn!(?error, "could not load background review states for popovers");
        HashMap::new()
    });
    for card in tasks.iter_mut().chain(chores.iter_mut()) {
        card.background_review_state = states.get(&card.id).map(|(state, _)| *state);
    }
    states.into_iter().map(|(id, (_, trigger))| (id, trigger)).collect()
}

// Keep this head source identical to merge_blocking::load_signals:
// tasks.pr_head_sha, trimmed with blank values treated as absent.
fn load_current_heads(
    conn: &rusqlite::Connection,
    tasks: &[Task],
    chores: &[Task],
) -> anyhow::Result<HashMap<String, String>> {
    let ids: Vec<&str> = tasks
        .iter()
        .chain(chores)
        .filter(|t| {
            (t.pr_url.is_some() || t.revision_parent_pr_url.is_some())
                && !t.status.is_terminal()
                && t.merge_intent
                    .as_ref()
                    .is_some_and(|i| !i.is_active() || i.head_bounce.is_some())
        })
        .map(|t| t.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if !crate::schema_init::table_exists(conn, "tasks")?
        || !crate::schema_init::table_has_column(conn, "tasks", "pr_head_sha")?
    {
        return Ok(HashMap::new());
    }
    let mut statement = conn.prepare(
        "SELECT t.id, NULLIF(TRIM(t.pr_head_sha), '')
         FROM json_each(?1) wanted
         JOIN tasks t ON t.id = wanted.value",
    )?;
    let rows = statement.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut result = HashMap::new();
    for row in rows {
        let (id, head) = row?;
        if let Some(head) = head {
            result.insert(id, head);
        }
    }
    Ok(result)
}

/// One indexed batch read, bound to the exact intent and reviewed head.
fn load_reviews(
    conn: &rusqlite::Connection,
    tasks: &[Task],
    chores: &[Task],
) -> anyhow::Result<HashMap<String, boss_protocol::MergeRepairReview>> {
    let ids: Vec<serde_json::Value> = tasks
        .iter()
        .chain(chores)
        .filter_map(|t| t.merge_intent.as_ref())
        .filter(|i| {
            i.status == MERGE_INTENT_NEEDS_REVIEW
                || (i.is_active() && i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION))
        })
        .map(|i| serde_json::json!({"id": i.id, "head": i.decided_head_sha}))
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if !crate::schema_init::table_exists(conn, "merge_intent_review_attempts")?
        || !crate::schema_init::table_exists(conn, "merge_intents")?
    {
        return Ok(HashMap::new());
    }
    let mut statement = conn.prepare(
        "SELECT i.id, r.detail FROM json_each(?1) wanted
         JOIN merge_intents i ON i.id = json_extract(wanted.value, '$.id')
             AND i.decided_head_sha = json_extract(wanted.value, '$.head')
         JOIN merge_intent_review_attempts r ON r.intent_id = i.id AND r.head_sha = i.decided_head_sha
         WHERE (r.error_class IS NULL OR r.error_class = 'owner_judgement_required' OR r.error_class = ?2)",
    )?;
    let rows = statement.query_map(
        rusqlite::params![
            serde_json::to_string(&ids)?,
            crate::merge_intent_decision::REVIEW_FIX_OWNER_DECISION_ERROR_CLASS
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    )?;
    let mut result = HashMap::new();
    for row in rows {
        let (id, raw) = row?;
        if let Some(review) = raw
            .as_deref()
            .and_then(boss_protocol::MergeRepairReview::from_persisted)
        {
            result.insert(id, review);
        }
    }
    Ok(result)
}

/// Fallback conflicted-file lookup from `conflict_resolutions` when an older or
/// timed-out repair review row recorded no per-file breakdown of its own.
fn load_conflict_files(
    conn: &rusqlite::Connection,
    tasks: &[Task],
    chores: &[Task],
) -> anyhow::Result<HashMap<String, Vec<String>>> {
    let wanted: Vec<serde_json::Value> = tasks
        .iter()
        .chain(chores)
        .filter_map(|t| {
            let needs_enrichment = t
                .merge_popover_status
                .as_ref()
                .and_then(|s| s.repair_review.as_ref())
                .is_some_and(|r| r.items.is_empty());
            if !needs_enrichment || is_review_fix_review(t) {
                return None;
            }
            let intent = t.merge_intent.as_ref()?;
            (intent.status == MERGE_INTENT_NEEDS_REVIEW).then(|| {
                serde_json::json!({
                    "work_item_id": t.id,
                    "pr_url": intent.pr_url,
                    "head": intent.decided_head_sha,
                    "requested_at": intent.requested_at,
                })
            })
        })
        .collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    if !crate::schema_init::table_exists(conn, "conflict_resolutions")?
        || !crate::schema_init::table_has_column(conn, "conflict_resolutions", "conflict_diagnosis")?
    {
        return Ok(HashMap::new());
    }
    let mut statement = conn.prepare(
        "SELECT cr.work_item_id, cr.conflict_diagnosis
         FROM json_each(?1) wanted
         JOIN conflict_resolutions cr
           ON cr.work_item_id = json_extract(wanted.value, '$.work_item_id')
          AND cr.pr_url = json_extract(wanted.value, '$.pr_url')
         WHERE cr.conflict_diagnosis IS NOT NULL
           AND cr.event_source <> 'speculative_predicted'
           AND cr.status NOT IN ('pending', 'running', 'deferred', 'predicted', 'failed')
           AND (
               (json_extract(wanted.value, '$.head') IS NOT NULL
                AND cr.head_sha_after = json_extract(wanted.value, '$.head'))
               OR (json_extract(wanted.value, '$.head') IS NULL
                   AND CAST(cr.created_at AS INTEGER) >= CAST(json_extract(wanted.value, '$.requested_at') AS INTEGER))
           )
         ORDER BY (cr.head_sha_after = json_extract(wanted.value, '$.head')) DESC,
                  CAST(cr.created_at AS INTEGER) DESC, cr.rowid DESC",
    )?;
    let rows = statement.query_map([serde_json::to_string(&wanted)?], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (work_item_id, raw_json) = row?;
        if result.contains_key(&work_item_id) {
            continue;
        }
        let Ok(diagnosis) = serde_json::from_str::<boss_conflict_diagnosis::ConflictDiagnosis>(&raw_json) else {
            continue;
        };
        let mut files = Vec::new();
        for entry in diagnosis.files {
            let path = entry.path.trim();
            if !files.iter().any(|existing| existing == path) {
                files.push(path.to_owned());
            }
        }
        if !files.is_empty() {
            result.insert(work_item_id, files);
        }
    }
    Ok(result)
}

/// First line of every status where the automatic check of a fix could not
/// vouch for it. Written here so the headline is never the comparison's own
/// failure string.
const REPAIR_UNCONFIRMED: &str = "Boss could not confirm that the automatic fix kept the changes you approved.";

/// The comparison of the fix could not reach a verdict, or found a
/// difference. The primary message describes that state; the recorded
/// finding is carried whole in the collapsed review disclosure.
fn repair_review_status(task: &Task, raw: &str) -> MergePopoverStatus {
    let mut review = boss_protocol::MergeRepairReview::fallback(raw.trim());
    if !review.items.is_empty() {
        // The per-file items and the raw concern already carry the whole
        // finding. Normalize before restating the concern so the compact
        // review does not keep a duplicate of the raw reason in `detail`.
        review = review.normalized();
    }
    // The popover and full-details headline use the readable restatement.
    // Without per-file items the raw `detail` is the only full record of the
    // comparison failure, so it stays for the details window.
    review.primary_concern = Some(sanitize_cause(
        review.primary_concern.as_deref().unwrap_or(&review.summary),
    ));
    let detail =
        format!("{REPAIR_UNCONFIRMED}\nOpen the pull request to inspect the changes, then request the merge again.");
    let mut status = build(task, Presentation::ReviewNeeded, detail, "attention", ASK_AGAIN);
    status.repair_review = Some(review.normalized());
    status
}

fn review_status(task: &Task, review: boss_protocol::MergeRepairReview) -> MergePopoverStatus {
    review_status_for_kind(task, review, false)
}

fn review_status_for_kind(
    task: &Task,
    mut review: boss_protocol::MergeRepairReview,
    review_fix: bool,
) -> MergePopoverStatus {
    let lead = if review_fix {
        "The automatic review fix needs your review before merging."
    } else {
        REPAIR_UNCONFIRMED
    };
    // The persisted review keeps the comparison's own wording in
    // `repair_review.detail`. The popover restates it the same way the
    // unresolved-comparison path does, so the card never leads with a
    // raw failure string.
    let cause = sanitize_cause(review.primary_concern.as_deref().unwrap_or(&review.summary));
    review.primary_concern = Some(cause);
    let detail = format!("{lead}\nOpen the pull request to inspect the changes, then request the merge again.");
    let mut status = build(task, Presentation::ReviewNeeded, detail, "attention", ASK_AGAIN);
    status.repair_review = Some(review.normalized());
    status
}

/// Current work-item blockers, independent of the historical ended request.
pub(crate) fn ended_request_still_blocked(task: &Task) -> bool {
    task.status == boss_protocol::TaskStatus::Blocked
        || task.blocked_reason.is_some()
        || task.blocked_signals.iter().any(|signal| signal.cleared_at.is_none())
        || task.in_revision_blocked_only
}

#[cfg(test)]
pub(crate) fn resolve(task: &Task, review_hold: Option<&TaskRuntime>) -> MergePopoverStatus {
    resolve_with_head(task, review_hold, None)
}

#[cfg(test)]
fn resolve_with_head(task: &Task, review_hold: Option<&TaskRuntime>, current_head: Option<&str>) -> MergePopoverStatus {
    resolve_with_admission(task, review_hold, current_head, false)
}

#[cfg(test)]
fn resolve_with_admission(
    task: &Task,
    review_hold: Option<&TaskRuntime>,
    current_head: Option<&str>,
    admission_pending: bool,
) -> MergePopoverStatus {
    resolve_with_admission_and_note(task, review_hold, current_head, admission_pending, None)
}

#[cfg(test)]
fn resolve_with_admission_and_note(
    task: &Task,
    review_hold: Option<&TaskRuntime>,
    current_head: Option<&str>,
    admission_pending: bool,
    ended_note: Option<&boss_protocol::MergeRequestEnded>,
) -> MergePopoverStatus {
    resolve_with_reviewer_scope(
        task,
        review_hold,
        current_head,
        admission_pending,
        ended_note,
        true,
        None,
    )
}

fn resolve_with_reviewer_scope(
    task: &Task,
    review_hold: Option<&TaskRuntime>,
    current_head: Option<&str>,
    admission_pending: bool,
    ended_note: Option<&boss_protocol::MergeRequestEnded>,
    scoped_reviewer: bool,
    review_trigger: Option<boss_protocol::GatekeeperTriggerKind>,
) -> MergePopoverStatus {
    let status =
        |summary: Presentation, detail: &str, tone: &str, next: MergeStep| build(task, summary, detail, tone, next);
    // Held work and CI judgements own the next step. Follow-up triage
    // and other non-blocking events leave the underlying merge story intact.
    // The background reviewer's line replaces the held card's merge story, except
    // that a failed auto-merge disarm and an already-merged pull request outrank
    // it when a pull request exists: the owner must act on the former and the
    // latter is final. Without a pull request the reviewer line stands.
    let judging_failed_checks = scoped_reviewer
        && task.ci_required_state.as_deref() == Some("fail")
        && review_trigger.is_some_and(|trigger| trigger.is_ci_judgement());
    let reviewer_active = !task.status.is_terminal()
        && (judging_failed_checks
            || task.blocked_reason.as_deref() == Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
            || (!scoped_reviewer && task.background_review_state.is_some_and(|state| state.is_active())));
    let reviewer_line = || {
        status(
            Presentation::AwaitingBackgroundReview,
            if judging_failed_checks {
                "The background reviewer is deciding how to handle the failed checks. Nothing is needed from you."
            } else {
                "The background reviewer is evaluating. Boss will continue after the review."
            },
            "progress",
            MergeStep::Boss,
        )
    };
    if reviewer_active && task.pr_url.is_none() {
        return reviewer_line();
    }
    if task.pr_url.is_none() && task.revision_parent_pr_url.is_some() {
        return status(
            Presentation::ParentPullRequest,
            "This revision updates the parent pull request. Open the pull request for its current merge status.",
            "neutral",
            MergeStep::Nobody,
        );
    }
    if task.pr_url.is_none() {
        return status(
            Presentation::NoPullRequest,
            "A pull request is needed before merging.",
            "neutral",
            MergeStep::Nobody,
        );
    }
    let queue = task.merge_queue_state.as_deref();
    let conflict_detail = task
        .blocked_detail
        .as_deref()
        .filter(|_| task.blocked_reason.as_deref() == Some("merge_conflict"))
        .unwrap_or("");
    let queue_detail = task
        .merge_queue_detail
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    if queue_detail.as_ref().and_then(|d| d["disarm_error"].as_str()).is_some() {
        return status(
            Presentation::CouldNotPauseMerging,
            "Boss could not withdraw the merge from GitHub. Open the pull request to check whether it is still queued or set to merge automatically.",
            "attention",
            ON_PULL_REQUEST,
        );
    }
    if queue == Some("merged") || queue_detail.as_ref().and_then(|d| d["state"].as_str()) == Some("merged") {
        return status(
            Presentation::Merged,
            "The pull request has been merged.",
            "good",
            MergeStep::Nobody,
        );
    }
    let field = |name: &str| queue_detail.as_ref().and_then(|d| d[name].as_str());
    if field("source") == Some("conflict_resolution")
        && field("status_label") == Some("Merged on GitHub before auto-merge could be turned off")
    {
        return status(
            Presentation::MergedBeforePause,
            "The pull request merged before Boss could turn off automatic merging. No further merge action is needed.",
            "good",
            MergeStep::Nobody,
        );
    }
    if reviewer_active {
        return reviewer_line();
    }
    if field("rearm_error").is_some() {
        return status(
            Presentation::CouldNotResumeMerging,
            "Boss could not turn automatic merging back on after the earlier request stopped. Check the pull request, then request the merge again.",
            "attention",
            ASK_AGAIN,
        );
    }
    let blocking = task.merge_blocking_state.as_deref();
    let kind = blocking.map(|state| state.kind.as_str());
    let ended_intent = unsuppressed_ended_intent(task, current_head);
    if let Some(halted) =
        blocking.filter(|b| b.popover_title.as_deref() == Some(crate::merge_blocking::HALTED_CONFLICT_FIX_TITLE))
    {
        return status(
            Presentation::ConflictFixStopped,
            &with_action(&halted.tooltip, halted.next_step.as_deref().unwrap_or_default()),
            "attention",
            MergeStep::Human(MERGE_POPOVER_ACTION_OPEN_REVISION),
        );
    }
    if kind == Some("resolving_conflict") || queue == Some("resolving_conflicts") {
        let detail = match task
            .merge_revision_work
            .as_deref()
            .map(str::trim)
            .filter(|work| !work.is_empty())
        {
            Some(work) => format!("Boss is fixing the merge conflict ({work})."),
            None => "Boss is fixing the merge conflict.".to_owned(),
        };
        let mut s = status(Presentation::ResolvingConflicts, &detail, "progress", MergeStep::Boss);
        s.running_revision_id = blocking.and_then(|b| b.active_revision_id.clone());
        return s;
    }
    let revision_in_flight = revision_in_flight(task);
    let stopped_conflict = stopped_conflict(task);
    if let Some(intent) = ended_intent_under_revision(task, current_head) {
        return ended_intent_with_in_flight_revision(task, intent);
    }
    let rereview_pending = task.ai_reviewing
        || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"))
        || task.review_blocked_category.as_deref() == Some("review_readmission_pending");
    let awaiting_owner_intent = task
        .merge_intent
        .as_ref()
        .filter(|i| i.is_active() && i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION));
    // Only a pending review decision outranks the current pull request state.
    // Invalidated and lapsed requests are reported further down, once nothing
    // more specific applies.
    if !task.has_in_progress_revision
        && !stopped_conflict
        && !rereview_pending
        && let Some(intent) =
            awaiting_owner_intent.or_else(|| ended_intent.filter(|i| i.status == MERGE_INTENT_NEEDS_REVIEW))
    {
        if let Some(note) =
            ended_note.filter(|_| intent.status == MERGE_INTENT_NEEDS_REVIEW && task.status == TaskStatus::InReview)
        {
            let mut result = build(
                task,
                Presentation::RecordedRequestEnded,
                if note.reason == boss_protocol::MergeRequestEndReason::MissingMainSnapshot {
                    "Open the pull request to inspect the rebased changes, then request the merge again."
                } else {
                    "Open the pull request to inspect the automatic fix, then request the merge again."
                },
                "neutral",
                ASK_AGAIN,
            );
            result.request_merge = can_request_merge(task);
            result.summary = note
                .summary()
                .replacen("Merge request ended:", "Merge: request ended —", 1);
            result.ended_request = Some(note.clone());
            result.details.push(note.detail.clone());
            return result;
        }
        return resolve_ended_intent(task, intent, blocking.map(|b| b.status_line.as_str()), "attention");
    }
    if matches!(field("source"), Some("conflict_resolution" | "ci_merge_rebase"))
        && field("paused_label").is_some()
        && !task.has_in_progress_revision
        && ended_intent.is_none()
    {
        let is_conflict_pause = field("source") == Some("conflict_resolution");
        let detail = if !is_conflict_pause {
            "Boss updated the branch, but required checks still failed. Review the failing checks, then request the merge again.".to_owned()
        } else {
            "The automatic conflict fix stopped. Request merge to retry the conflict fix.".to_owned()
        };
        let mut s = status(Presentation::Paused, &detail, "attention", ASK_AGAIN);
        if is_conflict_pause {
            if let Some(label) = field("paused_label") {
                s.details.push(label.into());
            }
            if !conflict_detail.is_empty() {
                s.details.push(conflict_detail.into());
            }
        }
        if is_conflict_pause && s.action.as_deref() == Some(MERGE_POPOVER_ACTION_REQUEST_MERGE) {
            s.retry_conflict_fix = true;
        }
        return s;
    }
    // The poller retires conflict dequeues only after observing a repaired
    // head. Retained queue conflicts still apply even if main is mergeable.
    let clean = task.pr_mergeable_state.as_deref() == Some("mergeable");
    let blocking = blocking.filter(|state| !(clean && state.kind == "conflict"));
    let kind = blocking.map(|state| state.kind.as_str());
    let conflict_state = crate::merge_blocking::current_conflict_over_ended_intent(
        task,
        false,
        ended_intent,
        revision_in_flight,
        rereview_pending,
    );
    if conflict_state.is_some() || (!clean && matches!(kind, Some("conflict" | "queue_rejected_conflict"))) {
        if conflict_state == Some(crate::merge_blocking::ConflictResolutionState::Deferred)
            && kind != Some("queue_rejected_conflict")
        {
            return unrequested(
                task,
                Presentation::WaitingToResolveConflicts,
                "Request the merge when ready. Boss will then try to resolve the conflicts.",
                "neutral",
            );
        }
        if let Some(fix) = blocking.filter(|b| b.conflict_fix_failed) {
            // The failed conflict-fix attempt resumes or restarts when merge is
            // requested again.
            let mut s = status(
                Presentation::ConflictFixFailed,
                "The automatic conflict fix stopped. Request merge to retry the conflict fix.",
                "attention",
                ASK_AGAIN,
            );
            s.details.push(fix.tooltip.clone());
            if s.action.as_deref() == Some(MERGE_POPOVER_ACTION_REQUEST_MERGE) {
                s.retry_conflict_fix = true;
            }
            return s;
        }
        let mut result = status(
            Presentation::ConflictNeedsAttention,
            "The pull request conflicts with its base branch.\nRequest merge so Boss can resolve the conflict.",
            "attention",
            ASK_AGAIN,
        );
        if !conflict_detail.is_empty() {
            result.details.push(conflict_detail.into());
        }
        return result;
    }
    let held_for_review_fix = task
        .merge_intent
        .as_ref()
        .is_some_and(|i| i.is_active() && i.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
    if task.has_in_progress_revision {
        let summary = task.in_progress_revision_status.as_deref();
        let actor = summary.and_then(|s| s.next_actor.as_deref());
        let reason = summary.and_then(|s| s.dispatch_wait_reason.as_deref());
        let next = if reason == Some(DISPATCH_WAIT_REASON_DISPATCH_PAUSED) {
            MergeStep::Human(MERGE_POPOVER_ACTION_RESUME_DISPATCH)
        } else if actor == Some(NEXT_ACTOR_HUMAN) || (task.in_revision_blocked_only && actor.is_none()) {
            MergeStep::Human(MERGE_POPOVER_ACTION_OPEN_REVISION)
        } else if actor == Some(NEXT_ACTOR_EXTERNAL) {
            MergeStep::External(if reason.is_some() {
                "the revision's dispatch hold"
            } else if summary.is_some_and(|s| !s.blockers.is_empty()) {
                "the other change"
            } else {
                "an external dependency"
            })
        } else {
            MergeStep::Boss
        };
        let blocked_wait = summary.filter(|s| task.in_revision_blocked_only && !s.blockers.is_empty());
        let nothing_needed = reason != Some(DISPATCH_WAIT_REASON_DISPATCH_PAUSED)
            && blocked_wait.is_some_and(|s| s.next_step.as_deref() == Some(crate::wait_root::NOTHING_NEEDED_STEP));
        let detail = if task.in_revision_blocked_only {
            match summary.filter(|s| !s.blockers.is_empty()) {
                Some(s) => {
                    let mut parts = vec![s.summary.clone()];
                    // Shown as the popover's own next step when nothing is needed.
                    if !nothing_needed && let Some(step) = s.next_step.as_deref().filter(|s| !s.is_empty()) {
                        parts.push(step.to_owned());
                    }
                    if let Some(d) = s.detail.as_deref().filter(|d| !d.is_empty() && *d != s.summary) {
                        parts.push(d.to_owned());
                    }
                    parts.join("\n")
                }
                None if !matches!(next, MergeStep::Human(_)) => summary
                    .map(|s| s.summary.clone())
                    .unwrap_or_else(|| "The revision is waiting.".to_owned()),
                None => "Work on the requested changes is blocked. Open the blocked revision to inspect its status."
                    .to_owned(),
            }
        } else if held_for_review_fix {
            "Boss is addressing automatic review findings. Your merge request is held and will continue automatically if the fix is minor.".to_owned()
        } else {
            summary
                .map(|s| s.summary.as_str())
                .unwrap_or("Boss is updating the pull request.")
                .to_owned()
        };
        let mut popover = status(
            if nothing_needed {
                Presentation::WaitingOnAnotherChange
            } else if matches!(next, MergeStep::Human(_)) {
                Presentation::ChangesNeedAttention
            } else if task.in_revision_blocked_only {
                Presentation::WaitingForRevision
            } else if held_for_review_fix {
                Presentation::HeldForReviewFix
            } else {
                Presentation::UpdatingThePullRequest
            },
            &detail,
            if matches!(next, MergeStep::Human(_)) {
                "attention"
            } else {
                "progress"
            },
            next,
        );
        if let Some(wait) = blocked_wait {
            popover.blockers = wait.blockers.clone();
        }
        // A named wait already carries its explanation in the primary text;
        // otherwise the recorded prose is evidence.
        if task.in_revision_blocked_only
            && blocked_wait.is_none()
            && let Some(detail) = summary.and_then(|s| s.detail.as_ref())
        {
            popover.details.push(detail.clone());
        }
        return popover;
    }
    let requested = crate::merge_blocking::has_requested_merge(task);
    let repairing_checks = || {
        status(
            Presentation::RepairingChecks,
            "Boss is repairing the failing checks. Your merge request remains active and you do not need to do anything.",
            "progress",
            MergeStep::Boss,
        )
    };
    if crate::merge_blocking::engine_repairs_checks(task) {
        return repairing_checks();
    }
    if task.ci_required_state.as_deref() == Some("fail") {
        let auto_retry = task.ci_failure_classifications.iter().enumerate().any(|(index, c)| {
            c.is_auto_retry()
                && !task.ci_failure_classifications[..index]
                    .iter()
                    .any(|newer| newer.check_name == c.check_name)
        });
        if auto_retry {
            return status(
                Presentation::RetryingChecks,
                "Boss is retrying failed checks automatically.",
                "progress",
                MergeStep::Boss,
            );
        }
        if field("source") == Some("ci_repair") {
            return status(
                Presentation::RepairingChecks,
                "Boss is arranging an automatic repair for the failed checks. Your merge request remains active.",
                "progress",
                MergeStep::Boss,
            );
        }
        return status(
            Presentation::ChecksFailed,
            if requested {
                "Required checks failed. Open the pull request to inspect the failures. The merge request remains active."
            } else {
                "Required checks failed. Open the pull request to inspect the failures before requesting the merge again."
            },
            "attention",
            ON_PULL_REQUEST,
        );
    }
    if field("source") == Some("ci_repair") && field("paused_label").is_some() {
        return status(
            Presentation::RepairingChecks,
            "Boss is arranging an automatic repair for the failed checks. Your merge request remains active.",
            "progress",
            MergeStep::Boss,
        );
    }
    // An active request continues through current checks and review without
    // another click, so a same-head queue eviction does not ask for a manual
    // retry while checks are green or running. Without an active request,
    // keep the queue rejection visible even when PR-level checks are green.
    let blocking = blocking.filter(|b| {
        !(b.kind == "queue_rejected_ci"
            && requested
            && matches!(task.ci_required_state.as_deref(), Some("success" | "in_progress")))
    });
    if task.review_required_state.as_deref() == Some("changes_requested") {
        return status(
            Presentation::ChangesRequested,
            "A reviewer requested changes. Address the review comments before requesting the merge again.",
            "attention",
            ON_PULL_REQUEST,
        );
    }
    if matches!(
        task.review_blocked_category.as_deref(),
        Some("review_gave_up" | "review_unreviewed_after_reap")
    ) {
        return status(
            Presentation::AiReviewNeedsAttention,
            "AI review could not finish. Open the pull request and review the latest changes before requesting the merge again.",
            "attention",
            ASK_AGAIN,
        );
    }
    if (requested || ended_intent.is_some() || kind == Some("merge_paused"))
        && !task.ai_reviewing
        && matches!(
            task.ai_review_state.as_deref(),
            Some("review_queued" | "stale" | "not_reviewed") | None
        )
        && let Some(runtime) = review_hold
        && let Some(reason) = runtime.dispatch_wait_reason.as_deref()
        && !matches!(
            reason,
            "review_batch"
                | "review_complete"
                | "awaiting_merge"
                | "conflict_deferred"
                | "human_review"
                | "revision_pending"
                | "unclassified"
        )
        && let Some(hold) = runtime.dispatch_wait_label.as_deref().filter(|s| !s.trim().is_empty())
    {
        let (next, action, tone) = review_hold_next(reason);
        return status(
            Presentation::AiReviewHasNotStarted,
            &format!("AI review is waiting: {hold}. {action}"),
            tone,
            next,
        );
    }
    // A queue rejection says more than the ended request, unless it is what
    // automatic repair paused on.
    let queue_rejection = matches!(
        kind,
        Some("queue_rejected" | "queue_rejected_ci" | "queue_rejected_conflict")
    ) && !(matches!(field("source"), Some("conflict_resolution" | "ci_merge_rebase"))
        && field("paused_label").is_some());
    if !revision_in_flight
        && let Some(intent) = ended_intent.filter(|i| {
            i.status == MERGE_INTENT_NEEDS_REVIEW || (i.reason.is_some() && !rereview_pending && !queue_rejection)
        })
    {
        return resolve_ended_intent(task, intent, blocking.map(|b| b.status_line.as_str()), "attention");
    }
    if let Some((summary, detail, next)) = task.merge_intent.as_ref().and_then(delta_review_failure_popover) {
        return status(summary, detail, "attention", next);
    }

    if let Some(blocking) = blocking.filter(|b| {
        b.kind == "merge_blocked"
            && matches!(
                b.popover_title.as_deref(),
                Some("Merge: held for review fix" | "Merge: needs attention")
            )
    }) && task.merge_intent.as_ref().is_some_and(|intent| {
        intent.is_active()
            && matches!(
                intent.reason.as_deref(),
                Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX | MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            )
    }) {
        let boss = blocking.next_actor.as_deref() == Some(NEXT_ACTOR_BOSS);
        return status(
            if blocking.popover_title.as_deref() == Some("Merge: held for review fix") {
                Presentation::HeldForReviewFix
            } else {
                Presentation::ReviewFixNeedsAttention
            },
            &with_action(&blocking.status_line, blocking.next_step.as_deref().unwrap_or_default()),
            if boss { "progress" } else { "attention" },
            if boss { MergeStep::Boss } else { ON_PULL_REQUEST },
        );
    }
    match task.ai_review_state.as_deref() {
        Some("reviewing" | "review_queued") if requested || ended_intent.is_some() || kind == Some("merge_paused") => {
            return status(
                Presentation::WaitingForAiReview,
                if task.ai_review_state.as_deref() == Some("review_queued") {
                    "AI review is waiting to start."
                } else {
                    "Boss is reviewing the latest changes."
                },
                "progress",
                MergeStep::Boss,
            );
        }
        Some("reviewed_with_findings") => {
            return status(
                Presentation::ReviewFindingsNeedAttention,
                "The AI review found issues. Open the review findings and address them before requesting the merge again.",
                "attention",
                MergeStep::Human(MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS),
            );
        }
        _ => {}
    }
    if task
        .merge_intent
        .as_ref()
        .is_some_and(|i| i.is_active() && i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW))
    {
        return status(
            Presentation::ReviewingAutomaticFix,
            "Boss is running an automatic AI review on the automatic fix before continuing the merge. You do not need to do anything yet.",
            "progress",
            MergeStep::Boss,
        );
    }
    if let Some(blocking) = blocking {
        if blocking.next_actor.as_deref() == Some("boss") {
            if blocking.popover_title.is_some()
                && task
                    .merge_intent
                    .as_ref()
                    .is_some_and(|intent| intent.reason.as_deref() == Some("waiting_for_main_snapshot"))
            {
                return status(
                    Presentation::CheckingRebase,
                    &with_action(&blocking.status_line, blocking.next_step.as_deref().unwrap_or("")),
                    "progress",
                    MergeStep::Boss,
                );
            }
            return status(
                Presentation::WaitingForBoss,
                "Boss is working on the requirements for merging.",
                "progress",
                MergeStep::Boss,
            );
        }
        if blocking.kind == "merge_blocked" {
            if let Some(intent) = ended_intent.filter(|i| i.reason.is_some() || i.detail.is_some()) {
                return resolve_ended_intent(task, intent, Some(&blocking.status_line), "attention");
            }
            if blocking.popover_title.as_deref() == Some("Merge blocked: review needed")
                || blocking.status_line.starts_with("Review before merging")
            {
                return resolve_needs_review_detail(task, &blocking.status_line);
            }
        }
        if let Some(gate) = blocking.status_line.strip_prefix("Merge blocked: ") {
            if gate == "review needed" {
                return status(
                    Presentation::ReviewNeeded,
                    "Boss fixed the merge conflict. Start AI review of the latest changes before merging.",
                    "attention",
                    MergeStep::Human(MERGE_POPOVER_ACTION_START_REVIEW),
                );
            }
            return status(
                Presentation::NeedsAttention,
                "Boss fixed the merge conflict, but the pull request is not ready to merge.\nCheck the pull request, then request the merge again.",
                "attention",
                ASK_AGAIN,
            );
        }
        // The gate reads the pull request's current commit, which is not on
        // the card. A stopped request it still reports as blocking is
        // explained, whatever the review state alone suggests.
        if blocking.kind == "merge_blocked"
            && let Some(intent) = task
                .merge_intent
                .as_ref()
                .filter(|i| !i.is_active() && (i.reason.is_some() || i.detail.is_some()))
        {
            return resolve_ended_intent(task, intent, Some(&blocking.status_line), "attention");
        }
        if sanitize_cause(&blocking.status_line).is_empty() {
            // The gate's label with no cause behind it.
            return resolve_needs_review_detail(task, &blocking.status_line);
        }
        if blocking.kind == "queue_rejected" {
            let instruction = blocking
                .next_step
                .as_deref()
                .unwrap_or("Open the pull request to inspect the queue rejection, then request the merge again.");
            return status(
                Presentation::QueueRejected,
                &format!(
                    "{}\n{}",
                    blocking.status_line,
                    capitalize_first(instruction.trim_start_matches("Your action: "))
                ),
                "attention",
                ON_PULL_REQUEST,
            );
        }
        let explanation = match blocking.kind.as_str() {
            "queue_rejected_ci" => {
                "Merge queue rejected due to failing checks. Open the pull request to inspect the failing checks, then request the merge again."
            }
            "queue_rejected_conflict" => {
                "The merge queue reported a conflict. Request merge so Boss can resolve the conflict."
            }
            _ => {
                "The pull request is not ready to merge. Open the pull request to inspect its requirements, then request the merge again."
            }
        };
        let mut result = status(
            Presentation::NeedsAttention,
            explanation,
            "attention",
            if held_for_review_fix {
                ON_PULL_REQUEST
            } else {
                ASK_AGAIN
            },
        );
        result.details.push(blocking.status_line.clone());
        return result;
    }
    if let Some(intent) = ended_intent {
        return resolve_ended_intent(task, intent, None, "neutral");
    }
    let continued_review_fix_detail = task
        .merge_intent
        .as_ref()
        .filter(|i| i.is_active())
        .and_then(|i| i.detail.as_deref())
        .filter(|d| d.starts_with(MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX));
    if queue == Some("queued") {
        let requeue_label = queue_detail
            .as_ref()
            .filter(|detail| detail.get("queue_requeue").is_some())
            .and_then(|_| field("status_label"))
            .filter(|label| !label.is_empty());
        let detail = requeue_label.unwrap_or("The pull request has been added to the merge queue.");
        let summary = if requeue_label.is_some() {
            Presentation::RequeuedAfterFailure
        } else {
            Presentation::InQueue
        };
        let mut result = status(summary, detail, "progress", MergeStep::External("the merge queue"));
        if let Some(continued) = continued_review_fix_detail {
            result.details.push(continued.into());
        }
        return result;
    }
    if task.review_required_state.as_deref() == Some("required") {
        return status(
            Presentation::ApprovalRequired,
            &approval_required_detail(task, requested, false),
            "attention",
            ON_PULL_REQUEST,
        );
    }
    if requested {
        if let Some(detail) = task
            .merge_intent
            .as_ref()
            .filter(|i| i.is_active() && i.retry_at.is_some())
            .and_then(|i| i.detail.as_deref())
        {
            let summary = if detail.starts_with("GitHub rate limit;") {
                Presentation::GithubRateLimit
            } else {
                Presentation::GithubUnavailable
            };
            return status(summary, detail, "progress", MergeStep::Boss);
        }
        let freshness_detail = task
            .merge_intent
            .as_ref()
            .filter(|i| i.is_active())
            .and_then(|i| i.detail.as_deref());
        if let Some(updating) =
            freshness_detail.filter(|d| d.starts_with(crate::merge_freshness::MERGE_FRESHNESS_UPDATING_PREFIX))
        {
            return status(
                Presentation::UpdatingThePullRequest,
                updating,
                "progress",
                MergeStep::Boss,
            );
        }
        let updated_detail =
            freshness_detail.filter(|d| d.starts_with(crate::merge_freshness::MERGE_FRESHNESS_UPDATED_PREFIX));
        if let Some(continued) = continued_review_fix_detail {
            let mut result = status(
                Presentation::Continued,
                "The automatic review fix was minor. Your merge request remains active.",
                "progress",
                MergeStep::Boss,
            );
            result.details.push(continued.into());
            return result;
        }
        return match task.ai_review_state.as_deref() {
            Some("stale" | "not_reviewed") if admission_pending => status(
                Presentation::WaitingForAiReview,
                "Boss is scheduling AI review of the latest changes. Your merge request remains active.",
                "progress",
                MergeStep::Boss,
            ),
            Some("stale" | "not_reviewed") => status(
                Presentation::AiReviewHasNotStarted,
                "The latest changes need an AI review, but none is pending. Start AI review to continue the merge request.",
                "attention",
                MergeStep::Human(MERGE_POPOVER_ACTION_START_REVIEW),
            ),
            _ if task.ci_required_state.as_deref() == Some("in_progress") => status(
                Presentation::WaitingForChecks,
                if let Some(updated) = updated_detail {
                    updated
                } else if held_for_review_fix {
                    "Required checks are running after the review fix. Your merge request is held and will continue automatically if the fix is minor."
                } else {
                    "Required checks are running. The merge will continue when its requirements are met."
                },
                "progress",
                MergeStep::External("required checks"),
            ),
            _ if held_for_review_fix => status(
                Presentation::HeldForReviewFix,
                "Boss is checking whether the review fix is minor before continuing your merge request. Your merge request remains active.",
                "progress",
                MergeStep::Boss,
            ),
            _ => status(
                Presentation::Requested,
                "Boss is checking that the pull request is ready to merge. Your merge request remains active.",
                "progress",
                MergeStep::Boss,
            ),
        };
    }
    if task.pr_mergeable_state.as_deref() == Some("mergeable") {
        return unrequested(
            task,
            Presentation::NoConflicts,
            "Request the merge when you are ready.",
            "good",
        );
    }
    unrequested(
        task,
        Presentation::NotRequested,
        "Request the merge when you are ready.",
        "neutral",
    )
}

fn unsuppressed_ended_intent<'a>(task: &'a Task, current_head: Option<&str>) -> Option<&'a MergeIntent> {
    task.merge_intent
        .as_ref()
        .filter(|i| !i.is_active() && !crate::merge_blocking::ended_intent_suppressed(task, i, current_head))
}

fn revision_in_flight(task: &Task) -> bool {
    task.merge_revision_work.is_some() || (task.has_in_progress_revision && !task.in_revision_blocked_only)
}

/// A conflict whose automatic fix stopped and now waits on a person.
fn stopped_conflict(task: &Task) -> bool {
    task.merge_blocking_state.as_deref().is_some_and(|blocking| {
        matches!(blocking.kind.as_str(), "conflict" | "queue_rejected_conflict")
            && blocking.next_actor.as_deref() == Some("human")
    }) && (task.pr_mergeable_state.as_deref() == Some("conflicting")
        || task.blocked_reason.as_deref() == Some("merge_conflict"))
}

/// The ended request whose status describes a running revision. That wording
/// is final: a persisted review may refresh only its review payload.
fn ended_intent_under_revision<'a>(task: &'a Task, current_head: Option<&str>) -> Option<&'a MergeIntent> {
    unsuppressed_ended_intent(task, current_head).filter(|_| revision_in_flight(task) && !stopped_conflict(task))
}

fn ended_intent_with_in_flight_revision(task: &Task, intent: &MergeIntent) -> MergePopoverStatus {
    let ended = resolve_ended_intent(task, intent, None, "attention");
    let cause = ended.detail.lines().next().unwrap_or("The merge request ended.");
    let work = task.merge_revision_work.as_deref().unwrap_or("A revision is running");
    // A queue rejection can be repaired by the running revision. Other recorded
    // reasons (for example parking) still require the person's next step.
    let (action, next, tone) = if matches!(
        intent.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    ) {
        (
            "Wait for the updated pull request and its review, then request the merge again.",
            MergeStep::Boss,
            "progress",
        )
    } else {
        let action = ended
            .detail
            .split_once('\n')
            .map(|(_, action)| action)
            .unwrap_or("Check the pull request, then request the merge again.");
        (action, ASK_AGAIN, "attention")
    };
    let mut result = build(
        task,
        Presentation::RequestEnded,
        format!("{cause}\n{work}. {action}"),
        tone,
        next,
    );
    result.details = ended.details;
    result.repair_review = ended.repair_review;
    result
}
/// Required checks fail on the pull request and Boss will not start another
/// automatic repair.
const CI_REPAIRS_SPENT: &str = "Automatic CI repairs reached their limit and required checks still fail.\nFix the failing checks, then request the merge again.";
/// The merge queue dropped the pull request on failed checks and Boss will
/// not start another automatic repair.
const QUEUE_CI_REPAIRS_SPENT: &str = "The automatic CI-fix limit was reached, so the failed merge will not be retried automatically.\nFix the failing checks, then request the merge again.";

pub(crate) fn resolve_ended_intent(
    task: &Task,
    intent: &MergeIntent,
    fallback_cause: Option<&str>,
    default_tone: &str,
) -> MergePopoverStatus {
    let status =
        |summary: Presentation, detail: String, tone: &str, next: MergeStep| build(task, summary, detail, tone, next);
    let raw = intent.detail.as_deref().or(fallback_cause).unwrap_or("").trim();
    // Automatic CI repairs ran out. The recorded reason decides this (as does
    // the sentence on a row written before the reason existed), so the
    // status does not hang on how the stored sentence is worded.
    if intent.is_branch_ci_budget_exhausted() {
        return status(
            Presentation::Paused,
            CI_REPAIRS_SPENT.into(),
            "attention",
            ON_PULL_REQUEST,
        );
    }
    if intent.is_queue_ci_budget_exhausted() {
        return status(
            Presentation::Paused,
            QUEUE_CI_REPAIRS_SPENT.into(),
            "attention",
            ON_PULL_REQUEST,
        );
    }
    match intent.reason.as_deref() {
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION) => {
            if let Some(bounce) = intent
                .head_bounce
                .as_ref()
                .filter(|bounce| Some(bounce.current_head.as_str()) == intent.decided_head_sha.as_deref())
            {
                return status(
                    Presentation::ReviewNeeded,
                    intent.detail.clone().unwrap_or_else(|| {
                        format!(
                            "{}\nDecide whether these changes should be included, then request the merge again.",
                            bounce.explanation()
                        )
                    }),
                    "attention",
                    ASK_AGAIN,
                );
            }

            let cause = if raw.contains("automatic fixes account for") {
                "The pull request changed beyond what automatic fixes account for."
            } else {
                "The pull request changed without an automatic fix."
            };
            return status(
                Presentation::ReviewNeeded,
                format!(
                    "{cause}\nReview the current pull request and decide whether its changes should be included, then request the merge again."
                ),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_REMERGE_LIMIT) => {
            return status(
                Presentation::Paused,
                "Boss retried the merge automatically several times, but it did not complete.\nOpen the pull request to see what prevented merging, then request the merge again."
                    .into(),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_ATTEMPT_ENDED) => {
            let cause = if raw.contains("no queue submission remains") {
                "The repair preserves the approved changes, but no merge queue submission remains."
            } else {
                "The previous merge attempt did not complete, and the pull request has not changed."
            };
            return status(
                Presentation::RequestEnded,
                format!("{cause}\nCheck the pull request, then request the merge again when ready."),
                default_tone,
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED) => {
            let cause = if raw.contains("GitHub rate limit") {
                "GitHub rate limit"
            } else {
                "GitHub temporarily unavailable"
            };
            return status(
                Presentation::RetryLimitReached,
                format!("{cause} after six attempts. Merge again to retry."),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_REMERGE_REFUSED) => {
            if let Some(known) = raw
                .strip_prefix("Merge paused:")
                .and_then(|rest| recorded_pause_status(task, rest))
            {
                return known;
            }
            return status(
                Presentation::Paused,
                "GitHub refused the automatic merge request.\nOpen the pull request on GitHub to check why it could not merge, then request the merge again."
                    .into(),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_REMERGE_UNANSWERED) => {
            return status(
                Presentation::Paused,
                "GitHub did not answer repeated automatic merge requests.\nCheck the pull request on GitHub, then request the merge again when ready."
                    .into(),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE) => {
            return status(
                Presentation::RemovedFromQueue,
                "The pull request was removed from the merge queue.\nCheck why it was removed from the merge queue, then request the merge again."
                    .into(),
                "attention",
                ASK_AGAIN,
            );
        }
        Some(MERGE_INTENT_REASON_PARKED) => {
            // Un-parking a row its project parked is refused, so that row is
            // sent to the project; a row no longer parked only needs the request.
            let (step, next) = if !task.is_parked() {
                ("Request the merge again when ready.", ASK_AGAIN)
            } else if task
                .parked_via
                .as_deref()
                .is_some_and(|via| via.starts_with("project:"))
            {
                (
                    "Unpark its project, then request the merge again when ready.",
                    MergeStep::Human(MERGE_POPOVER_ACTION_UNPARK_PROJECT),
                )
            } else {
                (
                    "Unpark this item, then request the merge again when ready.",
                    MergeStep::Human(MERGE_POPOVER_ACTION_UNPARK),
                )
            };
            return status(
                Presentation::RequestEnded,
                format!("The merge request ended because this item was parked.\n{step}"),
                "neutral",
                next,
            );
        }
        Some(MERGE_INTENT_REASON_CHANGES_REQUESTED) => {
            return status(
                Presentation::ChangesRequested,
                "A reviewer requested changes after the merge was requested.\nAddress the requested changes, then request the merge again."
                    .into(),
                "attention",
                ON_PULL_REQUEST,
            );
        }
        Some(MERGE_INTENT_REASON_BLOCKED) => {
            if !ended_request_still_blocked(task) {
                let mut resolved = status(
                    Presentation::RequestAgain,
                    "The merge request ended because this item became blocked.\nThe blocker has since been resolved. Request the merge again when ready.".into(),
                    "pending",
                    ASK_AGAIN,
                );
                resolved.request_merge = true;
                return resolved;
            }
            let mut result = status(
                Presentation::RequestEnded,
                if task.blocked_detail.as_deref().is_some_and(|detail| !detail.trim().is_empty()) {
                    "The merge request ended because this item became blocked. Resolve the item's blocker (see Details), then request the merge again."
                } else {
                    "The merge request ended because this item became blocked. Resolve the item's blocker, then request the merge again."
                }.into(),
                "attention",
                ON_PULL_REQUEST,
            );
            if let Some(detail) = &task.blocked_detail {
                result.details.push(detail.clone());
            }
            return result;
        }
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION) => {
            let mut result = status(
                Presentation::RequestEnded,
                "The merge request ended because a revision ran after the merge was requested.\nReview the updated pull request, then request the merge again.".into(),
                "attention",
                ASK_AGAIN,
            );
            if !raw.is_empty() {
                result.details.push(raw.into());
            }
            return result;
        }
        _ => {}
    }

    if intent.status == MERGE_INTENT_NEEDS_REVIEW
        || (intent.is_active() && intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION))
    {
        return resolve_needs_review_detail(task, raw);
    }

    // Unknown or historical prose is evidence, never the primary message.
    let mut result = status(
        Presentation::RequestEnded,
        "The previous merge request is no longer active. Open the pull request, then request the merge again when ready.".into(),
        default_tone,
        ASK_AGAIN,
    );
    if !raw.is_empty() {
        result.details.push(raw.into());
    }
    result
}

/// Pause causes Boss records itself that need nothing beyond fixed wording:
/// the recorded phrase (lowercase), the card text and the person's step.
const RECORDED_PAUSES: &[(&str, &str, MergeStep)] = &[
    (
        "left in review by the repo owner",
        "The repo owner chose to leave this pull request in review.\nRequest the merge again when ready.",
        ASK_AGAIN,
    ),
    (
        "pending checks after they passed",
        "GitHub still reports pending checks after they passed.\nCheck the pull request on GitHub, then request the merge again.",
        ON_PULL_REQUEST,
    ),
    (
        "kept refusing this merge",
        "GitHub kept refusing this merge.\nCheck the pull request on GitHub, then request the merge again.",
        ON_PULL_REQUEST,
    ),
    (
        "this pr is closed",
        "This pull request is closed and cannot be merged.\nReopen it on GitHub, then request the merge again.",
        ON_PULL_REQUEST,
    ),
    (
        "did not allow this pr to merge",
        "GitHub did not allow this pull request to merge.\nCheck your GitHub sign-in and repository permissions, then request the merge again.",
        ASK_AGAIN,
    ),
    (
        "branch rules are blocking",
        "GitHub’s branch rules are blocking this pull request.\nCheck its merge requirements on GitHub, then request the merge again.",
        ON_PULL_REQUEST,
    ),
    (
        "cannot be squash merged",
        "This pull request cannot be squash merged.\nEnable squash merging in the repository settings, then request the merge again.",
        ON_PULL_REQUEST,
    ),
];

/// The dedicated status for a `Merge paused:` cause Boss records itself, or
/// `None` for prose it does not recognise.
fn recorded_pause_status(task: &Task, rest: &str) -> Option<MergePopoverStatus> {
    let status_for =
        |summary: Presentation, detail: String, next: MergeStep| build(task, summary, detail, "attention", next);
    let status = |summary: Presentation, detail: String| status_for(summary, detail, ASK_AGAIN);
    let lower = rest.to_ascii_lowercase();
    if lower.contains("approving review") {
        return Some(status_for(
            Presentation::ApprovalRequired,
            approval_required_detail(task, false, true),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("requested review changes") {
        return Some(status_for(
            Presentation::ChangesRequested,
            "A reviewer requested changes.\nAddress the review comments, then request the merge again.".into(),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("the pr changed") || lower.contains("changed since the merge was requested") {
        return Some(status(
            Presentation::ReviewNeeded,
            "The pull request changed after the merge was requested.\nReview the current pull request and decide whether its changes should be included, then request the merge again."
                .into(),
        ));
    }
    if lower.contains("has not finished checking mergeability") {
        return Some(status(
            Presentation::Paused,
            "GitHub has not finished checking whether the pull request can merge.\nWait a moment or check the pull request on GitHub, then request the merge again."
                .into(),
        ));
    }
    if lower.contains("ci-fix budget is spent") || lower.contains("reached their attempt limit") {
        return Some(status_for(
            Presentation::Paused,
            CI_REPAIRS_SPENT.into(),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("automatic ci repairs were stopped") {
        return Some(status_for(
            Presentation::Paused,
            "Automatic CI repairs were stopped for this pull request.\nFix the failing checks, then request the merge again."
                .into(),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("automatic pr repairs are disabled") {
        return Some(status_for(
            Presentation::Paused,
            "Automatic pull request repairs are disabled.\nFix the pull request, then request the merge again.".into(),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("needs an update from its base branch") {
        return Some(status_for(
            Presentation::Paused,
            "This pull request needs an update from its base branch.\nUpdate the branch, then request the merge again."
                .into(),
            ON_PULL_REQUEST,
        ));
    }
    if lower.contains("mark the pr ready for review") {
        return Some(status_for(
            Presentation::Paused,
            "This pull request is still a draft.\nMark it ready for review, then request the merge again.".into(),
            ON_PULL_REQUEST,
        ));
    }
    RECORDED_PAUSES
        .iter()
        .find(|(cause, ..)| lower.contains(cause))
        .map(|(_, detail, next)| status_for(Presentation::Paused, (*detail).into(), *next))
}

fn resolve_needs_review_detail(task: &Task, raw: &str) -> MergePopoverStatus {
    // Every outcome here waits on the person. Unless a case says the first
    // step is on the pull request, the step is requesting the merge again.
    let status_for =
        |summary: Presentation, detail: String, next: MergeStep| build(task, summary, detail, "attention", next);
    let status = |summary: Presentation, detail: String| status_for(summary, detail, ASK_AGAIN);
    let mut text = raw.trim();
    let normalized_older_head;
    if text.starts_with("For older head ")
        && let Some((_, rest)) = text.split_once(':')
    {
        text = rest.trim();
    } else if let Some(rest) = text.strip_prefix("Review before merging again (older head ")
        && let Some((_, detail)) = rest.split_once("):")
    {
        normalized_older_head = format!("Review before merging again: {}", detail.trim());
        text = &normalized_older_head;
    } else if let Some(rest) = text.strip_prefix("Review before merging (older head ")
        && let Some((_, detail)) = rest.split_once("):")
    {
        normalized_older_head = format!("Review before merging: {}", detail.trim());
        text = &normalized_older_head;
    }
    if let Some(rest) = text.strip_prefix("Merge cancelled:") {
        let cause = sanitize_cause(rest);
        let detail = if cause
            .to_ascii_lowercase()
            .contains("conflict resolution was stopped manually")
        {
            "Conflict resolution was stopped manually. Request merge to retry the conflict fix."
        } else {
            "The merge request was cancelled. Open the pull request, then request the merge again."
        };
        let mut result = status(Presentation::Paused, detail.into());
        result.details.push(cause);
        return result;
    }
    if let Some(rest) = text.strip_prefix("Merge paused:") {
        if let Some(result) = recorded_pause_status(task, rest) {
            return result;
        }
        let mut result = status(
            Presentation::Paused,
            "The merge request is paused. Open the pull request, then request the merge again.".into(),
        );
        result.details.push(sanitize_cause(rest));
        return result;
    }
    if let Some(rest) = labelled(text, "Review before merging again") {
        let lower = rest.to_ascii_lowercase();
        if lower.contains("left the queue on failed checks") {
            return status(
                Presentation::Paused,
                "The pull request left the merge queue after checks failed and no automatic fix started.\nCheck the failing checks, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("could not be confirmed unchanged") {
            return status(
                Presentation::ReviewNeeded,
                "The previous merge ended and the pull request could not be confirmed unchanged.\nReview the pull request, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("automatic pr maintenance is off") {
            return status(
                Presentation::Paused,
                "Automatic pull request maintenance is off, so the failed merge will not be retried.\nCheck the failing checks, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("ci-fix budget is spent") {
            return status_for(Presentation::Paused, QUEUE_CI_REPAIRS_SPENT.into(), ON_PULL_REQUEST);
        }
        if lower.contains("already had a ci fix") {
            return status(
                Presentation::Paused,
                "This pull request already had an automatic CI fix after a merge-queue failure.\nCheck the pull request, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("automatic ci fixes are suppressed") {
            return status(
                Presentation::Paused,
                "Automatic CI fixes are paused for this pull request.\nCheck the failing checks, then request the merge again when ready."
                    .into(),
            );
        }
        let mut review = boss_protocol::MergeRepairReview::fallback(or_unreviewed(sanitize_cause(rest)));
        if review.summary != boss_protocol::MISSING_REVIEW_DETAIL_SUMMARY {
            review.summary = boss_protocol::GENERIC_LATEST_REVIEW_SUMMARY.into();
        }
        return review_status(task, review);
    }
    if let Some(rest) = text.strip_prefix(crate::merge_intent_continuation::REVIEW_FIX_REVIEW_PREFIX) {
        let mut fallback = boss_protocol::MergeRepairReview::fallback(rest.trim());
        fallback.summary = "The review fix needs your review before merging.".into();
        return review_status_for_kind(task, fallback, true);
    }
    if let Some(rest) = labelled(text, "Review before merging") {
        if rest.trim_start().starts_with("Can't verify rebase equivalence.") {
            return status_for(
                Presentation::CannotVerifyRebaseEquivalence,
                "Boss could not verify that the rebase preserves the approved change. The merge request is held. Inspect the approved and current pull request changes, then confirm or decline the merge decision in Boss.".into(),
                ON_PULL_REQUEST,
            );
        }
        let lower = rest.to_ascii_lowercase();
        if lower.contains("significance review of the review fix did not finish") {
            return status(
                Presentation::ReviewNeeded,
                "Automatic significance review of the review fix did not finish, so the updated pull request has not been verified as minor.\nCompare the updated commits with the approved changes, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("significance review of the review fix failed three times") {
            return status(
                Presentation::ReviewNeeded,
                "Automatic significance review of the review fix failed after three attempts, so the updated pull request has not been verified as minor.\nCompare the updated commits with the approved changes, then request the merge again."
                    .into(),
            );
        }
        if lower.contains("repair review did not finish") {
            let concern = "Automatic review of the repair did not finish, so the conflict fix has not been verified.";
            return review_status(
                task,
                boss_protocol::MergeRepairReview {
                    summary: "Automatic review of the repair did not finish.".into(),
                    primary_concern: Some(concern.into()),
                    items: Vec::new(),
                    detail: format!(
                        "{concern} Compare the conflict-fix commits with the approved behavior, then accept the fix and request the merge or request a revision."
                    ),
                },
            );
        }
        if lower.contains("repair review failed three times") {
            let concern = "Automatic review of the repair failed after three attempts, so the conflict fix has not been verified.";
            return review_status(
                task,
                boss_protocol::MergeRepairReview {
                    summary: "Automatic review of the repair failed after three attempts.".into(),
                    primary_concern: Some(concern.into()),
                    items: Vec::new(),
                    detail: format!(
                        "{concern} Compare the conflict-fix commits with the approved behavior, then accept the fix and request the merge or request a revision."
                    ),
                },
            );
        }
        return repair_review_status(task, rest);
    }
    let mut review = boss_protocol::MergeRepairReview::fallback(or_unreviewed(sanitize_cause(text)));
    if review.summary != boss_protocol::MISSING_REVIEW_DETAIL_SUMMARY {
        review.summary = boss_protocol::GENERIC_LATEST_REVIEW_SUMMARY.into();
    }
    review_status(task, review)
}

/// The cause that follows a gate label such as `Review before merging`,
/// whether the label ends at its colon or carries the note the merge gate
/// adds for a decision made on an earlier commit
/// (`Review before merging (older head …, current head …): cause`).
fn labelled<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(label)?;
    if rest.trim().is_empty() {
        // The gate's label on its own: it recorded no cause.
        return Some("");
    }
    if let Some(cause) = rest.strip_prefix(':') {
        return Some(cause);
    }
    let (_, cause) = rest.trim_start().strip_prefix("(older head ")?.split_once("):")?;
    Some(cause)
}

/// What is said when the gate asks for a review and recorded no cause.
const UNREVIEWED: &str = "The latest changes need review.";

fn or_unreviewed(cause: String) -> String {
    if cause.is_empty() { UNREVIEWED.to_owned() } else { cause }
}

/// What a person reads when the comparison of an automatic fix could not be
/// completed. The comparison's failure strings are written for logs, so the
/// ones it is known to produce are restated. Each is matched where the cause
/// opens: a finding that only mentions one is already written for a reader
/// and is returned as `None`, to be shown as it stands.
fn plain_repair_cause(cause: &str) -> Option<String> {
    // ASCII lowercasing keeps byte offsets, so a marker that opens `lower`
    // is followed by the same text in `cause`.
    let lower = cause.to_ascii_lowercase();
    let named = |marker: &str| {
        lower
            .starts_with(marker)
            .then(|| cause[marker.len()..].lines().next().unwrap_or_default())
            .map(|path| path.trim().trim_end_matches('.').trim_matches('`'))
            .filter(|path| !path.is_empty())
    };
    if let Some(path) = named("no complete text patch for ") {
        return Some(format!(
            "GitHub did not provide the full change to {path}, so Boss could not compare it."
        ));
    }
    if let Some(path) = named("file mode changed without complete mode evidence for ") {
        return Some(format!(
            "The file permissions of {path} changed, and GitHub did not provide enough detail to compare them."
        ));
    }
    if let Some(path) = named("refusing unsafe lockfile path ") {
        return Some(format!("The generated lockfile {path} could not be checked safely."));
    }
    if let Some(rest) = named("rename pairing is ambiguous for ") {
        let path = rest.split(':').next().unwrap_or(rest).trim();
        return Some(format!(
            "The rename of {path} could not be matched automatically. The approved change and the repair paired it differently, and the contents cannot tell which pairing is right."
        ));
    }
    if let Some(rest) = named("could not compare renamed file ") {
        let path = rest.split(':').next().unwrap_or(rest).trim();
        return Some(format!(
            "The renamed file {path} changed in a way Boss could not compare automatically."
        ));
    }
    if lower.starts_with("the approved and repaired patches are too large to compare automatically") {
        // The files that differ follow the size when the comparison got that far.
        let files = cause
            .split_once("bytes). (")
            .map(|(_, files)| files.trim_end_matches(')').trim())
            .filter(|files| !files.is_empty());
        return Some(match files {
            Some(files) => format!("The changes are too large to compare automatically. Files that differ: {files}."),
            None => "The changes are too large to compare automatically.".to_owned(),
        });
    }
    let opens = |phrases: &[&str]| phrases.iter().any(|phrase| lower.starts_with(phrase));
    let plain = if opens(&["pr changed while collecting its repair review"]) {
        "The pull request changed again while Boss was checking the automatic fix."
    } else if opens(&["pr comparison reached github's 300-file cap"]) {
        "The pull request changes too many files to compare automatically."
    } else if opens(&["rename has no previous filename", "patchless renames lack"]) {
        "A renamed file could not be compared automatically."
    } else if opens(&["could not serialize the pr comparison"]) {
        "Boss could not prepare the pull request's changes for comparison."
    } else if opens(&[
        "incomplete repaired pr inventory",
        "comparison has no merge base",
        "comparison has no file inventory",
        "patchless file has no blob sha",
        "invalid or truncated unified diff response",
        "unified diff fallback is unavailable",
    ]) || lower.contains("pr metadata is missing required")
        || lower.contains("pr source capture requires a canonical github pr url")
    {
        "GitHub returned an incomplete comparison of the pull request."
    } else {
        return None;
    };
    Some(plain.to_owned())
}

fn approval_required_detail(task: &Task, requested: bool, paused: bool) -> String {
    let reviewers = reviewer_names(task.review_required_detail.as_deref());
    let requirement = if reviewers.is_empty() {
        "This pull request needs an approving review before it can merge.".to_owned()
    } else {
        format!(
            "This pull request needs approval from {} before it can merge.",
            reviewers.join(", ")
        )
    };
    let next = if requested {
        "The merge request remains active and will continue once approved."
    } else if paused {
        "Get the required approval, then request the merge again."
    } else {
        "Get the required approval, then request the merge when ready."
    };
    format!("{requirement}\n{next}")
}

fn reviewer_names(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn capitalize_first(text: &str) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn strip_presentation_prefixes(mut cause: &str) -> &str {
    loop {
        cause = cause.trim();
        let next = if let Some(rest) = ["Review before merging again", "Review before merging"]
            .iter()
            .find_map(|label| labelled(cause, label))
        {
            // A label on its own leaves nothing, which callers read as
            // "no cause recorded".
            if rest.is_empty() {
                return "";
            }
            rest
        } else if cause.starts_with("For older head ")
            && let Some((_, rest)) = cause.split_once(':')
        {
            rest
        } else if let Some(rest) = [
            "Merge blocked:",
            "Merge paused:",
            "Merge cancelled:",
            "Merge again to retry:",
            "Merge again when ready:",
            "Merge request ended:",
        ]
        .iter()
        .find_map(|prefix| cause.strip_prefix(prefix))
        {
            rest
        } else {
            break;
        };
        cause = next;
    }
    cause.trim()
}

pub(crate) fn sanitize_cause(cause: &str) -> String {
    let stripped = strip_presentation_prefixes(cause);
    if stripped.contains("the PR changed beyond what the automatic fixes account for") {
        return "The pull request changed beyond what automatic fixes account for.".into();
    }
    if stripped.contains("the PR changed without an automatic fix") {
        return "The pull request changed without an automatic fix.".into();
    }
    if stripped.starts_with("the merge at ") && stripped.contains("did not complete and the PR is unchanged") {
        return "The previous merge attempt did not complete, and the pull request has not changed.".into();
    }
    if stripped.starts_with("GitHub refused the automatic merge at ") {
        return "GitHub refused the automatic merge request.".into();
    }
    if stripped.starts_with("GitHub did not answer ") && stripped.contains("automatic requests to merge at ") {
        return "GitHub did not answer repeated automatic merge requests.".into();
    }
    if stripped.starts_with("the PR was removed from the merge queue (") {
        return "The pull request was removed from the merge queue.".into();
    }
    plain_repair_cause(stripped).unwrap_or_else(|| capitalize_first(stripped))
}

fn with_action(cause: &str, action: &str) -> String {
    let cause = sanitize_cause(cause);
    let stripped = action.trim().strip_prefix("Your action: ").unwrap_or(action.trim());
    let sanitized = if stripped.to_ascii_lowercase().contains("review the changes above") {
        "Open the pull request to inspect the changes, then request the merge again."
    } else {
        stripped
    };
    let action = capitalize_first(sanitized);
    format!("{cause}\n{action}")
}

#[cfg(test)]
#[path = "merge_popover_copy_tests.rs"]
mod copy_tests;

#[cfg(test)]
#[path = "merge_popover_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "merge_popover_invariant_tests.rs"]
mod invariant_tests;

#[cfg(test)]
#[path = "merge_popover_state_tests.rs"]
mod state_tests;

#[cfg(test)]
#[path = "merge_popover_reviewer_wait_tests.rs"]
mod reviewer_wait_tests;
