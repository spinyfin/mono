//! Durable storage, rate/loop/timeout calibration, ingress routing, action
//! audit, and fail-open passthrough promotion for the background coordinator
//! gatekeeper (`gatekeeper_events`, `gatekeeper_actions`, and
//! `operator_questions` `pending_gatekeeper` rows).
//!
//! Design: `tools/boss/docs/designs/background-coordinator-gatekeeper-for-worker-questions.md`.

use std::collections::HashSet;

use anyhow::Result;
use boss_protocol::{
    Attention, AttentionGroup, BLOCKED_REASON_AWAITING_GATEKEEPER, DEFAULT_FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS,
    DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS, DEFAULT_GATEKEEPER_QUEUE_BOUND_SECS,
    DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS, DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS,
    DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS, DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR,
    DEFAULT_MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION, GATEKEEPER_STORM_WINDOW_SECS, GatekeeperAction,
    GatekeeperActionKind, GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState, GatekeeperTriggerKind,
    OperatorQuestion,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use super::*;
use crate::event_publish::{PendingEvents, commit_and_publish};

#[path = "declared_incomplete.rs"]
pub(crate) mod declared_incomplete;

pub const MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION: u32 = DEFAULT_MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION;
pub const MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS: u32 = DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS;
pub const MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR: u32 = DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR;
pub const MAX_GATEKEEPER_EVALUATION_ATTEMPTS: u32 = DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS;
pub const GATEKEEPER_QUEUED_DEADLINE_SECS: i64 = DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS;
pub const GATEKEEPER_EVALUATION_DEADLINE_SECS: i64 = DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS;
/// Queue bound used when `gatekeeper_pickup_deadlines` is on.
pub const GATEKEEPER_QUEUE_BOUND_SECS: i64 = DEFAULT_GATEKEEPER_QUEUE_BOUND_SECS;
pub const FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS: usize = DEFAULT_FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS;

/// True when the origin already holds a worker (parked) open card. Candidate
/// raise and origin-gap questions use separate slots and must not occupy this
/// one.
pub(crate) fn has_open_worker_card(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'
               AND COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap')
         )",
        [work_item_id],
        |row| row.get(0),
    )?)
}

/// Result of routing a worker signal through gatekeeper ingress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatekeeperIngressOutcome {
    /// Event durably queued for background coordinator evaluation.
    /// When paired with a parkable worker question, `operator_question_id`
    /// points to the newly inserted `pending_gatekeeper` row.
    Queued {
        event_id: String,
        operator_question_id: Option<String>,
    },
    /// Gatekeeper skipped evaluation and failed open immediately (storm cap,
    /// loop cap, or unavailability). For a parkable worker question,
    /// `operator_question_id` is already `status = 'open'` with provenance.
    Passthrough {
        event_id: String,
        disposition: GatekeeperDisposition,
        operator_question_id: Option<String>,
    },
    /// The question cannot be answered and the event is already terminal.
    Withdrawn { event_id: String },
    /// Non-terminal live signal (`live_blocked` / `effort_escalation`) reached
    /// the per-execution live-turn cap. The attention item pausing auto-nudges is still
    /// recorded, and the worker is not dropped.
    LiveSignalCapped,
    /// The work item no longer exists.
    TaskMissing,
    /// An active event already covers this work item.
    AlreadyActive,
}

/// Summary of one `gatekeeper_events` row atomically promoted to passthrough.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperPromotionSummary {
    pub event_id: String,
    pub work_item_id: String,
    pub product_id: String,
    pub trigger_kind: GatekeeperTriggerKind,
    pub prior_state: GatekeeperEventState,
    /// The deadline that fired; absent for promotions unrelated to a deadline.
    pub fired_bound: Option<GatekeeperTimeoutBound>,
    pub disposition: GatekeeperDisposition,
    pub operator_question_id: Option<String>,
    pub coordinator_spawn_token: Option<String>,
    /// Populated when an `unparkable_question` event fails open and falls back
    /// to filing a worker-question attention group entry.
    pub question_attention: Option<(Attention, AttentionGroup)>,
}

/// Result of returning an evaluating gatekeeper event to the queue after the
/// background coordinator session that claimed it ended.
#[derive(Debug, Clone)]
pub enum GatekeeperSessionEndOutcome {
    Requeued { event_id: String, evaluation_attempts: u32 },
    Passthrough(Box<GatekeeperPromotionSummary>),
}

/// The bound that caused an overdue event to fail open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatekeeperTimeoutBound {
    QueueBound,
    QueuedDeadline,
    EvaluationDeadline,
}

/// Which instant a gatekeeper deadline counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatekeeperDeadlineBasis {
    /// Both deadlines count from `created_at` (enqueue). Legacy behaviour: a
    /// burst deeper than the coordinator can drain within the queued deadline
    /// fails open untriaged.
    Enqueue,
    /// The evaluation deadline counts from `started_at` (coordinator pickup)
    /// and queue time is bounded separately by a much longer queue bound.
    Pickup,
}

/// Progress of one paced follow-up backlog enqueue pass
/// ([`WorkDb::enqueue_pending_followup_batches`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FollowupBacklogProgress {
    /// Event ids newly enqueued by this pass, oldest group first.
    pub enqueued: Vec<String>,
    /// `followup_proposals` events active (`queued` plus `evaluating`) after
    /// this pass.
    pub active: usize,
    /// Eligible groups still waiting for coordinator capacity.
    pub remaining: usize,
}

/// Result of boot-time crash recovery for active `gatekeeper_events`.
#[derive(Debug, Default)]
pub struct GatekeeperStartupReconciliation {
    /// Events that were already past their deadline at startup and were
    /// promoted atomically to passthrough.
    pub promoted: Vec<GatekeeperPromotionSummary>,
    /// Events still in `queued` within their deadline, ready for dispatch.
    pub surviving_queued: Vec<GatekeeperEvent>,
    /// Events still in `evaluating` within their deadline, eligible for
    /// surviving-turn adoption or eventual timeout promotion.
    pub surviving_evaluating: Vec<GatekeeperEvent>,
}

/// Lowercase hex SHA-256 of `tasks.description`, stored on `gatekeeper_events`
/// as the optimistic-concurrency baseline.
pub fn task_description_sha256(description: &str) -> String {
    format!("{:x}", Sha256::digest(description.as_bytes()))
}

pub(crate) const GATEKEEPER_EVENT_SELECT: &str = "
SELECT id, work_item_id, product_id, execution_id, proposal_id, operator_question_id,
       trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256,
       state, disposition, decision_summary, result_question_id, coordinator_spawn_token,
       created_at, started_at, resolved_at, evaluation_attempts
FROM gatekeeper_events";

pub(crate) fn map_gatekeeper_event(row: &Row<'_>) -> rusqlite::Result<GatekeeperEvent> {
    let trigger_raw: String = row.get(6)?;
    let trigger_kind: GatekeeperTriggerKind = trigger_raw
        .parse()
        .map_err(|err: String| rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, err.into()))?;
    let state_raw: String = row.get(10)?;
    let state: GatekeeperEventState = state_raw.parse().map_err(|err: String| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, err.into())
    })?;
    let disposition = row
        .get::<_, Option<String>>(11)?
        .map(|raw| {
            raw.parse::<GatekeeperDisposition>().map_err(|err: String| {
                rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, err.into())
            })
        })
        .transpose()?;
    Ok(GatekeeperEvent::builder()
        .id(row.get::<_, String>(0)?)
        .work_item_id(row.get::<_, String>(1)?)
        .product_id(row.get::<_, String>(2)?)
        .execution_id(row.get::<_, String>(3)?)
        .maybe_proposal_id(row.get::<_, Option<String>>(4)?)
        .maybe_operator_question_id(row.get::<_, Option<String>>(5)?)
        .trigger_kind(trigger_kind)
        .original_payload_json(row.get::<_, String>(7)?)
        .task_snapshot_updated_at(row.get::<_, String>(8)?)
        .task_description_sha256(row.get::<_, String>(9)?)
        .state(state)
        .maybe_disposition(disposition)
        .maybe_decision_summary(row.get::<_, Option<String>>(12)?)
        .maybe_result_question_id(row.get::<_, Option<String>>(13)?)
        .maybe_coordinator_spawn_token(row.get::<_, Option<String>>(14)?)
        .created_at(row.get::<_, String>(15)?)
        .maybe_started_at(row.get::<_, Option<String>>(16)?)
        .maybe_resolved_at(row.get::<_, Option<String>>(17)?)
        .evaluation_attempts(u32::try_from(row.get::<_, i64>(18)?.max(0)).unwrap_or(u32::MAX))
        .build())
}

pub(crate) fn map_gatekeeper_action(row: &Row<'_>) -> rusqlite::Result<GatekeeperAction> {
    let kind_raw: String = row.get(2)?;
    let action_kind: GatekeeperActionKind = kind_raw
        .parse()
        .map_err(|err: String| rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, err.into()))?;
    Ok(GatekeeperAction::builder()
        .id(row.get::<_, String>(0)?)
        .gatekeeper_event_id(row.get::<_, String>(1)?)
        .action_kind(action_kind)
        .target_id(row.get::<_, String>(3)?)
        .detail_json(row.get::<_, String>(4)?)
        .created_at(row.get::<_, String>(5)?)
        .build())
}

/// Collect `work_item_id`, its revision-chain root, and all revisions in the
/// same chain so the cross-run ping-pong cap spans the full PR revision chain.
fn chain_family_item_ids(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let root_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let mut ids = HashSet::new();
    ids.insert(work_item_id.to_owned());
    ids.insert(root_id.clone());
    for rev_id in collect_chain_revision_ids(conn, &root_id)? {
        ids.insert(rev_id);
    }
    let mut sorted: Vec<String> = ids.into_iter().collect();
    sorted.sort();
    Ok(sorted)
}

/// Count worker-sourced `gatekeeper_events` rows created for `work_item_id`
/// within the trailing `window_secs` rolling storm window.
pub(crate) fn count_item_events_in_window_in_tx(
    conn: &Connection,
    work_item_id: &str,
    now_epoch: i64,
    window_secs: i64,
) -> Result<u32> {
    let cutoff = now_epoch.saturating_sub(window_secs);
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM gatekeeper_events
         WHERE work_item_id = ?1
           AND trigger_kind NOT IN ('ci_ambiguous_classification', 'ci_fair_test_judgement', 'ci_exhausted_budget')
           AND CAST(created_at AS INTEGER) > ?2",
        params![work_item_id, cutoff],
        |row| row.get(0),
    )?;
    Ok(u32::try_from(count.max(0)).unwrap_or(u32::MAX))
}

