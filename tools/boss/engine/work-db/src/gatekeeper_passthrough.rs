//! Unified passthrough card materialization, invariant enforcement, and
//! startup backfill for `gatekeeper_events`.
//!
//! Every `gatekeeper_events` row that enters `state = 'passthrough'` (whether
//! immediately at ingress due to unavailability / rate-limit / loop-cap or
//! later via timeout / unavailable / dispatcher promotion) MUST produce a
//! visible, actionable card on `operator_questions` in the same surface as
//! worker-question cards (`Doing ▸ Needs Attention`, Navigator `Attention`,
//! and `work.decisions`). Events without an existing worker question
//! (`declared_blocked`, `live_blocked`, `effort_escalation`, or any future
//! kind) synthesize a structured multiple-choice card carrying the worker's
//! reason verbatim plus the work item and PR.

use anyhow::{Context, Result, bail};
use boss_protocol::{
    GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState, GatekeeperTriggerKind, OperatorAnswerType,
    OperatorChoiceOption, OperatorQuestion, OperatorQuestionSubject, PASSTHROUGH_CHOICE_CANCEL,
    PASSTHROUGH_CHOICE_LINK_PREREQUISITE, PASSTHROUGH_CHOICE_PARK, PASSTHROUGH_CHOICE_UNBLOCK,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::*;
use crate::event_publish::{PendingEvents, commit_and_publish};
use crate::gatekeeper::{GATEKEEPER_EVENT_SELECT, GatekeeperPromotionSummary, map_gatekeeper_event};

/// Outcome of materializing a card for a passed-through gatekeeper event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PassthroughCardOutcome {
    pub question_id: String,
    /// `true` when this event's card is now `open` on the work item;
    /// `false` when it is queued as `pending_gatekeeper` directly behind an
    /// already-open card on the same work item and will auto-promote once that
    /// occupying card is resolved.
    pub opened_now: bool,
}

/// Materialize an actionable `operator_questions` card for `event` (which must
/// already be in `state = 'passthrough'`) inside an existing write transaction,
/// park the target work item at `blocked / awaiting_operator_answer`, and
/// verify the strict post-condition invariant.
///
/// Fails loudly (`Err`) if the work item is missing/deleted/terminal or if a
/// card cannot be created or verified — never silently drops the event or
/// falls back to an attention-only record.
pub(crate) fn materialize_passthrough_card_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    now: &str,
) -> Result<PassthroughCardOutcome> {
    let Some(task) = query_task(conn, &event.work_item_id)? else {
        tracing::error!(
            event_id = %event.id,
            work_item_id = %event.work_item_id,
            trigger_kind = %event.trigger_kind,
            "gatekeeper passthrough invariant failed: target work item does not exist"
        );
        bail!(
            "cannot materialize passthrough card for gatekeeper event {}: work item {} does not exist",
            event.id,
            event.work_item_id
        );
    };
    if task.deleted_at.is_some() || task.status.is_terminal() {
        tracing::error!(
            event_id = %event.id,
            work_item_id = %task.id,
            status = %task.status,
            deleted = task.deleted_at.is_some(),
            trigger_kind = %event.trigger_kind,
            "gatekeeper passthrough invariant failed: target work item is deleted or terminal"
        );
        bail!(
            "cannot materialize passthrough card for gatekeeper event {}: work item {} is deleted or terminal ({})",
            event.id,
            task.id,
            task.status
        );
    }

    let outcome = if let Some(oq_id) = event.operator_question_id.as_deref() {
        materialize_existing_question_card_in_tx(conn, pending, event, &task, oq_id, now)?
    } else {
        materialize_synthesized_card_in_tx(conn, pending, event, &task, now)?
    };

    verify_passthrough_card_invariant_in_tx(conn, &event.id, &task.id)?;
    Ok(outcome)
}