/// Count consecutive autonomously resolved `gatekeeper_events` (`answered`,
/// `pushed_back`, `re_briefed`) on `work_item_id` or its PR revision chain
/// since the last completed delivery run or human `operator_questions` answer.
pub(crate) fn consecutive_autonomous_resolutions_in_tx(conn: &Connection, work_item_id: &str) -> Result<u32> {
    let family = chain_family_item_ids(conn, work_item_id)?;
    let ids_json = id_array(&family);

    let last_delivered: i64 = conn.query_row(
        "SELECT COALESCE(MAX(CAST(finished_at AS INTEGER)), 0)
         FROM work_executions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND status = 'completed'
           AND (run_done_outcome = 'delivered'
                OR (run_done_outcome IS NULL AND pr_url IS NOT NULL AND pr_url != ''))",
        params![&ids_json],
        |row| row.get(0),
    )?;
    let last_human_answer: i64 = conn.query_row(
        "SELECT COALESCE(MAX(CAST(answered_at AS INTEGER)), 0)
         FROM operator_questions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND status = 'answered'
           AND answered_by = 'human'",
        params![&ids_json],
        |row| row.get(0),
    )?;
    let reset_epoch = last_delivered.max(last_human_answer);

    let mut stmt = conn.prepare(
        "SELECT disposition FROM gatekeeper_events
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND trigger_kind NOT IN ('followup_proposals', 'candidate_review', 'project_plan_review')
           AND state IN ('resolved', 'passthrough')
           AND CAST(COALESCE(resolved_at, created_at) AS INTEGER) > ?2
         ORDER BY CAST(created_at AS INTEGER) DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![&ids_json, reset_epoch], |row| row.get::<_, Option<String>>(0))?;
    let mut streak: u32 = 0;
    for row in rows {
        let Some(raw) = row? else {
            break;
        };
        match raw.parse::<GatekeeperDisposition>() {
            Ok(d) if d.is_autonomous_resolution() => streak = streak.saturating_add(1),
            _ => break,
        }
    }
    Ok(streak)
}

/// Count live non-terminal gatekeeper turns (`live_blocked`,
/// `effort_escalation`) already recorded for `execution_id`.
pub(crate) fn live_gatekeeper_turns_for_execution_in_tx(conn: &Connection, execution_id: &str) -> Result<u32> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM gatekeeper_events
         WHERE execution_id = ?1
           AND trigger_kind IN ('live_blocked', 'effort_escalation')",
        [execution_id],
        |row| row.get(0),
    )?;
    Ok(u32::try_from(count.max(0)).unwrap_or(u32::MAX))
}

/// Supersede any still-active (`queued` / `evaluating`) gatekeeper event for
/// `work_item_id` before inserting a newer terminal event on the same item.
///
/// When `incoming_takes_question_slot` is `false` and the superseded event owns
/// a `pending_gatekeeper` question on a parkable task (`active`, `todo`,
/// `blocked: awaiting_gatekeeper`, or `blocked: awaiting_operator_answer`),
/// that question is promoted to an `'open'` Kanban card rather than demoted to
/// an attention group. Any fallback attentions filed for unparkable questions
/// are appended to `preserved_attentions` so the caller publishes
/// `AttentionCreated` after commit.
pub(crate) fn supersede_active_events_for_item_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    incoming_execution_id: &str,
    incoming_takes_question_slot: bool,
    now: &str,
    preserved_attentions: &mut Vec<(Attention, AttentionGroup)>,
) -> Result<usize> {
    preserve_superseded_questions(
        conn,
        Some(pending),
        work_item_id,
        Some(incoming_execution_id),
        incoming_takes_question_slot,
        now,
        preserved_attentions,
    )?;
    let changed = conn.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             resolved_at = ?2
         WHERE work_item_id = ?1
           AND state IN ('queued', 'evaluating')",
        params![work_item_id, now],
    )?;
    if incoming_takes_question_slot {
        conn.execute(
            "UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_event'
             WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'",
            [work_item_id],
        )?;
    }
    Ok(changed)
}

/// Supersede any still-active gatekeeper event owned by `execution_id` when
/// its `run_done` declaration is replaced or moot (`declaration_superseded` /
/// `work_resumed`). Callers withdraw the execution's own question rows before
/// calling this, so no fallback attention is filed.
pub(crate) fn supersede_active_events_for_execution_in_tx(
    conn: &Connection,
    execution_id: &str,
    now: &str,
) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             resolved_at = ?2
         WHERE execution_id = ?1
           AND state IN ('queued', 'evaluating')",
        params![execution_id, now],
    )?;
    Ok(changed)
}

/// Release any lingering `pending_gatekeeper` row (and its active gatekeeper
/// event) on `work_item_id` before another path inserts an `'open'` or
/// `'pending_gatekeeper'` question row, avoiding `operator_questions_one_open_per_item`
/// unique-index collisions while preserving superseded questions from other
/// executions as attentions. Returns any newly created `(Attention, AttentionGroup)`
/// entries so the caller can publish `AttentionCreated` after commit.
pub(crate) fn clear_pending_gatekeeper_for_item_in_tx(
    conn: &Connection,
    work_item_id: &str,
    incoming_execution_id: Option<&str>,
    now: &str,
) -> Result<Vec<(Attention, AttentionGroup)>> {
    let mut preserved = Vec::new();
    preserve_superseded_questions(
        conn,
        None,
        work_item_id,
        incoming_execution_id,
        true,
        now,
        &mut preserved,
    )?;
    // Also preserve any `pending_gatekeeper` rows from other executions whose
    // gatekeeper event was already resolved (e.g. queued behind an open card).
    if let Some(task) = query_task(conn, work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal()) {
        let remaining: Vec<(String, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, execution_id, COALESCE(original_question_json, question_json)
                 FROM operator_questions
                 WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'
                 ORDER BY created_at ASC, id ASC",
            )?;
            collect_rows(stmt.query_map([work_item_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?)?
        };
        for (oq_id, exec_id, json) in remaining {
            if incoming_execution_id == Some(exec_id.as_str()) {
                continue;
            }
            let question = serde_json::from_str::<OperatorQuestion>(&json)?;
            preserved.push(crate::attentions::worker_questions::create_for_question_in_tx(
                conn, &task, &exec_id, &oq_id, &question,
            )?);
        }
    }
    conn.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             resolved_at = ?2
         WHERE work_item_id = ?1
           AND state IN ('queued', 'evaluating')",
        params![work_item_id, now],
    )?;
    conn.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_event'
         WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'",
        [work_item_id],
    )?;
    Ok(preserved)
}

/// Preserve any prior parkable `pending_gatekeeper` question from another
/// execution on the Kanban card surface before recording a dedup link on
/// `work_item_id`. Withdraws only `incoming_execution_id`'s own stale pending
/// rows and non-parkable rows, keeping other executions' parkable questions on
/// the card surface (promoted to `open` if the slot is free, or queued as
/// `pending_gatekeeper` behind an existing `open` card).
pub(crate) fn preserve_pending_gatekeeper_for_dedup_link_in_tx(
    conn: &Connection,
    pending: Option<&mut PendingEvents>,
    work_item_id: &str,
    incoming_execution_id: &str,
    now: &str,
) -> Result<Vec<(Attention, AttentionGroup)>> {
    let mut preserved = Vec::new();
    preserve_superseded_questions(
        conn,
        pending,
        work_item_id,
        Some(incoming_execution_id),
        false,
        now,
        &mut preserved,
    )?;
    conn.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'superseded_by_newer_event',
             resolved_at = ?3
         WHERE work_item_id = ?1
           AND execution_id = ?2
           AND state IN ('queued', 'evaluating')",
        params![work_item_id, incoming_execution_id, now],
    )?;
    conn.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_event'
         WHERE work_item_id = ?1
           AND execution_id = ?2
           AND status = 'pending_gatekeeper'",
        params![work_item_id, incoming_execution_id],
    )?;
    Ok(preserved)
}

/// Snapshot of `pending_gatekeeper` questions and active gatekeeper events
/// queued behind an `open` card on a work item, taken before answering that
/// card so `operator_questions_task_override` does not discard unrelated
/// queued questions when the answer temporarily moves the task.
pub(crate) struct QueuedGatekeeperSnapshot {
    pending_question_ids: Vec<String>,
    events: Vec<GatekeeperEvent>,
}

impl QueuedGatekeeperSnapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending_question_ids.is_empty() && self.events.is_empty()
    }
}

pub(crate) fn snapshot_queued_questions_for_item_in_tx(
    conn: &Connection,
    work_item_id: &str,
) -> Result<QueuedGatekeeperSnapshot> {
    let pending_question_ids = {
        let mut stmt = conn.prepare(
            "SELECT id FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'
             ORDER BY created_at ASC, id ASC",
        )?;
        collect_rows(stmt.query_map([work_item_id], |row| row.get(0))?)?
    };
    let events = {
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT} WHERE work_item_id = ?1
             AND (state IN ('queued', 'evaluating') OR operator_question_id IN
                  (SELECT id FROM operator_questions WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'))"
        ))?;
        collect_rows(stmt.query_map([work_item_id], map_gatekeeper_event)?)?
    };
    Ok(QueuedGatekeeperSnapshot {
        pending_question_ids,
        events,
    })
}

/// Restore queued `pending_gatekeeper` questions that were transiently
/// withdrawn by `operator_questions_task_override` while answering an earlier
/// `open` card, then promote the oldest ready queued question onto the now-free
/// Kanban card slot (or re-park `awaiting_gatekeeper` if an active evaluation
/// is still running).
pub(crate) fn restore_and_promote_queued_questions_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    snapshot: &QueuedGatekeeperSnapshot,
    now: &str,
) -> Result<bool> {
    if snapshot.is_empty() {
        return Ok(false);
    }
    let Some(task) = query_task(conn, work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal())
    else {
        return Ok(false);
    };
    for oq_id in &snapshot.pending_question_ids {
        conn.execute(
            "UPDATE operator_questions
             SET status = 'pending_gatekeeper', withdrawn_reason = NULL
             WHERE id = ?1
               AND status = 'withdrawn'
               AND withdrawn_reason IN ('status_edited', 'reason_edited')",
            [oq_id],
        )?;
    }
    for event in &snapshot.events {
        conn.execute(
            "UPDATE gatekeeper_events
             SET state = ?2, disposition = ?3, resolved_at = ?4, decision_summary = ?5
             WHERE id = ?1
               AND state = 'resolved'
               AND disposition IN ('superseded_by_operator', 'question_withdrawn')",
            params![
                event.id,
                event.state.as_str(),
                event.disposition.map(GatekeeperDisposition::as_str),
                event.resolved_at,
                event.decision_summary
            ],
        )?;
    }
    if has_open_worker_card(conn, &task.id)? {
        return Ok(false);
    }
    let next_ready: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT oq.id, oq.gatekeeper_event_id
             FROM operator_questions oq
             LEFT JOIN gatekeeper_events ge ON ge.id = oq.gatekeeper_event_id
             WHERE oq.work_item_id = ?1
               AND oq.status = 'pending_gatekeeper'
               AND (ge.id IS NULL OR ge.state NOT IN ('queued', 'evaluating'))
             ORDER BY oq.created_at ASC, oq.id ASC
             LIMIT 1",
            [&task.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((oq_id, event_id)) = next_ready
        && promote_pending_question_to_open_in_tx(conn, event_id.as_deref(), &task.id, &oq_id, now)?
    {
        stage_task_board_change(pending, conn, &task.id)?;
        return Ok(true);
    }
    let has_active_eval: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = ?1
               AND trigger_kind = 'operator_question'
               AND state IN ('queued', 'evaluating')
         )",
        [&task.id],
        |row| row.get(0),
    )?;
    if has_active_eval {
        crate::task_status_audit::execute(
            conn,
            "gatekeeper_hold",
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = ?2,
                 autostart = 0,
                 last_status_actor = 'engine',
                 updated_at = ?3
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status IN ('active', 'todo')",
            params![task.id, BLOCKED_REASON_AWAITING_GATEKEEPER, now],
        )?;
        stage_task_board_change(pending, conn, &task.id)?;
        return Ok(true);
    }
    Ok(false)
}

/// Promote a `pending_gatekeeper` question to `'open'` and park/flip the
/// holding task to `blocked: awaiting_operator_answer`. Returns `true` when
/// the row transitioned to `'open'`.
fn promote_pending_question_to_open_in_tx(
    conn: &Connection,
    event_id: Option<&str>,
    work_item_id: &str,
    oq_id: &str,
    now: &str,
) -> Result<bool> {
    let promoted_q = conn.execute(
        "UPDATE operator_questions
         SET status = 'open',
             question_json = COALESCE(original_question_json, question_json)
         WHERE id = ?1 AND status = 'pending_gatekeeper'",
        [oq_id],
    )?;
    if promoted_q == 0 {
        return Ok(false);
    }
    if let Some(event_id) = event_id {
        conn.execute(
            "UPDATE gatekeeper_events SET result_question_id = ?2 WHERE id = ?1",
            params![event_id, oq_id],
        )?;
    }
    // A declared-incomplete row's detail already holds the worker's
    // explanation, so leave it rather than replacing it with the card text.
    let question_text: Option<String> = if oq_id.starts_with(boss_protocol::DECLARED_INCOMPLETE_QUESTION_ID_PREFIX) {
        None
    } else {
        conn.query_row(
            "SELECT json_extract(question_json, '$.text') FROM operator_questions WHERE id = ?1",
            [oq_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten()
    };
    crate::task_status_audit::execute(
        conn,
        "gatekeeper_passthrough",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'blocked',
             blocked_reason = 'awaiting_operator_answer',
             blocked_detail = COALESCE(?2, blocked_detail),
             autostart = 0,
             last_status_actor = 'engine',
             updated_at = ?3
         WHERE id = ?1
           AND deleted_at IS NULL
           AND (status IN ('active', 'todo')
                OR (status = 'blocked' AND blocked_reason IN (?4, 'awaiting_operator_answer')))",
        params![work_item_id, question_text, now, BLOCKED_REASON_AWAITING_GATEKEEPER,],
    )?;
    Ok(true)
}

/// Preserve questions from a different execution when a newer engine event
/// supersedes an active gatekeeper evaluation on `work_item_id`.
fn preserve_superseded_questions(
    conn: &Connection,
    mut pending: Option<&mut PendingEvents>,
    work_item_id: &str,
    incoming_execution_id: Option<&str>,
    incoming_takes_question_slot: bool,
    now: &str,
    preserved_attentions: &mut Vec<(Attention, AttentionGroup)>,
) -> Result<()> {
    let events = {
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT} WHERE work_item_id = ?1
             AND state IN ('queued', 'evaluating')
             AND trigger_kind IN ('operator_question', 'unparkable_question')"
        ))?;
        collect_rows(stmt.query_map([work_item_id], map_gatekeeper_event)?)?
    };
    for event in events {
        if incoming_execution_id == Some(event.execution_id.as_str()) {
            continue;
        }
        let task = query_task(conn, &event.work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal());
        let Some(task) = task else {
            conn.execute(
                "UPDATE gatekeeper_events
                 SET state = 'resolved',
                     disposition = 'superseded_by_newer_event',
                     resolved_at = ?2
                 WHERE id = ?1",
                params![event.id, now],
            )?;
            if let Some(oq_id) = event.operator_question_id.as_deref() {
                conn.execute(
                    "UPDATE operator_questions
                     SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_event'
                     WHERE id = ?1 AND status = 'pending_gatekeeper'",
                    [oq_id],
                )?;
            }
            continue;
        };

        let can_hold = !incoming_takes_question_slot
            && event.trigger_kind == GatekeeperTriggerKind::OperatorQuestion
            && (matches!(
                task.status,
                boss_protocol::TaskStatus::Active | boss_protocol::TaskStatus::Todo
            ) || (task.status == boss_protocol::TaskStatus::Blocked
                && matches!(
                    task.blocked_reason.as_deref(),
                    Some(BLOCKED_REASON_AWAITING_GATEKEEPER | "awaiting_operator_answer")
                )));

        if can_hold && let Some(oq_id) = event.operator_question_id.as_deref() {
            let has_open_card = has_open_worker_card(conn, &event.work_item_id)?;
            conn.execute(
                "UPDATE gatekeeper_events
                 SET state = 'resolved',
                     disposition = 'superseded_by_newer_event',
                     resolved_at = ?2
                 WHERE id = ?1",
                params![event.id, now],
            )?;
            if has_open_card {
                let still_pending: bool = conn.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM operator_questions
                         WHERE id = ?1 AND status = 'pending_gatekeeper'
                     )",
                    [oq_id],
                    |row| row.get(0),
                )?;
                if still_pending {
                    conn.execute(
                        "UPDATE gatekeeper_events
                         SET decision_summary = 'Evaluation superseded by newer engine event; pending question queued behind open card'
                         WHERE id = ?1",
                        [&event.id],
                    )?;
                    continue;
                }
            } else if promote_pending_question_to_open_in_tx(conn, Some(&event.id), &event.work_item_id, oq_id, now)? {
                conn.execute(
                    "UPDATE gatekeeper_events
                     SET decision_summary = 'Evaluation superseded by newer engine event; pending question promoted to open card'
                     WHERE id = ?1",
                    [&event.id],
                )?;
                if let Some(pending) = pending.as_deref_mut() {
                    stage_task_board_change(pending, conn, &event.work_item_id)?;
                }
                continue;
            }
        }

        let summary = if let Some(attention) = create_question_fallback(conn, &event)? {
            preserved_attentions.push(attention);
            "Evaluation superseded by newer engine event; question preserved as attention"
        } else {
            "Evaluation superseded by newer engine event"
        };
        conn.execute(
            "UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = 'superseded_by_newer_event',
                 resolved_at = ?2,
                 decision_summary = ?3
             WHERE id = ?1",
            params![event.id, now, summary],
        )?;
        if let Some(oq_id) = event.operator_question_id.as_deref() {
            conn.execute(
                "UPDATE operator_questions
                 SET status = 'withdrawn', withdrawn_reason = 'superseded_by_newer_event'
                 WHERE id = ?1 AND status = 'pending_gatekeeper'",
                [oq_id],
            )?;
        }
    }
    Ok(())
}

fn create_question_fallback(conn: &Connection, event: &GatekeeperEvent) -> Result<Option<(Attention, AttentionGroup)>> {
    let Some(task) =
        query_task(conn, &event.work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal())
    else {
        return Ok(None);
    };
    let Some(oq_id) = event.operator_question_id.as_deref() else {
        return Ok(None);
    };
    let stored_json: Option<String> = match event.trigger_kind {
        GatekeeperTriggerKind::OperatorQuestion => conn
            .query_row(
                "SELECT COALESCE(original_question_json, question_json)
                 FROM operator_questions
                 WHERE id = ?1 AND status = 'pending_gatekeeper'",
                [oq_id],
                |row| row.get(0),
            )
            .optional()?,
        GatekeeperTriggerKind::UnparkableQuestion => conn
            .query_row(
                "SELECT COALESCE(original_question_json, question_json)
                 FROM operator_questions
                 WHERE id = ?1 AND status = 'withdrawn' AND withdrawn_reason = 'task_not_parkable'",
                [oq_id],
                |row| row.get(0),
            )
            .optional()?,
        _ => None,
    };
    let Some(json) = stored_json else {
        return Ok(None);
    };
    let question = serde_json::from_str::<OperatorQuestion>(&json)?;
    Ok(Some(crate::attentions::worker_questions::create_for_question_in_tx(
        conn,
        &task,
        &event.execution_id,
        oq_id,
        &question,
    )?))
}

/// Check whether `execution_id` currently owns a `pending_gatekeeper`
/// question row (waiting on background coordinator evaluation).
pub(crate) fn execution_has_pending_gatekeeper_question(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE execution_id = ?1 AND status = 'pending_gatekeeper'
         )",
        [execution_id],
        |row| row.get(0),
    )?)
}

/// Whether an unparkable question is already retained by an evaluation or its
/// terminal withdrawal's fallback attention, so completion does not duplicate it.
pub(crate) fn execution_has_preserved_unparkable_question(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE execution_id = ?1
               AND trigger_kind = 'unparkable_question'
               AND (state IN ('queued', 'evaluating') OR disposition = 'question_withdrawn')
         )",
        [execution_id],
        |row| row.get(0),
    )?)
}

pub(crate) fn insert_gatekeeper_event_row(conn: &Connection, event: &GatekeeperEvent) -> Result<()> {
    conn.execute(
        "INSERT INTO gatekeeper_events (
            id, work_item_id, product_id, execution_id, proposal_id, operator_question_id,
            trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256,
            state, disposition, decision_summary, result_question_id, coordinator_spawn_token,
            created_at, started_at, resolved_at, evaluation_attempts
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            event.id,
            event.work_item_id,
            event.product_id,
            event.execution_id,
            event.proposal_id,
            event.operator_question_id,
            event.trigger_kind.as_str(),
            event.original_payload_json,
            event.task_snapshot_updated_at,
            event.task_description_sha256,
            event.state.as_str(),
            event.disposition.map(GatekeeperDisposition::as_str),
            event.decision_summary,
            event.result_question_id,
            event.coordinator_spawn_token,
            event.created_at,
            event.started_at,
            event.resolved_at,
            i64::from(event.evaluation_attempts),
        ],
    )?;
    Ok(())
}