fn materialize_existing_question_card_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    task: &Task,
    oq_id: &str,
    now: &str,
) -> Result<PassthroughCardOutcome> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, withdrawn_reason FROM operator_questions WHERE id = ?1",
            [oq_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((status, withdrawn_reason)) = row else {
        tracing::error!(
            event_id = %event.id,
            work_item_id = %task.id,
            operator_question_id = oq_id,
            "gatekeeper passthrough invariant failed: referenced operator_questions row is missing"
        );
        bail!(
            "cannot materialize passthrough card for gatekeeper event {}: operator_questions row {} is missing",
            event.id,
            oq_id
        );
    };

    if status == "open" {
        conn.execute(
            "UPDATE operator_questions
             SET gatekeeper_event_id = COALESCE(gatekeeper_event_id, ?2)
             WHERE id = ?1",
            params![oq_id, event.id],
        )?;
        conn.execute(
            "UPDATE gatekeeper_events SET result_question_id = ?2 WHERE id = ?1",
            params![event.id, oq_id],
        )?;
        let question_text = question_text_for_id(conn, oq_id)?;
        park_for_passthrough_card_in_tx(conn, &task.id, question_text.as_deref(), now)?;
        stage_task_board_change(pending, conn, &task.id)?;
        return Ok(PassthroughCardOutcome {
            question_id: oq_id.to_owned(),
            opened_now: true,
        });
    }

    let promotable = status == "pending_gatekeeper"
        || (status == "withdrawn"
            && matches!(
                withdrawn_reason.as_deref(),
                Some("task_not_parkable" | "status_edited" | "reason_edited")
            ));
    if !promotable {
        tracing::error!(
            event_id = %event.id,
            work_item_id = %task.id,
            operator_question_id = oq_id,
            status = %status,
            withdrawn_reason = ?withdrawn_reason,
            "gatekeeper passthrough invariant failed: existing question row cannot be opened"
        );
        bail!(
            "cannot materialize passthrough card for gatekeeper event {}: operator_questions row {} is in non-promotable status `{}` (withdrawn_reason={:?})",
            event.id,
            oq_id,
            status,
            withdrawn_reason
        );
    }

    let has_other_open_card: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open' AND id != ?2
         )",
        params![task.id, oq_id],
        |row| row.get(0),
    )?;

    if has_other_open_card {
        // Park the task before marking this row `pending_gatekeeper` so
        // `operator_questions_task_override` cannot withdraw the newly queued
        // row if the task's `blocked_reason` transitions to
        // `awaiting_operator_answer`.
        ensure_open_card_task_parked_in_tx(conn, pending, &task.id, now)?;
        conn.execute(
            "UPDATE operator_questions
             SET status = 'pending_gatekeeper',
                 withdrawn_reason = NULL,
                 question_json = COALESCE(original_question_json, question_json),
                 gatekeeper_event_id = ?2
             WHERE id = ?1",
            params![oq_id, event.id],
        )?;
        return Ok(PassthroughCardOutcome {
            question_id: oq_id.to_owned(),
            opened_now: false,
        });
    }

    let updated = conn.execute(
        "UPDATE operator_questions
         SET status = 'open',
             withdrawn_reason = NULL,
             question_json = COALESCE(original_question_json, question_json),
             gatekeeper_event_id = ?2
         WHERE id = ?1",
        params![oq_id, event.id],
    )?;
    if updated != 1 {
        bail!(
            "failed to promote operator_questions row {} to open for gatekeeper event {}",
            oq_id,
            event.id
        );
    }
    conn.execute(
        "UPDATE gatekeeper_events SET result_question_id = ?2 WHERE id = ?1",
        params![event.id, oq_id],
    )?;
    let question_text = question_text_for_id(conn, oq_id)?;
    park_for_passthrough_card_in_tx(conn, &task.id, question_text.as_deref(), now)?;
    stage_task_board_change(pending, conn, &task.id)?;
    Ok(PassthroughCardOutcome {
        question_id: oq_id.to_owned(),
        opened_now: true,
    })
}