/// Compute whether an incoming worker event for `work_item_id` should
/// immediately fail open due to the rolling hourly storm cap or per-item
/// autonomous-resolution loop cap.
fn ingress_cap_passthrough_disposition(
    conn: &Connection,
    work_item_id: &str,
    now_epoch: i64,
) -> Result<Option<GatekeeperDisposition>> {
    if crate::bg_coordinator::unavailable(conn)? {
        return Ok(Some(GatekeeperDisposition::PassthroughUnavailable));
    }
    let hourly = count_item_events_in_window_in_tx(conn, work_item_id, now_epoch, GATEKEEPER_STORM_WINDOW_SECS)?;
    if hourly >= MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR {
        return Ok(Some(GatekeeperDisposition::PassthroughRateLimit));
    }
    let streak = consecutive_autonomous_resolutions_in_tx(conn, work_item_id)?;
    if streak >= MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
        return Ok(Some(GatekeeperDisposition::PassthroughLoopCap));
    }
    Ok(None)
}

/// Post-commit side-effect sinks threaded through transactional gatekeeper
/// ingress helpers so board invalidations and preserved fallback attentions
/// are published only after the enclosing transaction commits.
pub(crate) struct GatekeeperTxSinks<'a> {
    pub pending: &'a mut PendingEvents,
    pub preserved_attentions: &'a mut Vec<(Attention, AttentionGroup)>,
}

/// Route a worker-raised `OperatorQuestion` from `apply_run_done` through
/// gatekeeper ingress when `background_coordinator` is enabled.
///
/// - Parkable task within caps (with no other execution already holding a
///   `pending_gatekeeper` question): inserts `gatekeeper_events(queued,
///   operator_question)` and `operator_questions(pending_gatekeeper,
///   original_question_json, gatekeeper_event_id)`.
/// - Parkable task where another execution already holds a `pending_gatekeeper`
///   `operator_question`: keeps that existing question on the Kanban card
///   surface (promoting it to `open` when the incoming event is queued) rather
///   than demoting it to Notifications, and routes the incoming question as an
///   `unparkable_question`.
/// - Parkable task at storm cap or loop cap: inserts
///   `gatekeeper_events(passthrough, passthrough_rate_limit |
///   passthrough_loop_cap)` and `operator_questions(open,
///   original_question_json, gatekeeper_event_id)`.
/// - Unparkable task: records a terminal withdrawn event and preserves the
///   typed question in a fallback attention immediately. The coordinator is
///   not queued and is not sent an informational notice; the human sees the
///   question only in Notifications.
pub(crate) fn ingress_operator_question_in_tx(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
    original_payload_json: &str,
    worker: Option<&super::stuck_report::QuestionWorkerObservation>,
    sinks: &mut GatekeeperTxSinks<'_>,
) -> Result<GatekeeperIngressOutcome> {
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    let Some(task) = query_task(conn, &execution.work_item_id)?.filter(|task| task.deleted_at.is_none()) else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };
    let parkable = super::pr_flow::question_parkable(&task, execution.kind);
    let other_holds_question_slot: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1
               AND status IN ('open', 'pending_gatekeeper')
               AND COALESCE(execution_id, '') != ?2
         )",
        params![task.id, execution_id],
        |row| row.get(0),
    )?;
    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let now = now_epoch.to_string();
    let desc_sha = task_description_sha256(&task.description);
    let cap_disposition = ingress_cap_passthrough_disposition(conn, &task.id, now_epoch)?;
    let event_id = next_id("gk");

    if !parkable {
        // Keep the typed answer contract even when the task itself cannot park.
        let question_id = next_id("oq");
        let preserved = insert_question_row(
            conn,
            &task,
            (execution_id, proposal_id, &question_id),
            question,
            worker,
            ("withdrawn", None),
        )?;
        sinks.preserved_attentions.extend(preserved);
        supersede_active_events_for_item_in_tx(
            conn,
            sinks.pending,
            &task.id,
            execution_id,
            false,
            &now,
            sinks.preserved_attentions,
        )?;
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id.clone())
            .execution_id(execution_id)
            .proposal_id(proposal_id)
            .operator_question_id(question_id.clone())
            .trigger_kind(GatekeeperTriggerKind::UnparkableQuestion)
            .original_payload_json(original_payload_json)
            .task_snapshot_updated_at(task.updated_at.clone())
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::QuestionWithdrawn)
            .decision_summary("question withdrawn: task_not_parkable")
            .created_at(now.clone())
            .resolved_at(now)
            .build();
        insert_gatekeeper_event_row(conn, &event)?;
        conn.execute(
            "UPDATE operator_questions SET gatekeeper_event_id = ?2 WHERE id = ?1",
            params![question_id, event_id],
        )?;
        if let Some(attention) = create_question_fallback(conn, &event)? {
            sinks.preserved_attentions.push(attention);
        }
        return Ok(GatekeeperIngressOutcome::Withdrawn { event_id });
    }

    let question_id = next_id("oq");

    if let Some(disposition) = cap_disposition {
        if other_holds_question_slot {
            // Promote any active pending question from another execution onto
            // the open card slot first, then queue this capped parkable
            // question behind it so neither is demoted to Notifications.
            supersede_active_events_for_item_in_tx(
                conn,
                sinks.pending,
                &task.id,
                execution_id,
                false,
                &now,
                sinks.preserved_attentions,
            )?;
        }
        let has_open_card = has_open_worker_card(conn, &task.id)?;
        let (row_status, result_question_id) = if has_open_card {
            ("pending_gatekeeper", None)
        } else {
            ("open", Some(question_id.clone()))
        };
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id.clone())
            .execution_id(execution_id)
            .proposal_id(proposal_id)
            .operator_question_id(question_id.clone())
            .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
            .original_payload_json(original_payload_json)
            .task_snapshot_updated_at(task.updated_at.clone())
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Passthrough)
            .disposition(disposition)
            .maybe_result_question_id(result_question_id)
            .created_at(now.clone())
            .resolved_at(now.clone())
            .build();
        insert_gatekeeper_event_row(conn, &event)?;
        let preserved = insert_question_row(
            conn,
            &task,
            (execution_id, proposal_id, &question_id),
            question,
            worker,
            (row_status, Some(&event_id)),
        )?;
        sinks.preserved_attentions.extend(preserved);
        return Ok(GatekeeperIngressOutcome::Passthrough {
            event_id,
            disposition,
            operator_question_id: Some(question_id),
        });
    }

    supersede_active_events_for_item_in_tx(
        conn,
        sinks.pending,
        &task.id,
        execution_id,
        false,
        &now,
        sinks.preserved_attentions,
    )?;
    let event = GatekeeperEvent::builder()
        .id(event_id.clone())
        .work_item_id(task.id.clone())
        .product_id(task.product_id.clone())
        .execution_id(execution_id)
        .proposal_id(proposal_id)
        .operator_question_id(question_id.clone())
        .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
        .original_payload_json(original_payload_json)
        .task_snapshot_updated_at(task.updated_at.clone())
        .task_description_sha256(desc_sha)
        .state(GatekeeperEventState::Queued)
        .created_at(now.clone())
        .build();
    insert_gatekeeper_event_row(conn, &event)?;
    let preserved = insert_question_row(
        conn,
        &task,
        (execution_id, proposal_id, &question_id),
        question,
        worker,
        ("pending_gatekeeper", Some(&event_id)),
    )?;
    sinks.preserved_attentions.extend(preserved);
    Ok(GatekeeperIngressOutcome::Queued {
        event_id,
        operator_question_id: Some(question_id),
    })
}

/// Route a bare `boss propose done --outcome blocked --summary …` (no
/// `--question`) through gatekeeper ingress when `background_coordinator` is
/// enabled and the task is parkable (`active` / `todo`).
pub(crate) fn ingress_declared_blocked_in_tx(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    diagnostic: &str,
    sinks: &mut GatekeeperTxSinks<'_>,
) -> Result<GatekeeperIngressOutcome> {
    let Some(task) = query_task(conn, work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };
    let proposal_id: Option<String> = conn
        .query_row(
            "SELECT id FROM worker_proposals
             WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let now = now_epoch.to_string();
    let desc_sha = task_description_sha256(&task.description);
    let payload_json = serde_json::json!({
        "execution_id": execution_id,
        "diagnostic": diagnostic,
    })
    .to_string();
    let event_id = next_id("gk");

    if let Some(disposition) = ingress_cap_passthrough_disposition(conn, &task.id, now_epoch)? {
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id.clone())
            .execution_id(execution_id)
            .maybe_proposal_id(proposal_id)
            .trigger_kind(GatekeeperTriggerKind::DeclaredBlocked)
            .original_payload_json(payload_json)
            .task_snapshot_updated_at(task.updated_at.clone())
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Passthrough)
            .disposition(disposition)
            .created_at(now.clone())
            .resolved_at(now)
            .build();
        insert_gatekeeper_event_row(conn, &event)?;
        return Ok(GatekeeperIngressOutcome::Passthrough {
            event_id,
            disposition,
            operator_question_id: None,
        });
    }

    supersede_active_events_for_item_in_tx(
        conn,
        sinks.pending,
        &task.id,
        execution_id,
        false,
        &now,
        sinks.preserved_attentions,
    )?;
    let event = GatekeeperEvent::builder()
        .id(event_id.clone())
        .work_item_id(task.id.clone())
        .product_id(task.product_id.clone())
        .execution_id(execution_id)
        .maybe_proposal_id(proposal_id)
        .trigger_kind(GatekeeperTriggerKind::DeclaredBlocked)
        .original_payload_json(payload_json)
        .task_snapshot_updated_at(task.updated_at.clone())
        .task_description_sha256(desc_sha)
        .state(GatekeeperEventState::Queued)
        .created_at(now)
        .build();
    insert_gatekeeper_event_row(conn, &event)?;
    Ok(GatekeeperIngressOutcome::Queued {
        event_id,
        operator_question_id: None,
    })
}

/// Route an in-flight worker signal (`live_blocked` or `effort_escalation`)
/// into `gatekeeper_events` when `background_coordinator` is enabled. Enforces
/// [`MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION`] per execution and the rolling
/// hourly storm cap per item, and skips duplicate enqueues if the item already
/// has an active `queued` / `evaluating` event.
pub(crate) fn ingress_live_signal_in_tx(
    conn: &Connection,
    execution_id: &str,
    proposal_id: Option<&str>,
    trigger_kind: GatekeeperTriggerKind,
    payload_json: &str,
) -> Result<GatekeeperIngressOutcome> {
    anyhow::ensure!(
        trigger_kind.is_live_signal(),
        "ingress_live_signal_in_tx only accepts live_blocked or effort_escalation, got {trigger_kind}"
    );
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    let Some(task) = query_task(conn, &execution.work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };

    let live_turns = live_gatekeeper_turns_for_execution_in_tx(conn, execution_id)?;
    if live_turns >= MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION {
        return Ok(GatekeeperIngressOutcome::LiveSignalCapped);
    }

    let has_active: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating')
         )",
        [&task.id],
        |row| row.get(0),
    )?;
    if has_active {
        return Ok(GatekeeperIngressOutcome::AlreadyActive);
    }

    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let now = now_epoch.to_string();
    let desc_sha = task_description_sha256(&task.description);
    let event_id = next_id("gk");

    if let Some(disposition) = ingress_cap_passthrough_disposition(conn, &task.id, now_epoch)? {
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id.clone())
            .execution_id(execution_id)
            .maybe_proposal_id(proposal_id.map(str::to_owned))
            .trigger_kind(trigger_kind)
            .original_payload_json(payload_json)
            .task_snapshot_updated_at(task.updated_at.clone())
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Passthrough)
            .disposition(disposition)
            .created_at(now.clone())
            .resolved_at(now)
            .build();
        insert_gatekeeper_event_row(conn, &event)?;
        return Ok(GatekeeperIngressOutcome::Passthrough {
            event_id,
            disposition,
            operator_question_id: None,
        });
    }

    let event = GatekeeperEvent::builder()
        .id(event_id.clone())
        .work_item_id(task.id.clone())
        .product_id(task.product_id.clone())
        .execution_id(execution_id)
        .maybe_proposal_id(proposal_id.map(str::to_owned))
        .trigger_kind(trigger_kind)
        .original_payload_json(payload_json)
        .task_snapshot_updated_at(task.updated_at.clone())
        .task_description_sha256(desc_sha)
        .state(GatekeeperEventState::Queued)
        .created_at(now)
        .build();
    insert_gatekeeper_event_row(conn, &event)?;
    Ok(GatekeeperIngressOutcome::Queued {
        event_id,
        operator_question_id: None,
    })
}