fn materialize_synthesized_card_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    task: &Task,
    now: &str,
) -> Result<PassthroughCardOutcome> {
    let question = synthesize_passthrough_question(conn, event, task)?;
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    let question_json = serde_json::to_string(&question)?;

    let has_open_card: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'
         )",
        [&task.id],
        |row| row.get(0),
    )?;

    if has_open_card {
        // Ensure the task is already parked before inserting the queued
        // `pending_gatekeeper` row so `operator_questions_task_override`
        // cannot withdraw it on a `blocked_reason` transition.
        ensure_open_card_task_parked_in_tx(conn, pending, &task.id, now)?;
    }

    let question_id = next_id("oq");
    let status = if has_open_card { "pending_gatekeeper" } else { "open" };
    let stuck_classification = if task.blocked_reason.is_some() || task.dispatch_failed_reason.is_some() {
        crate::stuck_report::classification(conn, task, None)?
    } else {
        "S8_operator_question".to_owned()
    };

    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
          status, withdrawn_reason, created_at, stuck_classification, gatekeeper_event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, NULL, ?7, ?8, ?9)",
        params![
            question_id,
            task.id,
            event.execution_id,
            event.proposal_id,
            question_json,
            status,
            now,
            stuck_classification,
            event.id,
        ],
    )?;

    if has_open_card {
        conn.execute(
            "UPDATE gatekeeper_events SET operator_question_id = ?2 WHERE id = ?1",
            params![event.id, question_id],
        )?;
        return Ok(PassthroughCardOutcome {
            question_id,
            opened_now: false,
        });
    }

    conn.execute(
        "UPDATE gatekeeper_events
         SET operator_question_id = ?2, result_question_id = ?2
         WHERE id = ?1",
        params![event.id, question_id],
    )?;
    park_for_passthrough_card_in_tx(conn, &task.id, Some(&question.text), now)?;
    stage_task_board_change(pending, conn, &task.id)?;
    Ok(PassthroughCardOutcome {
        question_id,
        opened_now: true,
    })
}

/// Strictly enforce the invariant that every `gatekeeper_events` row in
/// `state = 'passthrough'` yields a visible card on the board (or is queued
/// directly behind an already-open card on the same work item) with the task
/// parked at `blocked / awaiting_operator_answer`.
pub(crate) fn verify_passthrough_card_invariant_in_tx(
    conn: &Connection,
    event_id: &str,
    work_item_id: &str,
) -> Result<()> {
    let event_check: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT state, result_question_id FROM gatekeeper_events WHERE id = ?1",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((event_state, result_question_id)) = event_check else {
        tracing::error!(
            event_id,
            work_item_id,
            "passthrough invariant failed: event row missing"
        );
        bail!("passthrough invariant failed: gatekeeper event {event_id} missing");
    };
    if event_state != GatekeeperEventState::Passthrough.as_str() {
        tracing::error!(
            event_id,
            work_item_id,
            state = %event_state,
            "passthrough invariant failed: event is not in passthrough state"
        );
        bail!(
            "passthrough invariant failed: gatekeeper event {event_id} is in state `{event_state}`, expected `passthrough`"
        );
    }

    let task_check: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT status, blocked_reason, deleted_at FROM tasks WHERE id = ?1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((task_status, blocked_reason, deleted_at)) = task_check else {
        tracing::error!(event_id, work_item_id, "passthrough invariant failed: task missing");
        bail!("passthrough invariant failed: work item {work_item_id} missing for event {event_id}");
    };
    if deleted_at.is_some() || task_status != "blocked" || blocked_reason.as_deref() != Some("awaiting_operator_answer")
    {
        tracing::error!(
            event_id,
            work_item_id,
            task_status = %task_status,
            blocked_reason = ?blocked_reason,
            deleted = deleted_at.is_some(),
            "passthrough invariant failed: work item is not parked at blocked/awaiting_operator_answer"
        );
        bail!(
            "passthrough invariant failed for event {event_id}: work item {work_item_id} is {task_status}/{blocked_reason:?}, expected blocked/awaiting_operator_answer"
        );
    }

    let projected_card: Option<String> = conn
        .query_row(
            "SELECT view_json FROM open_operator_questions WHERE work_item_id = ?1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    if projected_card.is_none() {
        tracing::error!(
            event_id,
            work_item_id,
            "passthrough invariant failed: no card projected by open_operator_questions"
        );
        bail!(
            "passthrough invariant failed for event {event_id}: work item {work_item_id} has no visible card in open_operator_questions"
        );
    }

    let event_card: Option<(String, String)> = conn
        .query_row(
            "SELECT id, status FROM operator_questions
             WHERE gatekeeper_event_id = ?1
               AND status IN ('open', 'pending_gatekeeper')
             LIMIT 1",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match event_card {
        Some((oq_id, status)) if status == "open" => {
            if result_question_id.as_deref() != Some(oq_id.as_str()) {
                tracing::error!(
                    event_id,
                    work_item_id,
                    oq_id,
                    result_question_id = ?result_question_id,
                    "passthrough invariant failed: result_question_id does not match open card"
                );
                bail!(
                    "passthrough invariant failed for event {event_id}: result_question_id ({result_question_id:?}) != open card {oq_id}"
                );
            }
        }
        Some((_, status)) if status == "pending_gatekeeper" => {
            // Queued behind another open card on the same item; the item's open
            // card was already verified above via `open_operator_questions`.
        }
        _ => {
            tracing::error!(
                event_id,
                work_item_id,
                "passthrough invariant failed: event has neither an open nor queued operator_questions row"
            );
            bail!(
                "passthrough invariant failed for event {event_id}: no open or queued operator_questions row linked to gatekeeper_event_id"
            );
        }
    }

    Ok(())
}