/// Build the structured `original_payload_json` for a `followup_proposals`
/// batch event from the originating task and all currently `open` members of
/// `group`.
pub(crate) fn followup_batch_payload_json(group: &AttentionGroup, origin: &Task, open_members: &[Attention]) -> String {
    let proposals: Vec<serde_json::Value> = open_members
        .iter()
        .map(|m| {
            serde_json::json!({
                "attention_id": m.id,
                "proposal_id": m.source_proposal_id,
                "proposed_name": m.proposed_name,
                "proposed_description": m.proposed_description,
                "proposed_effort": m.proposed_effort,
                "proposed_work_kind": m.proposed_work_kind,
                "rationale": m.rationale,
                "score": m.score,
                "linked_work_item_id": m.linked_work_item_id,
                "created_at": m.created_at,
            })
        })
        .collect();
    serde_json::json!({
        "group_id": group.id,
        "group_short_id": group.short_id,
        "origin_task_id": origin.id,
        "origin_task_short_id": origin.short_id,
        "origin_project_id": origin.project_id,
        "proposals": proposals,
    })
    .to_string()
}

/// Route a pending batch of open follow-up proposals on `group_id` into
/// `gatekeeper_events` (`trigger_kind = 'followup_proposals'`) when
/// `background_coordinator` and `bg_coordinator_followup_triage` are enabled.
///
/// Uses one event per originating work item's pending batch:
/// - If a `queued` `followup_proposals` event already exists for the
///   originating task, coalesces the freshly updated batch into its
///   `original_payload_json` so all proposals submitted before evaluation
///   starts are triaged in one turn.
/// - If another active event (or an `evaluating` `followup_proposals` event)
///   already occupies the work item's active slot, returns `AlreadyActive`;
///   the supervisor's pending-followup sweep picks up any still-open members
///   once that slot frees.
/// - Does not park the originating task (`tasks.status` and `blocked_reason`
///   are untouched) and does not count against the worker-question ping-pong
///   loop cap.
pub(crate) fn ingress_followup_proposals_in_tx(
    conn: &Connection,
    group_id: &str,
    execution_id_hint: Option<&str>,
) -> Result<GatekeeperIngressOutcome> {
    let Some(group) = crate::attentions::load_attention_group_in_tx(conn, group_id)? else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };
    if group.kind != "followup" || matches!(group.state.as_str(), "actioned" | "dismissed") {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    }
    let open_members: Vec<Attention> = crate::attentions::load_group_members_in_tx(conn, &group.id)?
        .into_iter()
        .filter(|m| m.answer_state == "open")
        .collect();
    if open_members.is_empty() {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    }
    let Some(origin_id) = group
        .association_task_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| group.source_task_id.as_deref().filter(|s| !s.is_empty()))
    else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };
    let Some(task) = query_task(conn, origin_id)?.filter(|t| t.deleted_at.is_none()) else {
        return Ok(GatekeeperIngressOutcome::TaskMissing);
    };
    let payload_json = followup_batch_payload_json(&group, &task, &open_members);

    if let Some(active) = conn
        .query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating') LIMIT 1"),
            [&task.id],
            map_gatekeeper_event,
        )
        .optional()?
    {
        if active.trigger_kind == GatekeeperTriggerKind::FollowupProposals
            && active.state == GatekeeperEventState::Queued
        {
            conn.execute(
                "UPDATE gatekeeper_events SET original_payload_json = ?2 WHERE id = ?1 AND state = 'queued'",
                params![active.id, payload_json],
            )?;
            return Ok(GatekeeperIngressOutcome::Queued {
                event_id: active.id,
                operator_question_id: None,
            });
        }
        return Ok(GatekeeperIngressOutcome::AlreadyActive);
    }

    let execution_id = execution_id_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| group.source_run_id.clone().filter(|s| !s.is_empty()))
        .or_else(|| {
            conn.query_row(
                "SELECT id FROM work_executions WHERE work_item_id = ?1 ORDER BY CAST(created_at AS INTEGER) DESC, id DESC LIMIT 1",
                [&task.id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
        })
        .unwrap_or_default();

    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let now = now_epoch.to_string();
    let desc_sha = task_description_sha256(&task.description);
    let event_id = next_id("gk");

    let cap_disposition = if crate::bg_coordinator::unavailable(conn)? {
        Some(GatekeeperDisposition::PassthroughUnavailable)
    } else if count_item_events_in_window_in_tx(conn, &task.id, now_epoch, GATEKEEPER_STORM_WINDOW_SECS)?
        >= MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR
    {
        Some(GatekeeperDisposition::PassthroughRateLimit)
    } else {
        None
    };

    if let Some(disposition) = cap_disposition {
        let event = GatekeeperEvent::builder()
            .id(event_id.clone())
            .work_item_id(task.id.clone())
            .product_id(task.product_id.clone())
            .execution_id(execution_id)
            .trigger_kind(GatekeeperTriggerKind::FollowupProposals)
            .original_payload_json(payload_json)
            .task_snapshot_updated_at(task.updated_at.clone())
            .task_description_sha256(desc_sha)
            .state(GatekeeperEventState::Passthrough)
            .disposition(disposition)
            .created_at(now.clone())
            .resolved_at(now)
            .build();
        insert_gatekeeper_event_row(conn, &event)?;
        return Ok(GatekeeperIngressOutcome::Passthrough {
            event_id,
            disposition,
            operator_question_id: None,
        });
    }

    let event = GatekeeperEvent::builder()
        .id(event_id.clone())
        .work_item_id(task.id.clone())
        .product_id(task.product_id.clone())
        .execution_id(execution_id)
        .trigger_kind(GatekeeperTriggerKind::FollowupProposals)
        .original_payload_json(payload_json)
        .task_snapshot_updated_at(task.updated_at.clone())
        .task_description_sha256(desc_sha)
        .state(GatekeeperEventState::Queued)
        .created_at(now)
        .build();
    insert_gatekeeper_event_row(conn, &event)?;
    Ok(GatekeeperIngressOutcome::Queued {
        event_id,
        operator_question_id: None,
    })
}

/// Atomically promote one active (`queued` / `evaluating`) gatekeeper event to
/// `passthrough` inside an existing `Immediate` transaction.
///
/// Order of writes matters for SQLite triggers:
/// 1. Mark `gatekeeper_events.state = 'passthrough'` (so
///    `gatekeeper_events_task_override` does not overwrite the disposition as
///    `superseded_by_operator` when `tasks` updates).
/// 2. Promote `operator_questions.status = 'open'` restoring `question_json`
///    from `original_question_json` (so `operator_questions_task_override`
///    sees `status = 'open'` when `tasks.blocked_reason` flips to
///    `'awaiting_operator_answer'`).
/// 3. Update `tasks.blocked_reason` (`awaiting_operator_answer` or
///    `worker_failed`) and stage board invalidation.
fn promote_gatekeeper_event_passthrough_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    event_id: &str,
    disposition: GatekeeperDisposition,
    now: &str,
    reason: Option<&str>,
) -> Result<Option<GatekeeperPromotionSummary>> {
    anyhow::ensure!(
        disposition.is_passthrough(),
        "promote_gatekeeper_event_passthrough_in_tx requires a passthrough disposition, got {disposition}"
    );
    let Some(event) = tx
        .query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
            [event_id],
            map_gatekeeper_event,
        )
        .optional()?
    else {
        return Ok(None);
    };
    if !event.state.is_active() {
        return Ok(None);
    }

    let changed = tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'passthrough',
             disposition = ?2,
             decision_summary = COALESCE(?4, decision_summary),
             resolved_at = ?3
         WHERE id = ?1 AND state IN ('queued', 'evaluating')",
        params![event.id, disposition.as_str(), now, reason],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    tracing::warn!(
        event_id = %event.id,
        prior_state = %event.state,
        %disposition,
        evaluation_attempts = event.evaluation_attempts,
        reason = reason.unwrap_or(disposition.as_str()),
        "promoted gatekeeper event to fail-open passthrough"
    );

    let mut question_attention = None;
    match event.trigger_kind {
        GatekeeperTriggerKind::OperatorQuestion => {
            if let Some(oq_id) = event.operator_question_id.as_deref() {
                let can_hold = query_task(tx, &event.work_item_id)?.is_some_and(|task| {
                    task.deleted_at.is_none()
                        && (matches!(
                            task.status,
                            boss_protocol::TaskStatus::Active | boss_protocol::TaskStatus::Todo
                        ) || (task.status == boss_protocol::TaskStatus::Blocked
                            && matches!(
                                task.blocked_reason.as_deref(),
                                Some(BLOCKED_REASON_AWAITING_GATEKEEPER | "awaiting_operator_answer")
                            )))
                });
                if !can_hold {
                    question_attention = create_question_fallback(tx, &event)?;
                    tx.execute(
                        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'task_not_parkable'
                         WHERE id = ?1 AND status = 'pending_gatekeeper'",
                        [oq_id],
                    )?;
                } else {
                    let has_open_card = has_open_worker_card(tx, &event.work_item_id)?;
                    if !has_open_card
                        && promote_pending_question_to_open_in_tx(tx, Some(&event.id), &event.work_item_id, oq_id, now)?
                    {
                        stage_task_board_change(pending, tx, &event.work_item_id)?;
                    }
                    // When another execution's open card already occupies the item's
                    // card slot, keep `oq_id` as `pending_gatekeeper` (with its
                    // gatekeeper event now `passthrough`) so it promotes onto the
                    // Kanban card surface once the occupying card is resolved.
                }
            }
        }
        GatekeeperTriggerKind::DeclaredBlocked => {
            crate::task_status_audit::execute(
                tx,
                "gatekeeper_passthrough",
                "engine",
                "UPDATE tasks
                 SET blocked_reason = 'worker_failed',
                     updated_at = ?2,
                     progression_grace_waived_at = strftime('%s', 'now')
                 WHERE id = ?1
                   AND deleted_at IS NULL
                   AND status = 'blocked'
                   AND blocked_reason = ?3",
                params![event.work_item_id, now, BLOCKED_REASON_AWAITING_GATEKEEPER],
            )?;
            crate::pr_flow::cascade_dependents_if_worker_failed(pending, tx, &event.work_item_id, now)?;
            stage_task_board_change(pending, tx, &event.work_item_id)?;
        }
        GatekeeperTriggerKind::UnparkableQuestion => {
            question_attention = create_question_fallback(tx, &event)?;
        }
        GatekeeperTriggerKind::LiveBlocked | GatekeeperTriggerKind::EffortEscalation => {
            // The `work_attention_items` row pausing auto-nudges is already filed.
        }
        GatekeeperTriggerKind::CiAmbiguousClassification
        | GatekeeperTriggerKind::CiFairTestJudgement
        | GatekeeperTriggerKind::CiExhaustedBudget => {
            if let Some(pr_url) = crate::ci_coordinator_judgement::ci_judgement_pr_url(&event) {
                pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url });
            }
        }
        GatekeeperTriggerKind::FleetEpisode => anyhow::bail!("Fleet episodes cannot create owner cards"),
        GatekeeperTriggerKind::DeferredScope => {
            // No fail-open release: the durable review hold survives unavailable sessions and timeouts.
        }
        GatekeeperTriggerKind::CandidateReview => {
            // Leave the stored candidate unreviewed. Bounded retry re-enqueues later.
        }
        GatekeeperTriggerKind::ProjectPlanReview => {
            // Leave the stored project plan pending editorial review. Clear
            // `review_event_id` so the dead passthrough event does not block
            // delivery when `background_coordinator` is turned off; while the
            // flag remains on, the sweep re-enqueues once the coordinator is
            // available again.
            tx.execute(
                "UPDATE project_plan_proposals
                 SET review_event_id = NULL
                 WHERE design_task_id = ?1 AND review_event_id = ?2",
                params![event.work_item_id, event.id],
            )?;
        }
        GatekeeperTriggerKind::FollowupProposals => {
            // The pending proposals remain `open` in the originating task's
            // `followup` attention group for human review.
        }
    }

    Ok(Some(GatekeeperPromotionSummary {
        event_id: event.id,
        work_item_id: event.work_item_id,
        product_id: event.product_id,
        trigger_kind: event.trigger_kind,
        prior_state: event.state,
        fired_bound: None,
        disposition,
        operator_question_id: event.operator_question_id,
        coordinator_spawn_token: event.coordinator_spawn_token,
        question_attention,
    }))
}

fn requeue_evaluating_gatekeeper_event_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    event_id: &str,
    reason: &str,
) -> Result<Option<GatekeeperSessionEndOutcome>> {
    let Some(event) = tx
        .query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
            [event_id],
            map_gatekeeper_event,
        )
        .optional()?
    else {
        return Ok(None);
    };
    if event.state != GatekeeperEventState::Evaluating {
        return Ok(None);
    }
    let now = now_string();
    let attempts = event.evaluation_attempts.saturating_add(1);
    tx.execute(
        "UPDATE gatekeeper_events SET evaluation_attempts = ?2 WHERE id = ?1 AND state = 'evaluating'",
        params![event_id, i64::from(attempts)],
    )?;
    if attempts >= MAX_GATEKEEPER_EVALUATION_ATTEMPTS {
        let passthrough_reason = format!(
            "{reason}: evaluation retry cap ({MAX_GATEKEEPER_EVALUATION_ATTEMPTS}) exceeded after {attempts} attempts"
        );
        return Ok(promote_gatekeeper_event_passthrough_in_tx(
            tx,
            pending,
            event_id,
            GatekeeperDisposition::PassthroughUnavailable,
            &now,
            Some(&passthrough_reason),
        )?
        .map(|summary| GatekeeperSessionEndOutcome::Passthrough(Box::new(summary))));
    }
    let changed = tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'queued',
             started_at = NULL,
             coordinator_spawn_token = NULL,
             evaluation_attempts = ?2
         WHERE id = ?1 AND state = 'evaluating'",
        params![event_id, i64::from(attempts)],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let summary = format!("requeued after session ended (attempt {attempts})");
    let detail = serde_json::json!({
        "reason": reason,
        "attempt": attempts,
        "previous_spawn_token": event.coordinator_spawn_token,
        "summary": summary,
    });
    record_gatekeeper_action_in_tx(
        tx,
        event_id,
        GatekeeperActionKind::RequeueEvent,
        &event.work_item_id,
        &detail.to_string(),
        &now,
    )?;
    tracing::info!(
        event_id,
        evaluation_attempts = attempts,
        reason,
        previous_spawn_token = event.coordinator_spawn_token.as_deref(),
        "requeued gatekeeper event after coordinator session ended"
    );
    Ok(Some(GatekeeperSessionEndOutcome::Requeued {
        event_id: event.id,
        evaluation_attempts: attempts,
    }))
}