fn park_for_passthrough_card_in_tx(
    conn: &Connection,
    work_item_id: &str,
    detail: Option<&str>,
    now: &str,
) -> Result<()> {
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
           AND status NOT IN ('done', 'archived')",
        params![work_item_id, detail, now],
    )?;
    Ok(())
}

fn ensure_open_card_task_parked_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    now: &str,
) -> Result<()> {
    let needs_park = query_task(conn, work_item_id)?.is_some_and(|task| {
        task.deleted_at.is_none()
            && !task.status.is_terminal()
            && !(task.status == TaskStatus::Blocked
                && task.blocked_reason.as_deref() == Some("awaiting_operator_answer"))
    });
    if needs_park {
        let open_text: Option<String> = conn
            .query_row(
                "SELECT json_extract(question_json, '$.text')
                 FROM operator_questions
                 WHERE work_item_id = ?1 AND status = 'open'
                 LIMIT 1",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        park_for_passthrough_card_in_tx(conn, work_item_id, open_text.as_deref(), now)?;
        stage_task_board_change(pending, conn, work_item_id)?;
    }
    Ok(())
}

fn question_text_for_id(conn: &Connection, oq_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT json_extract(question_json, '$.text') FROM operator_questions WHERE id = ?1",
            [oq_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

fn synthesize_passthrough_question(
    conn: &Connection,
    event: &GatekeeperEvent,
    task: &Task,
) -> Result<OperatorQuestion> {
    let extracted = extract_passthrough_reason(conn, event, task)?;
    let subject = resolve_subject(conn, task)?;

    let text = passthrough_headline(
        event.trigger_kind,
        extracted.requested_level.as_deref(),
        &extracted.reason,
    );

    let context_body = match (event.trigger_kind, extracted.requested_level.as_deref()) {
        (GatekeeperTriggerKind::EffortEscalation, Some(level)) => {
            format!(
                "Worker requested effort escalation to `{level}`.\n\n{}",
                extracted.reason
            )
        }
        _ => extracted.reason.clone(),
    };

    let mut detail_lines = Vec::new();
    let item_label = match task.short_id {
        Some(short_id) => format!("{} (#{short_id}, {})", task.name, task.id),
        None => format!("{} ({})", task.name, task.id),
    };
    detail_lines.push(format!("Work item: {item_label}"));
    match (subject.pr_number, subject.pr_url.as_deref()) {
        (Some(num), Some(url)) => detail_lines.push(format!("Pull request: #{num} ({url})")),
        (Some(num), None) => detail_lines.push(format!("Pull request: #{num}")),
        (None, Some(url)) => detail_lines.push(format!("Pull request: {url}")),
        (None, None) => {}
    }
    detail_lines.push(format!("Trigger: {}", event.trigger_kind));
    detail_lines.push(format!("Gatekeeper event: {}", event.id));
    detail_lines.push(format!("Execution: {}", event.execution_id));

    let explanation = format!(
        "Context:\n{context_body}\n\n\
         {PASSTHROUGH_CHOICE_UNBLOCK}:\n\
         Record optional guidance in the brief and restart work on this item.\n\n\
         {PASSTHROUGH_CHOICE_LINK_PREREQUISITE}:\n\
         Wait for another open work item or pull request to finish before resuming this item.\n\n\
         {PASSTHROUGH_CHOICE_PARK}:\n\
         Pause this item on the board without restarting it yet.\n\n\
         {PASSTHROUGH_CHOICE_CANCEL}:\n\
         Archive this item so no more work runs on it.\n\n\
         Recommendation:\n\
         Review the worker's blocker above, then unblock with guidance, link a prerequisite, park, or cancel.\n\n\
         Details:\n{}",
        detail_lines.join("\n")
    );

    let answer_type = OperatorAnswerType::multiple_choice_with_subject(
        vec![
            OperatorChoiceOption::resume(PASSTHROUGH_CHOICE_UNBLOCK),
            OperatorChoiceOption::link_prerequisite(PASSTHROUGH_CHOICE_LINK_PREREQUISITE),
            OperatorChoiceOption::park(PASSTHROUGH_CHOICE_PARK),
            OperatorChoiceOption::archive(PASSTHROUGH_CHOICE_CANCEL),
        ],
        Some(subject),
    );

    Ok(OperatorQuestion {
        text,
        answer_type,
        explanation,
    })
}

fn passthrough_headline(trigger_kind: GatekeeperTriggerKind, requested_level: Option<&str>, reason: &str) -> String {
    let prefix = match trigger_kind {
        GatekeeperTriggerKind::EffortEscalation => match requested_level {
            Some(level) => format!("Worker requested effort escalation ({level}): "),
            None => "Worker requested effort escalation: ".to_owned(),
        },
        GatekeeperTriggerKind::LiveBlocked | GatekeeperTriggerKind::DeclaredBlocked => "Worker blocked: ".to_owned(),
        _ => "Worker needs a decision: ".to_owned(),
    };
    let single_line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut headline = format!("{prefix}{single_line}");
    if headline.chars().count() > 480 {
        headline = headline.chars().take(479).collect();
        headline.push('…');
    }
    headline
}

struct ExtractedReason {
    reason: String,
    requested_level: Option<String>,
}

fn extract_passthrough_reason(conn: &Connection, event: &GatekeeperEvent, task: &Task) -> Result<ExtractedReason> {
    let mut reason: Option<String> = None;
    let mut requested_level: Option<String> = None;

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.original_payload_json) {
        requested_level = value
            .get("requested_level")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        for key in ["diagnostic", "reason", "summary"] {
            if let Some(text) = value.get(key).and_then(serde_json::Value::as_str)
                && !text.trim().is_empty()
            {
                reason = Some(text.to_owned());
                break;
            }
        }
        if reason.is_none()
            && let Some(marker_line) = value.get("marker_line").and_then(serde_json::Value::as_str)
            && !marker_line.trim().is_empty()
        {
            if requested_level.is_none() {
                requested_level = extract_marker_field(marker_line, "requested_level=");
            }
            reason = Some(extract_marker_quoted_reason(marker_line).unwrap_or_else(|| marker_line.trim().to_owned()));
        }
    }

    if reason.is_none()
        && let Some(proposal_id) = event.proposal_id.as_deref()
    {
        let proposal_text: Option<String> = conn
            .query_row(
                "SELECT COALESCE(
                     NULLIF(json_extract(payload_json, '$.summary'), ''),
                     NULLIF(json_extract(payload_json, '$.reason'), '')
                 )
                 FROM worker_proposals WHERE id = ?1",
                [proposal_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(text) = proposal_text
            && !text.trim().is_empty()
        {
            reason = Some(text);
        }
    }

    if reason.is_none()
        && let Some(detail) = task.blocked_detail.as_deref()
        && !detail.trim().is_empty()
    {
        reason = Some(detail.to_owned());
    }

    if reason.is_none() {
        let raw = event.original_payload_json.trim();
        if !raw.is_empty() && raw != "{}" {
            reason = Some(raw.to_owned());
        }
    }

    let reason = reason.unwrap_or_else(|| "Worker reported a blocker with no summary text.".to_owned());
    Ok(ExtractedReason {
        reason,
        requested_level,
    })
}

fn extract_marker_quoted_reason(marker_line: &str) -> Option<String> {
    boss_engine_utils::quoted_field::extract_quoted(marker_line, "reason")
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_owned)
}

fn extract_marker_field(marker_line: &str, key_eq: &str) -> Option<String> {
    let (_, after) = marker_line.split_once(key_eq)?;
    let value = after.split_whitespace().next()?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn resolve_subject(conn: &Connection, task: &Task) -> Result<OperatorQuestionSubject> {
    let own_pr = task
        .pr_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let root = if own_pr.is_none() && task.parent_task_id.is_some() {
        get_chain_root_task(conn, &task.id)?
    } else {
        None
    };
    let pr_url = own_pr.or_else(|| {
        root.as_ref()
            .and_then(|r| r.pr_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let pr_number = pr_url
        .as_deref()
        .and_then(stored_pr_number)
        .or(task.origin_pr_number)
        .or_else(|| root.as_ref().and_then(|r| r.origin_pr_number));
    let work_item_name = (!task.name.trim().is_empty()).then(|| task.name.trim().to_owned());
    Ok(OperatorQuestionSubject {
        pr_number,
        pr_url,
        work_item_id: Some(task.id.clone()),
        work_item_name,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Startup backfill: find every non-deleted work item currently blocked by
    /// its latest passed-through `gatekeeper_events` row that has no visible
    /// card (and whose passthrough was not already answered or dismissed), and
    /// materialize an actionable card for it.
    pub fn backfill_passthrough_cards_on_startup(&self) -> Result<Vec<GatekeeperPromotionSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidate_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT ge.id
                 FROM gatekeeper_events ge
                 JOIN tasks t ON t.id = ge.work_item_id
                 WHERE ge.state = 'passthrough'
                   AND t.deleted_at IS NULL
                   AND t.status = 'blocked'
                   AND COALESCE(t.blocked_reason, 'worker_failed') IN (
                       'worker_failed', 'awaiting_gatekeeper', 'awaiting_operator_answer'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM operator_questions oq
                       WHERE oq.work_item_id = t.id
                         AND oq.status IN ('open', 'pending_gatekeeper')
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM operator_questions oq
                       WHERE oq.gatekeeper_event_id = ge.id
                         AND NOT (oq.status = 'withdrawn' AND oq.withdrawn_reason IN ('task_not_parkable', 'status_edited', 'reason_edited'))
                   )
                   AND ge.id = (
                       SELECT latest.id
                       FROM gatekeeper_events latest
                       WHERE latest.work_item_id = t.id
                       ORDER BY CAST(latest.created_at AS INTEGER) DESC, latest.id DESC
                       LIMIT 1
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM work_executions newer
                       WHERE newer.work_item_id = t.id
                         AND newer.id != ge.execution_id
                         AND newer.started_at IS NOT NULL
                         AND CAST(newer.created_at AS INTEGER) > CAST(ge.created_at AS INTEGER)
                   )
                 ORDER BY CAST(ge.created_at AS INTEGER) ASC, ge.id ASC",
            )?;
            collect_rows(stmt.query_map([], |row| row.get(0))?)?
        };
        if candidate_ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let mut backfilled = Vec::with_capacity(candidate_ids.len());
        for event_id in candidate_ids {
            let Some((event, outcome)) = isolate_card_event(&tx, &mut pending, &event_id, |event_pending| {
                let event = tx
                    .query_row(
                        &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
                        [&event_id],
                        map_gatekeeper_event,
                    )
                    .with_context(|| format!("backfill candidate gatekeeper event {event_id} vanished"))?;
                let outcome = materialize_passthrough_card_in_tx(&tx, event_pending, &event, &now)?;
                Ok((event, outcome))
            })?
            else {
                continue;
            };
            backfilled.push(
                GatekeeperPromotionSummary::builder()
                    .event_id(event.id)
                    .work_item_id(event.work_item_id)
                    .product_id(event.product_id)
                    .trigger_kind(event.trigger_kind)
                    .prior_state(GatekeeperEventState::Passthrough)
                    .disposition(
                        event
                            .disposition
                            .unwrap_or(GatekeeperDisposition::PassthroughUnavailable),
                    )
                    .operator_question_id(outcome.question_id)
                    .maybe_coordinator_spawn_token(event.coordinator_spawn_token)
                    .build(),
            );
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(backfilled)
    }
}

/// A malformed historical event must not roll back healthy cards or publish
/// side effects from its failed attempt.
pub(crate) fn isolate_card_event<T>(
    conn: &Connection,
    pending: &mut PendingEvents,
    event_id: &str,
    materialize: impl FnOnce(&mut PendingEvents) -> Result<T>,
) -> Result<Option<T>> {
    conn.execute_batch("SAVEPOINT passthrough_card_event")?;
    let mut event_pending = PendingEvents::new();
    match materialize(&mut event_pending) {
        Ok(value) => {
            conn.execute_batch("RELEASE passthrough_card_event")?;
            pending.append(event_pending);
            Ok(Some(value))
        }
        Err(error) => {
            conn.execute_batch("ROLLBACK TO passthrough_card_event; RELEASE passthrough_card_event")?;
            tracing::error!(event_id, error = %format!("{error:#}"), "failed to materialize passthrough card; continuing batch");
            Ok(None)
        }
    }
}