/// Append one audit row to `gatekeeper_actions` inside an existing transaction.
pub(crate) fn record_gatekeeper_action_in_tx(
    conn: &Connection,
    gatekeeper_event_id: &str,
    action_kind: GatekeeperActionKind,
    target_id: &str,
    detail_json: &str,
    now: &str,
) -> Result<GatekeeperAction> {
    let id = next_id("gka");
    conn.execute(
        "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id,
            gatekeeper_event_id,
            action_kind.as_str(),
            target_id,
            detail_json,
            now
        ],
    )?;
    Ok(GatekeeperAction::builder()
        .id(id)
        .gatekeeper_event_id(gatekeeper_event_id)
        .action_kind(action_kind)
        .target_id(target_id)
        .detail_json(detail_json)
        .created_at(now)
        .build())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Fetch a single `gatekeeper_events` row by id.
    pub fn get_gatekeeper_event(&self, event_id: &str) -> Result<Option<GatekeeperEvent>> {
        if crate::fleet_episodes::is_fleet_event(event_id) {
            return self
                .get_fleet_episode(event_id)?
                .as_ref()
                .map(crate::fleet_episodes::event)
                .transpose();
        }
        let conn = self.connect()?;
        conn.query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
            [event_id],
            map_gatekeeper_event,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Fetch the single active (`queued` / `evaluating`) gatekeeper event for
    /// `work_item_id`, if any.
    pub fn get_active_gatekeeper_event_for_item(&self, work_item_id: &str) -> Result<Option<GatekeeperEvent>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE work_item_id = ?1 AND state IN ('queued', 'evaluating') LIMIT 1"),
            [work_item_id],
            map_gatekeeper_event,
        )
        .optional()
        .map_err(Into::into)
    }

    /// List all `gatekeeper_events` rows for `work_item_id`, oldest first.
    pub fn list_gatekeeper_events_for_item(&self, work_item_id: &str) -> Result<Vec<GatekeeperEvent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT} WHERE work_item_id = ?1 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
        ))?;
        collect_rows(stmt.query_map([work_item_id], map_gatekeeper_event)?)
    }

    /// Whether `work_item_id` (or its PR revision chain) has hit the
    /// consecutive autonomous-resolution loop cap.
    pub fn is_gatekeeper_loop_capped(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(consecutive_autonomous_resolutions_in_tx(&conn, work_item_id)? >= MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS)
    }

    /// Record a `gatekeeper_actions` audit row for `gatekeeper_event_id`.
    pub fn record_gatekeeper_action(
        &self,
        gatekeeper_event_id: &str,
        action_kind: GatekeeperActionKind,
        target_id: &str,
        detail_json: &str,
    ) -> Result<GatekeeperAction> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let action = record_gatekeeper_action_in_tx(
            &tx,
            gatekeeper_event_id,
            action_kind,
            target_id,
            detail_json,
            &now_string(),
        )?;
        tx.commit()?;
        Ok(action)
    }

    /// List all `gatekeeper_actions` rows for `gatekeeper_event_id`, oldest
    /// first.
    pub fn list_gatekeeper_actions_for_event(&self, gatekeeper_event_id: &str) -> Result<Vec<GatekeeperAction>> {
        if crate::fleet_episodes::is_fleet_event(gatekeeper_event_id) {
            let conn = self.connect()?;
            let mut stmt = conn.prepare(
                "SELECT id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at
                FROM fleet_episode_actions WHERE gatekeeper_event_id = ?1 ORDER BY created_at, rowid",
            )?;
            return collect_rows(stmt.query_map([gatekeeper_event_id], map_gatekeeper_action)?);
        }
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at
             FROM gatekeeper_actions
             WHERE gatekeeper_event_id = ?1
             ORDER BY CAST(created_at AS INTEGER) ASC, id ASC",
        )?;
        collect_rows(stmt.query_map([gatekeeper_event_id], map_gatekeeper_action)?)
    }

    /// Transition a `queued` gatekeeper event into `evaluating`, capturing the
    /// fresh `task_snapshot_updated_at` and `task_description_sha256` baseline.
    pub fn mark_gatekeeper_event_evaluating(
        &self,
        event_id: &str,
        coordinator_spawn_token: Option<&str>,
    ) -> Result<Option<GatekeeperEvent>> {
        if crate::fleet_episodes::is_fleet_event(event_id) {
            return self.claim_fleet_review(event_id, coordinator_spawn_token.unwrap_or(""));
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(event) = tx
            .query_row(
                &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
                [event_id],
                map_gatekeeper_event,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if event.state != GatekeeperEventState::Queued {
            return Ok(None);
        }
        let now = now_string();
        let task = query_task(&tx, &event.work_item_id)?;
        if crate::gatekeeper_resolution::over_limit_split_guard_enabled(&tx)?
            && event.trigger_kind == GatekeeperTriggerKind::EffortEscalation
            && task.as_ref().is_some_and(|t| {
                t.status == TaskStatus::Blocked
                    && t.blocked_reason.as_deref() == Some("dependency")
                    && t.description.contains("## Over-limit change split automatically")
            })
        {
            tx.execute(
                "UPDATE gatekeeper_events
                 SET state = 'resolved',
                     disposition = 'question_withdrawn',
                     decision_summary = ?2,
                     resolved_at = ?3
                 WHERE id = ?1 AND state = 'queued'",
                params![
                    event_id,
                    crate::prerequisite_question::OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE,
                    now
                ],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        let (updated_at, desc_sha) = match task {
            Some(task) => (task.updated_at, task_description_sha256(&task.description)),
            None => (
                event.task_snapshot_updated_at.clone(),
                event.task_description_sha256.clone(),
            ),
        };
        let changed = tx.execute(
            "UPDATE gatekeeper_events
             SET state = 'evaluating',
                 started_at = ?2,
                 coordinator_spawn_token = ?3,
                 task_snapshot_updated_at = ?4,
                 task_description_sha256 = ?5
             WHERE id = ?1 AND state = 'queued'",
            params![event_id, now, coordinator_spawn_token, updated_at, desc_sha],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = tx.query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
            [event_id],
            map_gatekeeper_event,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Record a terminal resolution on an active gatekeeper event.
    pub fn mark_gatekeeper_event_resolved(
        &self,
        event_id: &str,
        disposition: GatekeeperDisposition,
        decision_summary: Option<&str>,
        result_question_id: Option<&str>,
    ) -> Result<Option<GatekeeperEvent>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let changed = tx.execute(
            "UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = ?2,
                 decision_summary = COALESCE(?3, decision_summary),
                 result_question_id = COALESCE(?4, result_question_id),
                 resolved_at = ?5
             WHERE id = ?1 AND state IN ('queued', 'evaluating')",
            params![
                event_id,
                disposition.as_str(),
                decision_summary,
                result_question_id,
                now
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = tx.query_row(
            &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
            [event_id],
            map_gatekeeper_event,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Enqueue an in-flight `live_blocked` or `effort_escalation` signal from
    /// the Stop-boundary marker fallback path (`completion::worker_signals`).
    pub fn enqueue_gatekeeper_live_signal(
        &self,
        execution_id: &str,
        trigger_kind: GatekeeperTriggerKind,
        payload_json: &str,
    ) -> Result<GatekeeperIngressOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = ingress_live_signal_in_tx(&tx, execution_id, None, trigger_kind, payload_json)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Promote a single active gatekeeper event to `passthrough` atomically.
    pub fn promote_gatekeeper_event_passthrough(
        &self,
        event_id: &str,
        disposition: GatekeeperDisposition,
    ) -> Result<Option<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let now = now_string();
        let promoted =
            promote_gatekeeper_event_passthrough_in_tx(&tx, &mut pending, event_id, disposition, &now, None)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(promoted)
    }

    /// Return an evaluating event to `queued` after the claiming session ended,
    /// incrementing `evaluation_attempts`. Hits the retry cap fail open.
    pub fn requeue_evaluating_gatekeeper_event(
        &self,
        event_id: &str,
        reason: &str,
    ) -> Result<Option<GatekeeperSessionEndOutcome>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let outcome = requeue_evaluating_gatekeeper_event_in_tx(&tx, &mut pending, event_id, reason)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(outcome)
    }

    /// Requeue every evaluating event claimed by `spawn_token` (session death).
    pub fn requeue_evaluating_gatekeeper_events_for_session(
        &self,
        spawn_token: &str,
        reason: &str,
    ) -> Result<Vec<GatekeeperSessionEndOutcome>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM gatekeeper_events
                 WHERE state = 'evaluating' AND coordinator_spawn_token = ?1
                 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC",
            )?;
            collect_rows(stmt.query_map([spawn_token], |row| row.get(0))?)?
        };
        let mut pending = PendingEvents::new();
        let mut outcomes = Vec::with_capacity(event_ids.len());
        for event_id in event_ids {
            if let Some(outcome) = requeue_evaluating_gatekeeper_event_in_tx(&tx, &mut pending, &event_id, reason)? {
                outcomes.push(outcome);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(outcomes)
    }

    /// Atomically promote every active `gatekeeper_events` row whose age from
    /// `created_at` has reached `queued_deadline_secs` (for `queued`) or
    /// `evaluation_deadline_secs` (for `evaluating`) to `passthrough_timeout`.
    pub fn promote_overdue_gatekeeper_events(
        &self,
        now_epoch: i64,
        queued_deadline_secs: i64,
        evaluation_deadline_secs: i64,
    ) -> Result<Vec<GatekeeperPromotionSummary>> {
        self.promote_overdue_gatekeeper_events_with_basis(
            now_epoch,
            GatekeeperDeadlineBasis::Enqueue,
            queued_deadline_secs,
            evaluation_deadline_secs,
        )
    }

    /// Like [`Self::promote_overdue_gatekeeper_events`], with an explicit
    /// [`GatekeeperDeadlineBasis`].
    ///
    /// * [`GatekeeperDeadlineBasis::Enqueue`]: `queued_bound_secs` bounds a
    ///   never-evaluated `queued` event from `created_at`; `evaluation_deadline_secs`
    ///   bounds a requeued or `evaluating` event from `created_at`.
    /// * [`GatekeeperDeadlineBasis::Pickup`]: `queued_bound_secs` is the queue
    ///   bound, measured from `created_at` for every `queued` event, and
    ///   `evaluation_deadline_secs` is measured from `started_at` for
    ///   `evaluating` events, so time spent queued never counts against
    ///   evaluation.
    ///
    /// Either way an overdue event fails open to `passthrough_timeout`; the
    /// returned summaries' `fired_bound` says which bound fired.
    pub fn promote_overdue_gatekeeper_events_with_basis(
        &self,
        now_epoch: i64,
        basis: GatekeeperDeadlineBasis,
        queued_bound_secs: i64,
        evaluation_deadline_secs: i64,
    ) -> Result<Vec<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let queued_cutoff = now_epoch.saturating_sub(queued_bound_secs);
        let eval_cutoff = now_epoch.saturating_sub(evaluation_deadline_secs);
        let sql = match basis {
            GatekeeperDeadlineBasis::Enqueue => {
                "SELECT id, CASE WHEN state = 'queued' AND evaluation_attempts = 0
                     THEN 'queued_deadline' ELSE 'evaluation_deadline' END FROM gatekeeper_events
                 WHERE (state = 'queued'
                        AND evaluation_attempts = 0
                        AND CAST(created_at AS INTEGER) <= ?1)
                    OR (state = 'queued'
                        AND evaluation_attempts > 0
                        AND CAST(created_at AS INTEGER) <= ?2)
                    OR (state = 'evaluating' AND CAST(created_at AS INTEGER) <= ?2)
                 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
            }
            GatekeeperDeadlineBasis::Pickup => {
                "SELECT id, CASE WHEN state = 'queued'
                     THEN 'queue_bound' ELSE 'evaluation_deadline' END FROM gatekeeper_events
                 WHERE (state = 'queued' AND CAST(created_at AS INTEGER) <= ?1)
                    OR (state = 'evaluating'
                        AND CAST(COALESCE(started_at, created_at) AS INTEGER) <= ?2)
                 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
            }
        };
        let overdue: Vec<(String, String)> = {
            let mut stmt = tx.prepare(sql)?;
            collect_rows(stmt.query_map(params![queued_cutoff, eval_cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?)?
        };
        if overdue.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_epoch.to_string();
        let mut pending = PendingEvents::new();
        let mut promoted = Vec::with_capacity(overdue.len());
        for (event_id, bound) in overdue {
            let fired_bound = match bound.as_str() {
                "queue_bound" => GatekeeperTimeoutBound::QueueBound,
                "queued_deadline" => GatekeeperTimeoutBound::QueuedDeadline,
                _ => GatekeeperTimeoutBound::EvaluationDeadline,
            };
            let reason = match (basis, fired_bound) {
                (GatekeeperDeadlineBasis::Enqueue, _) => "evaluation or queue deadline elapsed",
                (_, GatekeeperTimeoutBound::QueueBound) => "queue bound elapsed before pickup",
                _ => "evaluation deadline elapsed after pickup",
            };
            if let Some(mut summary) = promote_gatekeeper_event_passthrough_in_tx(
                &tx,
                &mut pending,
                &event_id,
                GatekeeperDisposition::PassthroughTimeout,
                &now,
                Some(reason),
            )? {
                summary.fired_bound = Some(fired_bound);
                promoted.push(summary);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(promoted)
    }

    /// Atomically promote every active `gatekeeper_events` row to
    /// `passthrough_unavailable` (used when `background_coordinator` is
    /// disabled or the background coordinator session is unhealthy / at its
    /// failure ceiling).
    pub fn promote_all_active_gatekeeper_events_unavailable(&self) -> Result<Vec<GatekeeperPromotionSummary>> {
        self.promote_active_gatekeeper_events_unavailable_filtered(None)
    }

    /// Atomically promote active `gatekeeper_events` rows matching
    /// `ci_judgement` (`true` = CI judgement triggers only; `false` = worker
    /// question/blocker triggers only) to `passthrough_unavailable`.
    pub fn promote_active_gatekeeper_events_unavailable_matching(
        &self,
        ci_judgement: bool,
    ) -> Result<Vec<GatekeeperPromotionSummary>> {
        self.promote_active_gatekeeper_events_unavailable_filtered(Some(ci_judgement))
    }

    fn promote_active_gatekeeper_events_unavailable_filtered(
        &self,
        ci_judgement: Option<bool>,
    ) -> Result<Vec<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active_ids: Vec<String> = {
            let sql = match ci_judgement {
                None => {
                    "SELECT id FROM gatekeeper_events
                     WHERE state IN ('queued', 'evaluating')
                     ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
                }
                Some(true) => {
                    "SELECT id FROM gatekeeper_events
                     WHERE state IN ('queued', 'evaluating')
                       AND trigger_kind IN ('ci_ambiguous_classification', 'ci_fair_test_judgement', 'ci_exhausted_budget')
                     ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
                }
                Some(false) => {
                    "SELECT id FROM gatekeeper_events
                     WHERE state IN ('queued', 'evaluating')
                       AND trigger_kind NOT IN ('ci_ambiguous_classification', 'ci_fair_test_judgement', 'ci_exhausted_budget')
                     ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
                }
            };
            let mut stmt = tx.prepare(sql)?;
            collect_rows(stmt.query_map([], |row| row.get(0))?)?
        };
        if active_ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let mut promoted = Vec::with_capacity(active_ids.len());
        for event_id in active_ids {
            if let Some(summary) = promote_gatekeeper_event_passthrough_in_tx(
                &tx,
                &mut pending,
                &event_id,
                GatekeeperDisposition::PassthroughUnavailable,
                &now,
                Some("background coordinator unavailable"),
            )? {
                promoted.push(summary);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(promoted)
    }

    /// Enqueue `followup_proposals` gatekeeper events for any open `followup`
    /// attention groups that still have untriaged `open` members not yet
    /// covered by a non-superseded `followup_proposals` event (for example,
    /// batches staged before `bg_coordinator_followup_triage` was enabled,
    /// batches from `reconcile_task_followups`, or proposals submitted while
    /// another gatekeeper event occupied the originating item).
    ///
    /// Enqueuing is paced: at most `max_active` `followup_proposals` events
    /// (`queued` plus `evaluating`) are kept active, and eligible groups are
    /// enqueued oldest first into whatever capacity is free. Groups beyond the
    /// budget stay pending and are picked up by a later pass as events
    /// resolve, so a large backlog (a flag turning on, a restart) reaches the
    /// coordinator at a rate it can keep up with instead of all at once.
    pub fn enqueue_pending_followup_batches(&self, max_active: usize) -> Result<FollowupBacklogProgress> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut active_event_ids, mut active_origins): (HashSet<String>, HashSet<String>) = {
            let mut stmt = tx.prepare(
                "SELECT id, work_item_id FROM gatekeeper_events
                 WHERE trigger_kind = 'followup_proposals' AND state IN ('queued', 'evaluating')",
            )?;
            let rows: Vec<(String, String)> = collect_rows(stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?)?;
            rows.into_iter().unzip()
        };
        let mut budget = max_active.saturating_sub(active_event_ids.len());
        let candidate_groups: Vec<(String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT g.id, COALESCE(g.association_task_id, g.source_task_id)
                 FROM attention_groups g
                 WHERE g.kind = 'followup'
                   AND g.state IN ('open', 'partially_answered')
                   AND EXISTS (
                       SELECT 1 FROM attentions a
                       WHERE a.group_id = g.id AND a.answer_state = 'open'
                   )
                 ORDER BY CAST(g.created_at AS INTEGER) ASC, g.id ASC",
            )?;
            collect_rows(stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?)?
        };
        let mut enqueued = Vec::new();
        let mut remaining = 0usize;
        for (group_id, origin_id) in candidate_groups {
            let Some(origin_id) = origin_id.filter(|s| !s.is_empty()) else {
                continue;
            };
            let open_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM attentions WHERE group_id = ?1 AND answer_state = 'open' ORDER BY ordinal ASC, id ASC",
                )?;
                collect_rows(stmt.query_map([&group_id], |row| row.get(0))?)?
            };
            if open_ids.is_empty() {
                continue;
            }
            // Skip batches whose entire set of still-open members was already
            // covered by a prior `followup_proposals` event (unless that event
            // was superseded by a newer event, in which case it never got to
            // triage the follow-ups).
            let prior_payloads: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT original_payload_json FROM gatekeeper_events
                     WHERE work_item_id = ?1
                       AND trigger_kind = 'followup_proposals'
                       AND COALESCE(disposition, '') != 'superseded_by_newer_event'",
                )?;
                collect_rows(stmt.query_map([&origin_id], |row| row.get(0))?)?
            };
            let all_covered = open_ids.iter().all(|atn_id| {
                prior_payloads.iter().any(|raw| {
                    serde_json::from_str::<serde_json::Value>(raw)
                        .ok()
                        .and_then(|v| v.get("proposals").and_then(serde_json::Value::as_array).cloned())
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|p| p.get("attention_id").and_then(serde_json::Value::as_str) == Some(atn_id))
                        })
                })
            });
            if all_covered {
                continue;
            }
            // A group whose origin already has an active follow-up event only
            // refreshes that event's payload; it takes no new capacity.
            let refreshes_active = active_origins.contains(&origin_id);
            if budget == 0 && !refreshes_active {
                remaining += 1;
                continue;
            }
            match ingress_followup_proposals_in_tx(&tx, &group_id, None)? {
                GatekeeperIngressOutcome::Queued { event_id, .. } => {
                    if active_event_ids.insert(event_id.clone()) {
                        budget = budget.saturating_sub(1);
                        active_origins.insert(origin_id.clone());
                        enqueued.push(event_id);
                    }
                }
                // Another event type occupies the origin item: still pending.
                GatekeeperIngressOutcome::AlreadyActive => remaining += 1,
                // Fail-open or withdrawn outcomes are terminal and cost the
                // coordinator nothing, so they do not consume the budget.
                _ => {}
            }
        }
        tx.commit()?;
        Ok(FollowupBacklogProgress {
            enqueued,
            active: active_event_ids.len(),
            remaining,
        })
    }

    /// Count `followup_proposals` events the background coordinator resolved
    /// (rather than failed open) at or after `since_epoch`.
    pub fn count_followup_events_resolved_since(&self, since_epoch: i64) -> Result<usize> {
        let count: i64 = self.connect()?.query_row(
            "SELECT COUNT(*) FROM gatekeeper_events
             WHERE trigger_kind = 'followup_proposals'
               AND state = 'resolved'
               AND CAST(resolved_at AS INTEGER) >= ?1",
            [since_epoch],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Atomically promote every active `followup_proposals` event to
    /// `passthrough_unavailable` (used when `bg_coordinator_followup_triage`
    /// is disabled at runtime while `background_coordinator` stays on).
    pub fn promote_active_followup_gatekeeper_events_unavailable(&self) -> Result<Vec<GatekeeperPromotionSummary>> {
        self.promote_active_gatekeeper_events_unavailable_for_trigger(
            GatekeeperTriggerKind::FollowupProposals,
            "bg_coordinator_followup_triage disabled",
        )
    }

    /// Atomically promote every active `candidate_review` event to
    /// `passthrough_unavailable` (used when `candidate_tasks` is disabled at
    /// runtime while `background_coordinator` stays on).
    pub fn promote_active_candidate_review_events_unavailable(&self) -> Result<Vec<GatekeeperPromotionSummary>> {
        self.promote_active_gatekeeper_events_unavailable_for_trigger(
            GatekeeperTriggerKind::CandidateReview,
            "candidate_tasks disabled",
        )
    }

    /// Fail-open ordinary follow-up `candidate_review` events when
    /// `candidate_tasks` is off, leaving `deferred-scope:` origin reviews
    /// queued for `background_coordinator`.
    pub fn fail_open_ordinary_candidate_review_events(&self) -> Result<Vec<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deferral_prefix = format!("{}%", crate::deferred_scope::DEFERRAL_CANDIDATE_SOURCE_PREFIX);
        let active_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM gatekeeper_events
                 WHERE state IN ('queued', 'evaluating')
                   AND trigger_kind = ?1
                   AND NOT EXISTS (
                       SELECT 1 FROM candidate_reviews r
                       JOIN candidate_origins o ON o.candidate_id = r.candidate_id
                       WHERE r.event_id = gatekeeper_events.id
                         AND o.source_key LIKE ?2
                   )
                 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC",
            )?;
            collect_rows(stmt.query_map(
                params![GatekeeperTriggerKind::CandidateReview.as_str(), deferral_prefix],
                |row| row.get(0),
            )?)?
        };
        if active_ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let mut promoted = Vec::with_capacity(active_ids.len());
        let reason = "candidate_tasks disabled; deferral-origin reviews stay active";
        for event_id in active_ids {
            if let Some(summary) = promote_gatekeeper_event_passthrough_in_tx(
                &tx,
                &mut pending,
                &event_id,
                GatekeeperDisposition::PassthroughUnavailable,
                &now,
                Some(reason),
            )? {
                promoted.push(summary);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(promoted)
    }

    fn promote_active_gatekeeper_events_unavailable_for_trigger(
        &self,
        trigger_kind: GatekeeperTriggerKind,
        reason: &str,
    ) -> Result<Vec<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM gatekeeper_events
                 WHERE state IN ('queued', 'evaluating')
                   AND trigger_kind = ?1
                 ORDER BY CAST(created_at AS INTEGER) ASC, id ASC",
            )?;
            collect_rows(stmt.query_map([trigger_kind.as_str()], |row| row.get(0))?)?
        };
        if active_ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let mut promoted = Vec::with_capacity(active_ids.len());
        for event_id in active_ids {
            if let Some(summary) = promote_gatekeeper_event_passthrough_in_tx(
                &tx,
                &mut pending,
                &event_id,
                GatekeeperDisposition::PassthroughUnavailable,
                &now,
                Some(reason),
            )? {
                promoted.push(summary);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(promoted)
    }

    /// Startup crash recovery: promote any active `gatekeeper_events` rows that
    /// expired while the engine was down, and return the surviving `queued`
    /// and `evaluating` rows so the dispatcher can re-queue or adopt them.
    pub fn reconcile_gatekeeper_events_on_startup(
        &self,
        now_epoch: i64,
        queued_deadline_secs: i64,
        evaluation_deadline_secs: i64,
    ) -> Result<GatekeeperStartupReconciliation> {
        self.reconcile_gatekeeper_events_on_startup_with_basis(
            now_epoch,
            GatekeeperDeadlineBasis::Enqueue,
            queued_deadline_secs,
            evaluation_deadline_secs,
        )
    }

    /// [`Self::reconcile_gatekeeper_events_on_startup`] with an explicit
    /// [`GatekeeperDeadlineBasis`].
    pub fn reconcile_gatekeeper_events_on_startup_with_basis(
        &self,
        now_epoch: i64,
        basis: GatekeeperDeadlineBasis,
        queued_bound_secs: i64,
        evaluation_deadline_secs: i64,
    ) -> Result<GatekeeperStartupReconciliation> {
        let promoted = self.promote_overdue_gatekeeper_events_with_basis(
            now_epoch,
            basis,
            queued_bound_secs,
            evaluation_deadline_secs,
        )?;
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT}
             WHERE state IN ('queued', 'evaluating')
             ORDER BY CAST(created_at AS INTEGER) ASC, id ASC"
        ))?;
        let active = collect_rows(stmt.query_map([], map_gatekeeper_event)?)?;
        let mut surviving_queued = Vec::new();
        let mut surviving_evaluating = Vec::new();
        for event in active {
            match event.state {
                GatekeeperEventState::Queued => surviving_queued.push(event),
                GatekeeperEventState::Evaluating => surviving_evaluating.push(event),
                _ => {}
            }
        }
        Ok(GatekeeperStartupReconciliation {
            promoted,
            surviving_queued,
            surviving_evaluating,
        })
    }
}

/// Shared question storage and stuck classification for legacy and gatekeeper ingress.
pub(super) fn insert_question_row(
    conn: &Connection,
    task: &Task,
    ids: (&str, &str, &str),
    question: &OperatorQuestion,
    worker: Option<&super::stuck_report::QuestionWorkerObservation>,
    routing: (&str, Option<&str>),
) -> Result<Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>> {
    let stuck_classification = if task.blocked_reason.is_some() || task.dispatch_failed_reason.is_some() {
        let durable = super::stuck_report::classification(conn, task, None)?;
        if let Some(worker) = worker
            && worker.still_eligible(conn, task, &durable)?
        {
            "S15_orphan_live_pid".to_owned()
        } else {
            durable
        }
    } else {
        "S8_operator_question".to_owned()
    };
    let now = now_string();
    let preserved = if routing.0 == "open" {
        clear_pending_gatekeeper_for_item_in_tx(conn, &task.id, Some(ids.0), &now)?
    } else {
        Vec::new()
    };
    let question_json = serde_json::to_string(question)?;
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json, status, withdrawn_reason, created_at, stuck_classification, gatekeeper_event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            ids.2,
            task.id,
            ids.0,
            ids.1,
            question_json,
            routing.0,
            if routing.0 == "withdrawn" { Some("task_not_parkable") } else { None },
            now,
            stuck_classification,
            routing.1,
        ],
    )?;
    Ok(preserved)
}
