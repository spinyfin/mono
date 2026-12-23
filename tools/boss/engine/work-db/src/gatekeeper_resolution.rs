//! Resolution, immutable card bindings, digest and background-only notes.
use super::*;
use crate::gatekeeper_guard::{ACTOR, GatekeeperBinding, check_autostart, refuse, scoped_task};
use boss_protocol::{
    Attention, AttentionGroup, ChoiceDisposition, ChoiceDispositionEffect, GatekeeperActionKind as Kind,
    GatekeeperDigest, GatekeeperDisposition as Disposition, GatekeeperEventDetail, GatekeeperFollowupAction,
    GatekeeperRefusal as Refusal, GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType,
    OperatorQuestion, OperatorQuestionStatus,
};

/// Metadata key mirroring the `bg_coordinator_resume_answers` feature flag.
const RESUME_ANSWERS_METADATA_KEY: &str = "bg_coordinator_resume_answers";

/// Metadata key mirroring the `gatekeeper_closed_item_card_guard` feature flag.
const CLOSED_ITEM_CARD_GUARD_METADATA_KEY: &str = "gatekeeper_closed_item_card_guard";

/// Metadata key mirroring the `bg_coordinator_infra_ci_rerun` kill switch.
pub(crate) const INFRA_CI_RERUN_METADATA_KEY: &str = "bg_coordinator_infra_ci_rerun";

/// Metadata key mirroring the `bg_coordinator_workspace_retry` kill switch.
pub(crate) const WORKSPACE_RETRY_METADATA_KEY: &str = "bg_coordinator_workspace_retry";

/// Metadata key mirroring the `gatekeeper_over_limit_split_guard` kill switch.
pub(crate) const OVER_LIMIT_SPLIT_GUARD_METADATA_KEY: &str = "gatekeeper_over_limit_split_guard";
fn resume_answers_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [RESUME_ANSWERS_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() == Some("true"))
}

fn closed_item_card_guard_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [CLOSED_ITEM_CARD_GUARD_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    // Matches the flag's default-on value when no override has been mirrored yet.
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn infra_ci_rerun_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [INFRA_CI_RERUN_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn workspace_retry_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [WORKSPACE_RETRY_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn over_limit_split_guard_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [OVER_LIMIT_SPLIT_GUARD_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}
/// Whether a background-coordinator `--answer` on this card is still
/// human-only because of owner dispositions.
///
/// With `bg_coordinator_resume_answers` off, any card that *offers* a
/// non-resume option is refused (the behaviour introduced in mono#4252).
/// With the flag on, only the *chosen* option's effect class matters:
/// resume-type answers (rebase and fix, retry, continue) are allowed;
/// park, archive, discard, and remove-dependency stay refused.
fn owner_disposition_requires_human(
    conn: &Connection,
    answer_type: &OperatorAnswerType,
    answer: &OperatorAnswer,
) -> Result<bool> {
    if matches!(answer_type, OperatorAnswerType::YesNoWait { .. })
        && matches!(answer, OperatorAnswer::YesNo { value: false })
        && crate::human_prerequisite::enabled(conn)?
    {
        return Ok(true);
    }
    let OperatorAnswerType::MultipleChoice { options, .. } = answer_type else {
        return Ok(false);
    };
    if !resume_answers_enabled(conn)? {
        return Ok(options
            .iter()
            .any(|option| option.disposition != ChoiceDisposition::Resume));
    }
    Ok(match answer {
        OperatorAnswer::MultipleChoice { value } => answer_type
            .choice_disposition(value)
            .is_some_and(|disposition| disposition.effect() == ChoiceDispositionEffect::OwnerOnly),
        _ => false,
    })
}

/// Result of one background-coordinator follow-up triage action (`accept`,
/// `reject`, or `forward`) so the RPC handler can publish live attention-group
/// updates alongside the audited [`GatekeeperEventDetail`].
#[derive(Debug, Clone)]
pub struct FollowupTriageOutcome {
    pub detail: GatekeeperEventDetail,
    pub group: AttentionGroup,
    pub members: Vec<Attention>,
    pub created_task_id: Option<String>,
}

/// Result of resolving a gatekeeper event, carrying side-effect directives for
/// the async RPC handler (tearing down live workers cancelled by an enacted
/// split and kicking the scheduler when a newly created prerequisite is ready).
#[derive(Debug, Clone)]
pub struct GatekeeperResolveEffects {
    pub detail: GatekeeperEventDetail,
    pub release_execution_ids: Vec<String>,
    pub kick_scheduler: bool,
}

/// Count of background-coordinator items still waiting on the owner.
///
/// Includes:
/// - gatekeeper events still `queued` or `evaluating`
/// - fail-open owner artifacts, one per artifact (follow-up group, blocked
///   task, live-signal execution, forwarded question, or deferred-scope
///   review) while that artifact remains open, skipping artifacts already
///   counted as queued/evaluating
/// - open operator questions the coordinator forwarded, raised, or failed
///   open onto the board (`operator_questions.gatekeeper_event_id` set)
///
/// Excludes coordinator-resolved activity (answered, pushed back, re-briefed,
/// follow-up triage, effort, CI retry) and questions the owner already answered.
fn owner_pending_count(conn: &Connection, product_id: Option<&str>, work_item_id: Option<&str>) -> Result<u32> {
    let count: i64 = conn.query_row(
        "SELECT (
            SELECT COUNT(*) FROM gatekeeper_events e
             WHERE e.state IN ('queued', 'evaluating')
               AND (?1 IS NULL OR e.product_id = ?1)
               AND (?2 IS NULL
                    OR e.work_item_id = ?2
                    OR EXISTS (
                        SELECT 1 FROM gatekeeper_actions a
                        WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?2
                    ))
         ) + (
            SELECT COUNT(*) FROM operator_questions q
             INNER JOIN gatekeeper_events e ON e.id = q.gatekeeper_event_id
             WHERE (q.status = 'open' OR (e.state = 'passthrough' AND q.status = 'pending_gatekeeper'))
               AND e.state NOT IN ('queued', 'evaluating')
               AND (?1 IS NULL OR e.product_id = ?1)
               AND (?2 IS NULL
                    OR e.work_item_id = ?2
                    OR q.work_item_id = ?2
                    OR EXISTS (
                        SELECT 1 FROM gatekeeper_actions a
                        WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?2
                    ))
         ) + (
            SELECT COUNT(*) FROM (
                SELECT DISTINCT CASE e.trigger_kind
                    WHEN 'followup_proposals' THEN 'fu:' || json_extract(e.original_payload_json, '$.group_id')
                    WHEN 'declared_blocked' THEN 'db:' || e.work_item_id
                    WHEN 'live_blocked' THEN 'lv:' || e.execution_id || ':live_blocked'
                    WHEN 'effort_escalation' THEN 'lv:' || e.execution_id || ':effort_escalation'
                    WHEN 'operator_question' THEN 'oq:' || e.execution_id || ':' || COALESCE(e.operator_question_id, '')
                    WHEN 'unparkable_question' THEN 'oq:' || e.execution_id || ':' || COALESCE(e.operator_question_id, '')
                    WHEN 'deferred_scope' THEN 'ds:' || e.id
                    ELSE 'ev:' || e.id
                END AS artifact
                FROM gatekeeper_events e
                JOIN tasks t ON t.id = e.work_item_id
                WHERE e.state = 'passthrough'
                  AND (?1 IS NULL OR e.product_id = ?1)
                  AND (?2 IS NULL OR e.work_item_id = ?2 OR EXISTS (
                      SELECT 1 FROM gatekeeper_actions a
                      WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?2))
                  AND NOT EXISTS (SELECT 1 FROM operator_questions q
                      WHERE q.gatekeeper_event_id = e.id AND q.status IN ('open', 'pending_gatekeeper'))
                  AND (
                      (e.trigger_kind = 'followup_proposals' AND EXISTS (
                          SELECT 1 FROM attention_groups g JOIN attentions a ON a.group_id = g.id
                          WHERE g.id = json_extract(e.original_payload_json, '$.group_id')
                            AND g.state NOT IN ('actioned', 'dismissed') AND a.answer_state = 'open'))
                      OR (e.trigger_kind IN ('live_blocked', 'effort_escalation') AND EXISTS (
                          SELECT 1 FROM work_attention_items a WHERE a.execution_id = e.execution_id
                            AND a.status = 'open' AND a.kind = CASE e.trigger_kind
                                WHEN 'live_blocked' THEN 'worker_blocked' ELSE 'worker_escalation' END))
                      OR (e.trigger_kind = 'declared_blocked' AND t.deleted_at IS NULL AND t.status = 'blocked'
                          AND t.blocked_reason = 'worker_failed')
                      OR (e.trigger_kind IN ('operator_question', 'unparkable_question') AND EXISTS (
                          SELECT 1 FROM attention_groups g JOIN attentions a ON a.group_id = g.id
                          WHERE g.grouping_key = 'worker_question|' || e.execution_id || '|' || e.operator_question_id
                            AND g.state NOT IN ('actioned', 'dismissed') AND a.answer_state = 'open'))
                      OR (e.trigger_kind = 'deferred_scope' AND EXISTS (
                          SELECT 1 FROM deferred_scope_reviews r JOIN work_attention_items a ON a.work_item_id = r.task_id
                          WHERE r.event_id = e.id AND r.verdict IS NULL
                            AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
                            AND a.kind = 'deferred_scope_review_stalled' AND a.status = 'open'))
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM gatekeeper_events q
                      WHERE q.state IN ('queued', 'evaluating')
                        AND (?1 IS NULL OR q.product_id = ?1)
                        AND (?2 IS NULL
                             OR q.work_item_id = ?2
                             OR EXISTS (
                                 SELECT 1 FROM gatekeeper_actions a
                                 WHERE a.gatekeeper_event_id = q.id AND a.target_id = ?2
                             ))
                        AND (
                            (e.trigger_kind = 'followup_proposals' AND q.trigger_kind = 'followup_proposals'
                             AND json_extract(q.original_payload_json, '$.group_id')
                                 = json_extract(e.original_payload_json, '$.group_id'))
                            OR (e.trigger_kind = 'declared_blocked' AND q.trigger_kind = 'declared_blocked'
                                AND q.work_item_id = e.work_item_id)
                            OR (e.trigger_kind IN ('live_blocked', 'effort_escalation')
                                AND q.trigger_kind = e.trigger_kind AND q.execution_id = e.execution_id)
                            OR (e.trigger_kind IN ('operator_question', 'unparkable_question')
                                AND q.trigger_kind IN ('operator_question', 'unparkable_question')
                                AND q.execution_id = e.execution_id
                                AND q.operator_question_id IS e.operator_question_id)
                            OR (e.trigger_kind = 'deferred_scope' AND q.trigger_kind = 'deferred_scope'
                                AND q.id = e.id)
                        )
                  )
            )
         )",
        params![product_id, work_item_id],
        |row| row.get(0),
    )?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

fn followup_event_group_id(event: &boss_protocol::GatekeeperEvent) -> Result<String> {
    if event.trigger_kind != GatekeeperTriggerKind::FollowupProposals {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Follow-up proposal triage requires a followup_proposals gatekeeper event.",
        ));
    }
    serde_json::from_str::<serde_json::Value>(&event.original_payload_json)
        .ok()
        .and_then(|v| v.get("group_id").and_then(serde_json::Value::as_str).map(str::to_owned))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            refuse(
                Refusal::InvalidResolution,
                "Event payload is missing its followup group_id.",
            )
        })
}

fn pending_question(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
) -> Result<boss_protocol::OperatorQuestionRecord> {
    let id = event
        .operator_question_id
        .as_deref()
        .ok_or_else(|| refuse(Refusal::InvalidResolution, "This event has no pending question."))?;
    let record = conn.query_row(
        &format!("{} WHERE id = ?1", crate::mappers::OPERATOR_QUESTION_RECORD_SELECT),
        [id],
        crate::mappers::map_question,
    )?;
    if record.status != OperatorQuestionStatus::PendingGatekeeper
        || record.gatekeeper_event_id.as_deref() != Some(&event.id)
    {
        return Err(refuse(
            Refusal::HumanOnly,
            "Only this event's pending question may be resolved.",
        ));
    }
    let record = crate::finding_confirmation::refresh_scope_question_record(conn, record)?;
    let question = OperatorQuestion {
        text: record.question.text.clone(),
        explanation: record.question.explanation.clone(),
        answer_type: record.question.answer_type.clone(),
    };
    conn.execute(
        "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(&question)?],
    )?;
    Ok(record)
}

/// The coordinator's CLI sends one string. On a per-finding card read it as
/// either one choice (or bulk label) for every finding, or
/// `C1=<choice>;C2=<choice>`. Anything else is left for `check_answer` to
/// refuse.
fn per_finding_answer(answer_type: &OperatorAnswerType, answer: OperatorAnswer) -> OperatorAnswer {
    let (
        OperatorAnswerType::PerItemChoice {
            items,
            choices,
            bulk_labels,
            ..
        },
        OperatorAnswer::MultipleChoice { value },
    ) = (answer_type, &answer)
    else {
        return answer;
    };
    let for_all = choices.iter().find(|choice| *choice == value).or_else(|| {
        bulk_labels
            .iter()
            .position(|label| label == value)
            .and_then(|i| choices.get(i))
    });
    let selected = match for_all {
        Some(choice) => items.iter().map(|item| (item.id.clone(), choice.clone())).collect(),
        None => value
            .split(';')
            .filter_map(|part| part.split_once('='))
            .map(|(id, choice)| (id.trim().to_owned(), choice.trim().to_owned()))
            .collect::<std::collections::BTreeMap<_, _>>(),
    };
    if selected.is_empty() {
        return answer;
    }
    OperatorAnswer::PerItemChoice { choices: selected }
}

/// Whether `answer` accepts a deferral that no scheduled follow-up tracks.
fn drops_untracked_work(answer_type: &OperatorAnswerType, answer: &OperatorAnswer) -> bool {
    let untracked = |status: &boss_protocol::ScopeDeferralStatus| {
        status.records.is_empty() || !status.untracked_findings.is_empty()
    };
    match (answer_type, answer) {
        (OperatorAnswerType::PerItemChoice { items, .. }, OperatorAnswer::PerItemChoice { choices }) => {
            items.iter().any(|item| {
                choices
                    .get(&item.id)
                    .is_some_and(|c| crate::finding_confirmation::is_scope_confirm_answer(c))
                    && item.scope_deferral.as_deref().is_none_or(untracked)
            })
        }
        (_, OperatorAnswer::MultipleChoice { value }) => {
            crate::finding_confirmation::is_scope_confirm_answer(value)
                && answer_type.scope_deferral().is_some_and(untracked)
        }
        _ => false,
    }
}

pub(crate) fn publish_card(conn: &Connection, item: &str, text: &str, now: &str) -> Result<()> {
    let sql = if closed_item_card_guard_enabled(conn)? {
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
         updated_at = ?3, last_status_actor = ?4
         WHERE id = ?1 AND status NOT IN ('done', 'archived')"
    } else {
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
         updated_at = ?3, last_status_actor = ?4 WHERE id = ?1"
    };
    crate::task_status_audit::execute(conn, "gatekeeper_card", ACTOR, sql, params![item, text, now, ACTOR])?;
    Ok(())
}

fn item_is_closed_for_worker_card(conn: &Connection, item: &str) -> Result<bool> {
    Ok(query_task(conn, item)?
        .is_none_or(|task| task.deleted_at.is_some() || matches!(task.status, TaskStatus::Done | TaskStatus::Archived)))
}

fn item_has_unfinished_execution(conn: &Connection, item: &str) -> Result<bool> {
    let mut statement = conn.prepare("SELECT status FROM work_executions WHERE work_item_id = ?1")?;
    let statuses = statement.query_map([item], |row| row.get::<_, String>(0))?;
    for status in statuses {
        if !status?
            .parse::<ExecutionStatus>()
            .map_err(anyhow::Error::msg)?
            .is_terminal()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn withdraw_card_for_closed_item(conn: &Connection, question_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE operator_questions
         SET status = 'withdrawn', withdrawn_reason = 'item_closed'
         WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')",
        [question_id],
    )?;
    Ok(())
}

fn continuation_view(event: &boss_protocol::GatekeeperEvent, now: &str) -> boss_protocol::OperatorQuestionView {
    boss_protocol::OperatorQuestionView::builder()
        .id(format!("gk-continuation-{}", event.id))
        .text("Gatekeeper continuation")
        .answer_type(OperatorAnswerType::YesNo)
        .explanation("")
        .asked_at(now)
        .execution_id(&event.execution_id)
        .build()
}

fn ensure_gated_continuation(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    event: &boss_protocol::GatekeeperEvent,
    task: &Task,
    now: &str,
) -> Result<()> {
    if !parking::upkeep_eligible(tx, &task.id)? {
        return Ok(());
    }
    if task.kind == TaskKind::Revision {
        reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), task)?;
    } else {
        let view = continuation_view(event, now);
        crate::prerequisite_question::queue_gated_execution(tx, task, &view)?;
    }
    Ok(())
}

fn finish_dependency_gate(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    event: &boss_protocol::GatekeeperEvent,
    now: &str,
) -> Result<()> {
    if deps::gating_prereqs_for(tx, &event.work_item_id)?.is_empty() {
        return Err(refuse(
            Refusal::InvalidResolution,
            "The prerequisite no longer blocks the asking item.",
        ));
    }
    crate::task_status_audit::execute(tx, "gatekeeper_dependency", ACTOR,
        "UPDATE tasks SET blocked_reason = 'dependency', blocked_detail = NULL, autostart = 1,
         updated_at = ?2, last_status_actor = ?3 WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'",
        params![event.work_item_id, now, ACTOR])?;
    if let Some(task) = query_task(tx, &event.work_item_id)? {
        ensure_gated_continuation(tx, pending, event, &task, now)?;
    }
    Ok(())
}

fn has_succeeded_ci_retry_in_tx(conn: &Connection, event_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM gatekeeper_actions a
              WHERE a.gatekeeper_event_id = ?1
                AND a.action_kind = 'retry_ci_job'
                AND json_extract(a.detail_json, '$.status') = 'succeeded'
         ) AND NOT EXISTS (
             SELECT 1 FROM gatekeeper_actions a
              WHERE a.gatekeeper_event_id = ?1
                AND a.action_kind = 'retry_ci_job'
                AND COALESCE(json_extract(a.detail_json, '$.status'), 'pending') != 'succeeded'
                AND NOT EXISTS (
                    SELECT 1 FROM gatekeeper_actions b
                     WHERE b.gatekeeper_event_id = a.gatekeeper_event_id
                       AND b.action_kind = 'retry_ci_job'
                       AND b.rowid > a.rowid
                       AND json_extract(b.detail_json, '$.status') = 'succeeded'
                       AND LOWER(COALESCE(json_extract(b.detail_json, '$.pr_url'), ''))
                           = LOWER(COALESCE(json_extract(a.detail_json, '$.pr_url'), ''))
                       AND LOWER(COALESCE(json_extract(b.detail_json, '$.job_key'), ''))
                           = LOWER(COALESCE(json_extract(a.detail_json, '$.job_key'), ''))
                )
         )",
        [event_id],
        |row| row.get(0),
    )?)
}

fn ci_retry_matches_answer(
    answer_type: &OperatorAnswerType,
    answer: &OperatorAnswer,
    complete_on_yes: bool,
    has_ci_rerun_on_yes: bool,
) -> bool {
    if complete_on_yes || has_ci_rerun_on_yes || answer_type.file_count_bypass().is_some() {
        return false;
    }
    match (answer_type, answer) {
        (OperatorAnswerType::YesNo, OperatorAnswer::YesNo { value: true }) => true,
        (OperatorAnswerType::MultipleChoice { .. }, OperatorAnswer::MultipleChoice { value }) => answer_type
            .choice_disposition(value)
            .is_some_and(|disposition| disposition == ChoiceDisposition::RetryCi),
        _ => false,
    }
}

pub(crate) fn restored_autostart_after_ci_retry(conn: &Connection, task: &Task, execution_id: &str) -> Result<i64> {
    if !execution_id.is_empty() {
        if let Some(prior) = conn
            .query_row(
                "SELECT json_extract(state_json, '$.autostart')
                   FROM progression_question_prior_state
                  WHERE execution_id = ?1",
                [execution_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
        {
            return Ok(i64::from(prior != 0));
        }
        if query_execution(conn, execution_id)?.is_some_and(|exec| exec.kind == ExecutionKind::Progression)
            && let Some(prior) = crate::prerequisite_decisions::prior_value(conn, &task.id, "autostart")?
                .and_then(|v| v.parse::<i64>().ok())
        {
            return Ok(i64::from(prior != 0));
        }
    }
    Ok(i64::from(task.autostart))
}

fn finish_ci_retry_gate(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    event: &boss_protocol::GatekeeperEvent,
    now: &str,
) -> Result<()> {
    let task = query_task(tx, &event.work_item_id)?.context("retry item missing")?;
    let root_id = crate::chain_helpers::chain_root(tx, &task.id)?;
    let root = query_task(tx, &root_id)?.context("retry chain root missing")?;
    let pr_url = task
        .pr_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .or_else(|| root.pr_url.as_deref().map(str::trim).filter(|url| !url.is_empty()))
        .map(str::to_owned);
    let Some(pr_url) = pr_url else {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Resolving after a CI retry requires a PR on the item or its revision parent.",
        ));
    };
    let rerun_enabled = infra_ci_rerun_enabled(tx)?;
    if rerun_enabled {
        let autostart = restored_autostart_after_ci_retry(tx, &task, &event.execution_id)?;
        crate::task_status_audit::execute(
            tx,
            "gatekeeper_ci_retry",
            ACTOR,
            "UPDATE tasks
                SET status = 'in_review',
                    blocked_reason = NULL,
                    blocked_detail = NULL,
                    autostart = ?4,
                    updated_at = ?2,
                    last_status_actor = ?3
              WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'",
            params![event.work_item_id, now, ACTOR, autostart],
        )?;
        crate::gatekeeper_mutations::complete_ci_retry_return_to_review(
            tx,
            pending,
            &event.work_item_id,
            pr_url,
            "gatekeeper_ci_retry",
            ACTOR,
            now,
        )?;
    } else {
        crate::task_status_audit::execute(
            tx,
            "gatekeeper_ci_retry",
            ACTOR,
            "UPDATE tasks
                SET status = 'in_review',
                    blocked_reason = NULL,
                    blocked_detail = NULL,
                    updated_at = ?2,
                    last_status_actor = ?3
              WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'",
            params![event.work_item_id, now, ACTOR],
        )?;
    }
    Ok(())
}

fn bound_proposal_answer_actions(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
) -> Result<Vec<boss_protocol::AnswerAction>> {
    let proposal_id = match event.proposal_id.as_deref() {
        Some(id) => Some(id.to_owned()),
        None => match event.operator_question_id.as_deref() {
            Some(qid) => conn
                .query_row(
                    "SELECT proposal_id FROM operator_questions WHERE id = ?1",
                    [qid],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten(),
            None => None,
        },
    };
    if let Some(id) = proposal_id.as_deref()
        && let Some(payload) = conn
            .query_row("SELECT payload_json FROM worker_proposals WHERE id = ?1", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
    {
        return boss_protocol::run_done_answer_actions(&payload).map_err(anyhow::Error::msg);
    }
    Ok(Vec::new())
}

fn has_bound_proposal_answer_actions(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<bool> {
    Ok(!bound_proposal_answer_actions(conn, event)?.is_empty())
}

/// True when the proposal binds any `--on-answer` action other than `start` on
/// `event.work_item_id`. A retry-workspace resolution performs that start, so
/// cards whose only bound actions start this item may be withdrawn while all
/// other bound actions remain human-only.
fn has_non_self_start_bound_actions(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<bool> {
    for bound in bound_proposal_answer_actions(conn, event)? {
        match bound.action {
            boss_protocol::OwnerAction::Start { ref item } => {
                let resolved = crate::progression_verbs::resolve_target(conn, item).ok();
                if resolved.as_deref() != Some(event.work_item_id.as_str()) {
                    return Ok(true);
                }
            }
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// True when engine state records a pre-start spawn failure on `workspace_id`
/// for `execution_id` belonging to `work_item_id`.
fn has_pre_start_spawn_failure_on_workspace(
    conn: &Connection,
    work_item_id: &str,
    execution_id: Option<&str>,
    workspace_id: &str,
) -> Result<bool> {
    let Some(exec_id) = execution_id else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1
               FROM work_executions e
               JOIN tasks t ON t.id = e.work_item_id
              WHERE e.id = ?1
                AND e.work_item_id = ?2
                AND e.kind <> 'progression'
                AND e.status = 'failed'
                AND EXISTS (
                    SELECT 1 FROM work_runs r
                     WHERE r.execution_id = e.id
                       AND r.cube_workspace_id = ?3
                       AND r.status = 'failed'
                )
                AND (
                    e.pre_start_failure_count > 0
                    OR e.launch_failed != 0
                    OR EXISTS (
                        SELECT 1 FROM work_attention_items a
                         WHERE a.execution_id = e.id
                           AND a.kind = 'pane_spawn_failed'
                    )
                    OR (t.dispatch_failed_reason = 'pane_spawn_failed' AND e.status = 'failed')
                )
         )",
        params![exec_id, work_item_id, workspace_id],
        |row| row.get(0),
    )?)
}

fn withdraw_unbound_question(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<()> {
    withdraw_pending_question(conn, event, false, false)
}

/// [`withdraw_unbound_question`] for a card that `raise-card` is replacing,
/// which may also retire a card offering an option that can no longer be
/// performed: `Forward` refuses such a card, so this is its only way out.
fn withdraw_replaced_question(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<()> {
    withdraw_pending_question(conn, event, true, false)
}

/// Refuse, before a human gate is created, a pending question that the
/// answer-less resolution behind that gate could not close. Events without a
/// question pass.
pub(crate) fn ensure_human_gate_can_close_question(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
) -> Result<()> {
    if crate::gatekeeper_human_gate::question_guard_enabled(conn)? {
        crate::gatekeeper_guard::ensure_autonomous_resolution_allowed(conn, event)?;
    }
    replaceable_question(conn, event, false, true).map(drop)
}

fn refused_card_option(conn: &Connection, item: &str, answer_type: &OperatorAnswerType) -> Result<Option<String>> {
    let task = query_task(conn, item)?.context("asking item missing")?;
    crate::operator_disposition::first_refused_option(conn, &task, answer_type, |_| true)
}

/// The event's pending question, if a prerequisite may replace it. A
/// `yes_no_wait` question declares the same wait a human gate enforces, so it
/// is replaceable when `human_gate` is set; raise-card replacement and
/// declared-incomplete cards keep the other replaceable reasons.
fn replaceable_question(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    replacing: bool,
    human_gate: bool,
) -> Result<Option<boss_protocol::OperatorQuestionRecord>> {
    if event.operator_question_id.is_none() {
        return Ok(None);
    }
    let record = pending_question(conn, event)?;
    // A declared-incomplete card is the engine's fallback for a bare blocker:
    // while it is still pending, the coordinator's repairs may replace it.
    let replaceable = match &record.question.answer_type {
        OperatorAnswerType::YesNo => true,
        OperatorAnswerType::YesNoWait { .. } if human_gate => true,
        _ => {
            crate::declared_incomplete::is_decision(&record.question)
                || (replacing
                    && crate::operator_disposition::card_effect_guard_enabled(conn)?
                    && refused_card_option(conn, &event.work_item_id, &record.question.answer_type)?.is_some())
        }
    };
    if !replaceable || record.complete_item_on_yes || record.ci_rerun_on_yes.is_some() {
        return Err(refuse(
            Refusal::HumanOnly,
            "A card with bound answers must retain its original decision.",
        ));
    }
    if has_bound_proposal_answer_actions(conn, event)? {
        return Err(refuse(
            Refusal::HumanOnly,
            "Bound owner actions must retain their original card.",
        ));
    }
    Ok(Some(record))
}

fn withdraw_pending_question(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    replacing: bool,
    human_gate: bool,
) -> Result<()> {
    if let Some(record) = replaceable_question(conn, event, replacing, human_gate)? {
        conn.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'gatekeeper_replaced'
            WHERE id = ?1",
            [&record.question.id],
        )?;
    }
    Ok(())
}

fn withdraw_replaceable_question(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    human_gate: bool,
) -> Result<()> {
    withdraw_pending_question(conn, event, false, human_gate)
}

/// Withdraw a pending question when an audited `retry_ci_job` action in this
/// gatekeeper turn already performed the infrastructure CI re-run. Accepts
/// unbound Yes/No cards and MultipleChoice cards offering a `retry_ci` option,
/// while preserving owner-only and non-CI cards (file-count bypass,
/// complete-on-yes, bound `--on-answer` actions, per-finding review cards,
/// non-CI resume/product-choice cards, and cards offering only park/archive).
fn withdraw_question_after_ci_retry(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<()> {
    if !infra_ci_rerun_enabled(conn)? {
        return withdraw_unbound_question(conn, event);
    }
    if event.operator_question_id.is_none() {
        return Ok(());
    }
    let record = pending_question(conn, event)?;
    if record.complete_item_on_yes
        || record.ci_rerun_on_yes.is_some()
        || record.question.answer_type.file_count_bypass().is_some()
    {
        return Err(refuse(
            Refusal::HumanOnly,
            "A card with bound answers must retain its original decision.",
        ));
    }
    if has_bound_proposal_answer_actions(conn, event)? {
        return Err(refuse(
            Refusal::HumanOnly,
            "Bound owner actions must retain their original card.",
        ));
    }
    let withdrawable = match &record.question.answer_type {
        _ if crate::declared_incomplete::is_decision(&record.question) => true,
        OperatorAnswerType::YesNo => true,
        OperatorAnswerType::MultipleChoice { options, .. } => options
            .iter()
            .any(|option| option.disposition == ChoiceDisposition::RetryCi),
        _ => false,
    };
    if !withdrawable {
        return Err(refuse(
            Refusal::HumanOnly,
            "A card with bound answers must retain its original decision.",
        ));
    }
    conn.execute(
        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'gatekeeper_replaced'
        WHERE id = ?1",
        [&record.question.id],
    )?;
    conn.execute(
        "UPDATE operator_question_links
            SET status = 'withdrawn',
                withdrawn_reason = 'gatekeeper_replaced',
                resolved_at = strftime('%s', 'now')
          WHERE canonical_question_id = ?1 AND status = 'open'",
        [&record.question.id],
    )?;
    Ok(())
}

fn validate_ci_rerun_on_yes_in_tx(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    target_item_id: &str,
    spec: boss_protocol::CiRerunOnYes,
) -> Result<boss_protocol::CiRerunOnYes> {
    let job = spec.job.trim();
    if job.is_empty() {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Retry-CI-on-yes requires a specific non-empty CI check or job selector.",
        ));
    }
    let head_sha = spec.head_sha.trim();
    if head_sha.len() != 40 || !head_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Retry-CI-on-yes requires a full 40-character hex PR head commit SHA.",
        ));
    }
    let pr_url = if spec.pr_url.trim().is_empty() {
        crate::gatekeeper_mutations::pr_url_for_item_or_chain(conn, target_item_id)?.ok_or_else(|| {
            refuse(
                Refusal::InvalidResolution,
                "Retry-CI-on-yes requires a pull request on the item or its revision chain.",
            )
        })?
    } else {
        boss_github::pr_url::canonical_pr_url(spec.pr_url.trim()).ok_or_else(|| {
            refuse(
                Refusal::InvalidResolution,
                format!("Invalid pull request URL `{}` for retry-CI-on-yes.", spec.pr_url),
            )
        })?
    };
    crate::gatekeeper_mutations::check_ci_rerun_pr_scope_for_item(conn, event, target_item_id, &pr_url)?;
    let reason = spec.reason.map(|r| r.trim().to_owned()).filter(|r| !r.is_empty());
    Ok(boss_protocol::CiRerunOnYes {
        pr_url,
        head_sha: head_sha.to_owned(),
        job: job.to_owned(),
        reason,
    })
}

/// Metadata key storing explicitly cross-cutting background session notes.
pub const BG_COORDINATOR_NOTES_KEY: &str = "bg_coordinator.notes";

/// Maximum size in bytes of one event note or the session notes document.
pub const MAX_GATEKEEPER_NOTES_BYTES: usize = 8 * 1024;

impl WorkDb {
    pub fn gatekeeper_notes(&self) -> Result<String> {
        let conn = self.connect()?;
        crate::gatekeeper_notes::render(&conn, None, None)
    }

    /// Mirror `bg_coordinator_resume_answers` into the transactional read
    /// model. Missing metadata keeps the flag off (current forwarding behaviour).
    pub fn set_bg_coordinator_resume_answers(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![RESUME_ANSWERS_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Mirror `gatekeeper_closed_item_card_guard` into the transactional read
    /// model. Missing metadata keeps the flag on (default-on kill switch).
    pub fn set_gatekeeper_closed_item_card_guard(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![CLOSED_ITEM_CARD_GUARD_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Mirror `bg_coordinator_infra_ci_rerun` into the transactional read
    /// model. Missing metadata defaults to `true` (matching the default-on kill switch).
    pub fn set_bg_coordinator_infra_ci_rerun(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![INFRA_CI_RERUN_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Read the mirrored `bg_coordinator_infra_ci_rerun` kill switch from the
    /// transactional read model (defaults to `true` when absent).
    pub fn bg_coordinator_infra_ci_rerun_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        infra_ci_rerun_enabled(&conn)
    }

    /// Mirror `bg_coordinator_workspace_retry` into the transactional read
    /// model. Missing metadata defaults to `true` (matching the default-on kill switch).
    pub fn set_bg_coordinator_workspace_retry(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![WORKSPACE_RETRY_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Read the mirrored `bg_coordinator_workspace_retry` kill switch from the
    /// transactional read model (defaults to `true` when absent).
    pub fn bg_coordinator_workspace_retry_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        workspace_retry_enabled(&conn)
    }

    /// Cube workspace IDs excluded for `execution_id` (for example after a
    /// workspace-state `pane_spawn_failed` triage).
    pub fn excluded_workspaces_for_execution(&self, execution_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT workspace_id FROM execution_excluded_workspaces
              WHERE execution_id = ?1
              ORDER BY created_at ASC, workspace_id ASC",
        )?;
        collect_rows(stmt.query_map([execution_id], |row| row.get::<_, String>(0))?)
    }

    /// Mirror `gatekeeper_over_limit_split_guard` into the transactional read
    /// model. Missing metadata defaults to `true` (matching the default-on kill switch).
    pub fn set_gatekeeper_over_limit_split_guard(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![OVER_LIMIT_SPLIT_GUARD_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Read the mirrored `gatekeeper_over_limit_split_guard` kill switch from
    /// the transactional read model (defaults to `true` when absent).
    pub fn gatekeeper_over_limit_split_guard_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        over_limit_split_guard_enabled(&conn)
    }
    /// Whether resolving `binding` with `resolution` would take the CI-retry
    /// question-withdrawal path (used by the async handler to verify no
    /// current required CI check remains failed without a succeeded retry).
    pub fn is_ci_retry_withdrawal_candidate(
        &self,
        binding: &GatekeeperBinding,
        resolution: &GatekeeperResolution,
    ) -> Result<bool> {
        let conn = self.connect()?;
        if !infra_ci_rerun_enabled(&conn)? {
            return Ok(false);
        }
        let Ok(event) = crate::gatekeeper_guard::load_event(&conn, &binding.event_id) else {
            return Ok(false);
        };
        if event.trigger_kind == GatekeeperTriggerKind::FollowupProposals || event.trigger_kind.is_ci_judgement() {
            return Ok(false);
        }
        let has_any_retry: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
              WHERE gatekeeper_event_id = ?1 AND action_kind = 'retry_ci_job')",
            [&event.id],
            |row| row.get(0),
        )?;
        if !has_any_retry {
            return Ok(false);
        }
        match resolution {
            GatekeeperResolution::Answer { answer: None } => {
                let linked: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM work_item_dependencies d
                     JOIN tasks t ON t.id = d.prerequisite_id WHERE d.dependent_id = ?1 AND d.relation = 'blocks'
                     AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'cancelled')
                     AND EXISTS (SELECT 1 FROM gatekeeper_actions a WHERE a.gatekeeper_event_id = ?2
                         AND a.action_kind = 'add_dependency' AND a.target_id = ?1))",
                    params![event.work_item_id, event.id],
                    |row| row.get(0),
                )?;
                Ok(!linked)
            }
            GatekeeperResolution::Answer { answer: Some(answer) } => {
                let Some(id) = event.operator_question_id.as_deref() else {
                    return Ok(false);
                };
                let Some(record) = conn
                    .query_row(
                        &format!("{} WHERE id = ?1", crate::mappers::OPERATOR_QUESTION_RECORD_SELECT),
                        [id],
                        crate::mappers::map_question,
                    )
                    .optional()?
                else {
                    return Ok(false);
                };
                if record.status != OperatorQuestionStatus::PendingGatekeeper
                    || record.gatekeeper_event_id.as_deref() != Some(&event.id)
                {
                    return Ok(false);
                }
                Ok(ci_retry_matches_answer(
                    &record.question.answer_type,
                    answer,
                    record.complete_item_on_yes,
                    record.ci_rerun_on_yes.is_some(),
                ) && !has_bound_proposal_answer_actions(&conn, &event)?)
            }
            _ => Ok(false),
        }
    }

    pub fn gatekeeper_event_detail(&self, event_id: &str) -> Result<GatekeeperEventDetail> {
        let mut event = self
            .get_gatekeeper_event(event_id)?
            .context("gatekeeper event not found")?;
        // Session credentials are never part of the read surface.
        event.coordinator_spawn_token = None;
        event.subject = self
            .connect()?
            .query_row(
                "SELECT p.slug, t.short_id, t.name FROM tasks t
                 JOIN products p ON p.id = t.product_id
                 WHERE t.id = ?1 AND t.short_id IS NOT NULL",
                [&event.work_item_id],
                |row| {
                    Ok(boss_protocol::GatekeeperSubject {
                        product_slug: row.get(0)?,
                        short_id: row.get(1)?,
                        name: row.get(2)?,
                    })
                },
            )
            .optional()?;
        // Filing outcomes live in durable actions; terminal paths may have
        // replaced the coordinator summary, so compose the read view here.
        {
            let conn = self.connect()?;
            crate::gatekeeper_bugs::enrich_event_outcome(&conn, &mut event)?;
        }
        Ok(GatekeeperEventDetail {
            event,
            actions: self
                .list_gatekeeper_actions_for_event(event_id)?
                .into_iter()
                .filter_map(|mut action| {
                    if action.action_kind != Kind::WriteNotes {
                        return Some(action);
                    }
                    // Legacy rolling notes had no `scope` and could concern any item;
                    // hide them from event views while keeping their audit rows on disk.
                    // Event-scoped notes stay intact. Session-scoped notes keep their
                    // audit entry with `body` stripped so session content never renders
                    // on individual event views.
                    let mut detail: serde_json::Value = serde_json::from_str(&action.detail_json).ok()?;
                    match detail.get("scope").and_then(serde_json::Value::as_str) {
                        Some("event") => Some(action),
                        Some("session") => {
                            if let Some(obj) = detail.as_object_mut() {
                                obj.remove("body");
                            }
                            action.detail_json = detail.to_string();
                            Some(action)
                        }
                        _ => None,
                    }
                })
                .collect(),
        })
    }

    pub fn gatekeeper_digest(&self, product_id: Option<&str>, limit: u32) -> Result<GatekeeperDigest> {
        self.gatekeeper_digest_filtered(product_id, None, limit)
    }

    pub fn gatekeeper_digest_filtered(
        &self,
        product_id: Option<&str>,
        work_item_id: Option<&str>,
        limit: u32,
    ) -> Result<GatekeeperDigest> {
        let (ids, notes, owner_pending_count) = {
            let conn = self.connect()?;
            let mut statement = conn.prepare(
                "SELECT id FROM gatekeeper_events e
                 WHERE (?1 IS NULL OR e.product_id = ?1)
                   AND (?2 IS NULL
                        OR e.work_item_id = ?2
                        OR EXISTS (
                            SELECT 1 FROM gatekeeper_actions a
                            WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?2
                        ))
                 ORDER BY CAST(e.created_at AS INTEGER) DESC, e.id DESC
                 LIMIT ?3",
            )?;
            let ids = statement
                .query_map(params![product_id, work_item_id, limit.clamp(1, 100)], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let notes = crate::gatekeeper_notes::render(&conn, product_id, work_item_id)?;
            let owner_pending_count = owner_pending_count(&conn, product_id, work_item_id)?;
            (ids, notes, owner_pending_count)
        };
        let events = ids
            .iter()
            .map(|id| {
                let mut detail = self.gatekeeper_event_detail(id)?;
                if let Some(item) = work_item_id {
                    detail.actions.retain(|action| {
                        action.action_kind != Kind::WriteNotes
                            || (action.target_id == item && action.event_note_body().is_some())
                    });
                }
                Ok(detail)
            })
            .collect::<Result<Vec<_>>>()?;
        let evaluation_requeues = events
            .iter()
            .map(|detail| detail.event.evaluation_attempts)
            .fold(0u32, u32::saturating_add);
        Ok(GatekeeperDigest {
            events,
            evaluation_requeues,
            notes,
            owner_pending_count,
        })
    }

    pub fn write_gatekeeper_notes(
        &self,
        binding: &GatekeeperBinding,
        credential: &str,
        body: &str,
        session: bool,
    ) -> Result<()> {
        let credential_ok = !binding.spawn_token.is_empty()
            && boss_engine_utils::token::constant_time_eq(binding.spawn_token.as_bytes(), credential.as_bytes());
        if !credential_ok {
            return Err(refuse(Refusal::Scope, "Notes require the current session credential."));
        }
        let body = crate::gatekeeper_notes::scratchpad(body);
        if body.len() > MAX_GATEKEEPER_NOTES_BYTES {
            return Err(refuse(Refusal::Scope, "Notes are at most 8 KiB."));
        }
        self.gatekeeper_transaction(binding, |tx, _, event| {
            if event.trigger_kind.is_ci_judgement() {
                return Err(refuse(
                    Refusal::Scope,
                    "CI judgement turns allow only their single resolution action.",
                ));
            }
            if session {
                crate::gatekeeper_notes::record_sources(tx, &event.id, &body)?;
                tx.execute(
                    "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![BG_COORDINATOR_NOTES_KEY, body],
                )?;
            }
            Ok((
                (),
                Kind::WriteNotes,
                event.work_item_id.clone(),
                serde_json::json!({"body": body, "scope": if session { "session" } else { "event" }}),
            ))
        })
    }

    /// Triage one pending follow-up proposal (`atn_…` or `prp_…`) belonging to
    /// an evaluating `followup_proposals` gatekeeper event.
    ///
    /// - `Accept`: creates a parked (`autostart = false`) task/chore through
    ///   the shared batch-accept helper (`create_followup_task_for_member_in_tx`),
    ///   including duplicate detection, origin/proposal provenance, product/project
    ///   placement, unfinished-source gating, and effort/reasoning classification.
    /// - `Reject`: marks the attention member dismissed and stamps the
    ///   `worker_proposals` row `rejected` (`decided_by = 'coordinator'`) with
    ///   the recorded reason visible via `boss propose --list` / `followup-task --list`
    ///   and the attention group.
    /// - `Forward`: validates the rewritten card and raises it on a dedicated
    ///   parked decision-card item linked to the proposal so the human makes
    ///   the judgment call without disturbing the originating task.
    pub fn triage_followup_proposal(
        &self,
        binding: &GatekeeperBinding,
        member_id: &str,
        action: GatekeeperFollowupAction,
    ) -> Result<FollowupTriageOutcome> {
        let (group, members, created_task_id) = self.gatekeeper_transaction(binding, |tx, pending, event| {
            let group_id = followup_event_group_id(event)?;
            let group = crate::attentions::load_attention_group_in_tx(tx, &group_id)?
                .ok_or_else(|| refuse(Refusal::Scope, "The follow-up attention group no longer exists."))?;
            if group.kind != "followup" || matches!(group.state.as_str(), "actioned" | "dismissed") {
                return Err(refuse(
                    Refusal::InvalidResolution,
                    format!("Follow-up attention group {} is already {}.", group.id, group.state),
                ));
            }
            let members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
            let member = members
                .iter()
                .find(|m| m.id == member_id || m.source_proposal_id.as_deref() == Some(member_id))
                .cloned()
                .ok_or_else(|| {
                    refuse(
                        Refusal::Scope,
                        format!("Proposal `{member_id}` is not a member of follow-up group {}.", group.id),
                    )
                })?;
            if member.answer_state != "open" {
                return Err(refuse(
                    Refusal::InvalidResolution,
                    format!("Follow-up proposal `{member_id}` has already been decided ({}).", member.answer_state),
                ));
            }
            let origin = query_task(tx, &event.work_item_id)?
                .filter(|t| t.deleted_at.is_none())
                .ok_or_else(|| refuse(Refusal::Scope, "Originating work item is unavailable."))?;
            let now = now_string();

            match action {
                GatekeeperFollowupAction::Accept { mut overrides, reason, shape } => {
                    let normalized = crate::followup_shape::normalize(&member, &origin, &mut overrides, &shape)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let shape_summary = normalized.summary;
                    let reason = Some(format!("{}; {shape_summary}", reason.as_deref().unwrap_or("accepted")));
                    let routed = crate::bg_cross_product_target::route_followup_acceptance(
                        tx,
                        &event.product_id,
                        &mut overrides,
                    )?;
                    let unfinished_source = crate::attentions::resolve_unfinished_source_in_tx(
                        tx,
                        &origin,
                        self.pr_state_checker.as_ref(),
                    )?;
                    let (created, decision_reason) = crate::attentions::create_followup_task_for_member_in_tx(
                        tx,
                        crate::attentions::FollowupCreationContext {
                            origin: &origin, unfinished_source: unfinished_source.as_ref(), actor: ACTOR, provenance: Some(&event.id),
                        },
                        &member,
                        &overrides,
                        crate::attentions::FollowupAcceptMode::BackgroundCoordinator {
                            reason: reason.as_deref(),
                        },
                    )
                    .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'answered', answered_at = ?2, answer_actor = ?3
                         WHERE id = ?1",
                        params![member.id, now, ACTOR],
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        Some(&created),
                        None,
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    stage_task_board_change(pending, tx, &created.id)?;
                    let summary = format!(
                        "Accepted follow-up {:?} as {} (autostart off); {shape_summary}",
                        created.name,
                        created.short_label()
                    );
                    let detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "created_task_id": created.id,
                        "decision_reason": decision_reason,
                        "overrides": overrides,
                        "shape": shape,
                    });
                    let mut detail = detail;
                    if let Some(target) = routed.as_ref() {
                        crate::bg_cross_product_target::record_routed_target(
                            tx,
                            &event.id,
                            &event.work_item_id,
                            target,
                            &created.id,
                            &mut detail,
                        )?;
                    }
                    let created_id = created.id.clone();
                    Ok((
                        (updated_group, updated_members, Some(created_id.clone())),
                        Kind::CreateFollowup,
                        created_id,
                        detail,
                    ))
                }
                GatekeeperFollowupAction::Reject { reason } => {
                    let trimmed = reason.trim();
                    if trimmed.is_empty() || trimmed.len() > 4096 {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "Rejecting a follow-up proposal requires a non-empty reason (at most 4 KiB).",
                        ));
                    }
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'dismissed', answer = ?2, answered_at = ?3, answer_actor = ?4
                         WHERE id = ?1",
                        params![member.id, trimmed, now, ACTOR],
                    )?;
                    crate::proposals::mark_followup_proposal_decided_in_tx(
                        tx,
                        member.source_proposal_id.as_deref(),
                        None,
                        trimmed,
                        boss_protocol::ProposalDecider::Coordinator,
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        None,
                        Some(trimmed),
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    let label = member.proposed_name.as_deref().unwrap_or(&member.id);
                    let summary = format!("Rejected follow-up {label:?}: {trimmed}");
                    let target_id = member.source_proposal_id.clone().unwrap_or_else(|| member.id.clone());
                    let detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "reason": trimmed,
                    });
                    Ok((
                        (updated_group, updated_members, None),
                        Kind::RejectFollowupProposal,
                        target_id,
                        detail,
                    ))
                }
                GatekeeperFollowupAction::Forward { mut question, mut overrides, shape } => {
                    let normalized = crate::followup_shape::normalize(&member, &origin, &mut overrides, &shape)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let shape_summary = normalized.summary;
                    let shape_note = if normalized.work_kind == "project" {
                        format!("This work needs a project with a design seed and ordered PRs (estimated {} PRs and {} changed files; target {} files per PR). Yes keeps the project and its design seed in the backlog; No declines them.",
                            normalized.pr_count,
                            shape.estimated_file_count, shape.single_pr_file_target)
                    } else {
                        format!("This work fits one PR (estimated {} changed files); the recommended container is a {}.",
                            shape.estimated_file_count, normalized.work_kind)
                    };
                    question.explanation = question.explanation.replacen("Context:", &format!("Context:\n{shape_note}"), 1);
                    if overrides
                        .product_id
                        .as_deref()
                        .is_some_and(|pid| pid != event.product_id)
                    {
                        return Err(refuse(
                            Refusal::Scope,
                            "Forwarded follow-up cards must stay in the event's product.",
                        ));
                    }
                    boss_protocol::validate_gatekeeper_card(&question)
                        .map_err(|err| refuse(Refusal::InvalidResolution, err))?;
                    if !matches!(question.answer_type, OperatorAnswerType::YesNo) {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "A forwarded follow-up card must ask a yes/no decision.",
                        ));
                    }
                    let unfinished_source = crate::attentions::resolve_unfinished_source_in_tx(
                        tx, &origin, self.pr_state_checker.as_ref(),
                    )?;
                    let (card_task, _) = crate::attentions::create_followup_task_for_member_in_tx(
                        tx,
                        crate::attentions::FollowupCreationContext {
                            origin: &origin, unfinished_source: unfinished_source.as_ref(), actor: ACTOR, provenance: Some(&event.id),
                        },
                        &member,
                        &overrides,
                        crate::attentions::FollowupAcceptMode::BackgroundCoordinatorForwardCard,
                    )
                    .map_err(|err| refuse(Refusal::InvalidResolution, err.to_string()))?;
                    let question_id = next_id("oq");
                    tx.execute(
                        "INSERT INTO operator_questions
                         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
                         VALUES (?1, ?2, NULL, ?3, ?4, 'open', ?5, ?6, 0)",
                        params![
                            question_id,
                            card_task.id,
                            member.source_proposal_id,
                            serde_json::to_string(&question)?,
                            now,
                            event.id,
                        ],
                    )?;
                    tx.execute(
                        "UPDATE followup_materializations SET question_id = ?2 WHERE attention_id = ?1",
                        params![member.id, question_id],
                    )?;
                    publish_card(tx, &card_task.id, &question.text, &now)?;
                    let forward_marker = format!("forwarded_to_human:{question_id}");
                    tx.execute(
                        "UPDATE attentions
                         SET answer_state = 'skipped', answer = ?2, answered_at = ?3, answer_actor = ?4
                         WHERE id = ?1",
                        params![member.id, forward_marker, now, ACTOR],
                    )?;
                    let updated_group = crate::attentions::sync_followup_group_after_triage_in_tx(
                        tx,
                        &group.id,
                        None,
                        Some("forwarded_to_human"),
                        &now,
                    )?;
                    let updated_members = crate::attentions::load_group_members_in_tx(tx, &group.id)?;
                    stage_task_board_change(pending, tx, &card_task.id)?;
                    let summary = format!(
                        "Forwarded follow-up {:?} as human decision card ({question_id}); {shape_summary}",
                        card_task.name
                    );
                    let detail = serde_json::json!({
                        "summary": summary,
                        "group_id": group.id,
                        "attention_id": member.id,
                        "proposal_id": member.source_proposal_id,
                        "question_id": question_id,
                        "card_task_id": card_task.id,
                        "question": question,
                        "overrides": overrides,
                        "shape": shape,
                    });
                    let card_task_id = card_task.id.clone();
                    Ok((
                        (updated_group, updated_members, Some(card_task_id.clone())),
                        Kind::RaiseCard,
                        card_task_id,
                        detail,
                    ))
                }
            }
        })?;
        Ok(FollowupTriageOutcome {
            detail: self.gatekeeper_event_detail(&binding.event_id)?,
            group,
            members,
            created_task_id,
        })
    }

    pub fn resolve_structured_gatekeeper_event(
        &self,
        binding: &GatekeeperBinding,
        outcome: &boss_protocol::GatekeeperOutcome,
        resolution: GatekeeperResolution,
    ) -> Result<GatekeeperEventDetail> {
        self.resolve_structured_gatekeeper_event_with_effects(binding, outcome, resolution)
            .map(|effects| effects.detail)
    }

    pub fn resolve_structured_gatekeeper_event_with_effects(
        &self,
        binding: &GatekeeperBinding,
        outcome: &boss_protocol::GatekeeperOutcome,
        resolution: GatekeeperResolution,
    ) -> Result<GatekeeperResolveEffects> {
        outcome
            .validate()
            .map_err(|message| refuse(Refusal::InvalidResolution, message))?;
        if serde_json::to_vec(outcome)?.len() > 8192 {
            return Err(refuse(Refusal::InvalidResolution, "Outcome must be at most 8 KiB."));
        }
        self.resolve_gatekeeper_outcome(binding, &outcome.summary(), Some(outcome), resolution)
    }

    pub fn resolve_gatekeeper_event(
        &self,
        binding: &GatekeeperBinding,
        summary: &str,
        resolution: GatekeeperResolution,
    ) -> Result<GatekeeperEventDetail> {
        self.resolve_gatekeeper_outcome(binding, summary, None, resolution)
            .map(|effects| effects.detail)
    }

    fn resolve_gatekeeper_outcome(
        &self,
        binding: &GatekeeperBinding,
        summary: &str,
        outcome: Option<&boss_protocol::GatekeeperOutcome>,
        resolution: GatekeeperResolution,
    ) -> Result<GatekeeperResolveEffects> {
        if summary.trim().is_empty() || summary.len() > 8192 {
            return Err(refuse(
                Refusal::InvalidResolution,
                "A nonempty decision summary of at most 8 KiB is required.",
            ));
        }
        if crate::fleet_episodes::is_fleet_event(&binding.event_id) {
            return self.resolve_fleet_review(binding, summary, resolution);
        }
        // CI machinery records the coordinator's diagnostic reason, not the
        // decision, as its classification reason.
        let ci_reason = outcome
            .map(|o| o.reason.trim())
            .filter(|r| !r.is_empty())
            .unwrap_or(summary);
        let (release_execution_ids, kick_scheduler) = self.gatekeeper_transaction(binding, |tx, pending, event| {
            let mut summary = crate::gatekeeper_bugs::with_bug_outcomes(tx, &event.id, summary)?;
            let mut enriched_outcome = outcome.cloned();
            let now = now_string();
            let mut resolution_detail = serde_json::to_value(&resolution)?;
            if event.trigger_kind == GatekeeperTriggerKind::DeferredScope {
                let (kind, target, detail) =
                    crate::deferred_scope_triage::resolve_in_tx(tx, pending, event, &summary, outcome, &resolution)?;
                return Ok(((Vec::new(), false), kind, target, detail));
            }
            if event.trigger_kind == GatekeeperTriggerKind::CandidateReview {
                let (kind, target, detail) =
                    crate::candidate_review::resolve_in_tx(tx, pending, event, &summary, outcome, &resolution)?;
                return Ok(((Vec::new(), false), kind, target, detail));
            }
            if event.trigger_kind == GatekeeperTriggerKind::ProjectPlanReview {
                let (kind, target, detail) =
                    crate::project_plans::resolve_project_plan_review_in_tx(
                        tx, pending, event, &summary, outcome, &resolution,
                    )?;
                return Ok(((Vec::new(), false), kind, target, detail));
            }
            if event.trigger_kind.is_ci_judgement() {
                let (disposition, result_question, kind, target) =
                    resolve_ci_judgement_in_tx(tx, pending, event, ci_reason, &resolution, &now)?;
                tx.execute(
                    "UPDATE gatekeeper_events SET state = 'resolved', disposition = ?2, decision_summary = ?3, result_question_id = ?4, resolved_at = ?5 WHERE id = ?1",
                    params![event.id, disposition.as_str(), summary.trim(), result_question, now],
                )?;
                return Ok((
                    (Vec::new(), false),
                    kind,
                    target,
                    serde_json::json!({"disposition": disposition, "summary": summary.trim(), "outcome": outcome, "resolution": resolution_detail}),
                ));
            }
            let is_split = matches!(resolution, GatekeeperResolution::EnactSplit { .. });
            let autonomous = matches!(
                resolution,
                GatekeeperResolution::Answer { .. }
                    | GatekeeperResolution::Rerun
                    | GatekeeperResolution::PushBack { .. }
                    | GatekeeperResolution::ReBrief { .. }
                    | GatekeeperResolution::RetryWorkspace { .. }
                    | GatekeeperResolution::EnactSplit { .. }
            );
            if autonomous && !is_split {
                crate::gatekeeper_guard::ensure_autonomous_resolution_allowed(tx, event)?;
            }
            if matches!(resolution, GatekeeperResolution::Forward { .. } | GatekeeperResolution::RaiseCard { .. })
                && crate::gatekeeper_human_gate::question_guard_enabled(tx)?
                && crate::gatekeeper_human_gate::has_human_gate_in_tx(tx, event)?
            {
                return Err(refuse(Refusal::InvalidResolution, "Resolve behind the existing human gate before offering another decision."));
            }
            if autonomous && !is_split && event.trigger_kind.is_live_signal() {
                let waiting: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM work_attention_items
                    WHERE execution_id = ?1 AND status = 'open' AND kind IN ('worker_blocked', 'worker_escalation'))",
                    [&event.execution_id], |row| row.get(0))?;
                if waiting { return Err(refuse(Refusal::InvalidResolution, "Deliver a worker probe before resolving a live blocker.")); }
            }
            let mut split_detail: Option<serde_json::Value> = None;
            let mut release_ids: Vec<String> = Vec::new();
            let mut kick = false;
            let (disposition, result_question, kind, target) = if event.trigger_kind == GatekeeperTriggerKind::FollowupProposals {
                if !matches!(resolution, GatekeeperResolution::Answer { answer: None }) {
                    return Err(refuse(
                        Refusal::InvalidResolution,
                        "Resolve a followup_proposals event with `--outcome answer` (without `--answer`) after triaging every pending proposal via `boss gatekeeper followup`.",
                    ));
                }
                let group_id = followup_event_group_id(event)?;
                let remaining_open: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM attentions WHERE group_id = ?1 AND answer_state = 'open'
                     AND id IN (SELECT json_extract(value, '$.attention_id') FROM json_each(?2, '$.proposals'))",
                    params![group_id, event.original_payload_json],
                    |row| row.get(0),
                )?;
                if remaining_open > 0 {
                    return Err(refuse(
                        Refusal::InvalidResolution,
                        format!(
                            "Follow-up group {group_id} still has {remaining_open} untriaged open proposal(s); accept, reject, or forward every proposal before resolving."
                        ),
                    ));
                }
                let raised_question_id: Option<String> = tx
                    .query_row(
                        "SELECT json_extract(detail_json, '$.question_id')
                         FROM gatekeeper_actions
                         WHERE gatekeeper_event_id = ?1 AND action_kind = 'raise_card'
                         ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC
                         LIMIT 1",
                        [&event.id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                let disposition = if raised_question_id.is_some() {
                    Disposition::RaisedCard
                } else {
                    Disposition::Answered
                };
                (disposition, raised_question_id, Kind::ResolveEvent, event.work_item_id.clone())
            } else {
                match resolution {
                GatekeeperResolution::Forward { text, explanation, retry_ci_on_yes } => {
                    let record = pending_question(tx, event)?;
                    let submitted_text = text.clone();
                    let submitted_explanation = explanation.clone();
                    let (text, mut explanation, immutable) = crate::declared_incomplete::apply_forward_text(
                        tx,
                        &event.work_item_id,
                        &record.question,
                        text,
                        explanation,
                        ci_reason,
                    )?;
                    let rewrites_enabled = crate::forwarded_question::rewrites_enabled(tx)?;
                    let mut answer_type = record.question.answer_type.clone();
                    let validated_ci_rerun = if let Some(spec) = retry_ci_on_yes {
                        let bound = bound_proposal_answer_actions(tx, event)?;
                        if record.complete_item_on_yes
                            || answer_type.file_count_bypass().is_some()
                            || !crate::ci_rerun_binding::can_bind_on_forward(tx, &answer_type, &bound)?
                        {
                            return Err(refuse(
                                Refusal::InvalidResolution,
                                "Retry-CI-on-yes can only be bound to an unbound yes/no decision card, or to a \
                                 multiple-choice card with exactly one `retry_ci` option that has no bound action \
                                 (`multiple_choice_ci_rerun` must be on).",
                            ));
                        }
                        Some(validate_ci_rerun_on_yes_in_tx(tx, event, &event.work_item_id, spec)?)
                    } else {
                        None
                    };
                    let probe_q = OperatorQuestion {
                        text: text.clone(),
                        explanation: explanation.clone(),
                        answer_type: answer_type.clone(),
                    };
                    if !immutable {
                        boss_protocol::validate_gatekeeper_card(&probe_q).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                        if over_limit_split_guard_enabled(tx)? {
                            let target_is_revision = query_task(tx, &event.work_item_id)?
                                .is_some_and(|task| task.kind == TaskKind::Revision);
                            let bound_actions = bound_proposal_answer_actions(tx, event)?;
                            boss_protocol::validate_gatekeeper_card_wired_effects(
                                &probe_q,
                                &boss_protocol::GatekeeperCardWiring {
                                    bound_actions: &bound_actions,
                                    complete_item_on_yes: record.complete_item_on_yes,
                                    is_raise_card: false,
                                    target_is_revision,
                                    has_gating_prerequisites: !deps::gating_prereqs_for(tx, &event.work_item_id)?.is_empty(),
                                },
                            )
                            .map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                        }
                    }
                    if crate::finding_confirmation::is_scope_confirmation_decision(&probe_q) {
                        let resolved = crate::finding_confirmation::resolve_scope_decision_question(
                            tx,
                            &event.work_item_id,
                            &event.execution_id,
                            &probe_q,
                        )?;
                        if rewrites_enabled {
                            let submitted_user_facing = format!(
                                "{submitted_text}\n{}",
                                boss_protocol::explanation_user_facing_text(&submitted_explanation)
                            );
                            let has_untracked_deferral = match &resolved.answer_type {
                                boss_protocol::OperatorAnswerType::MultipleChoice { scope_deferral, .. } => {
                                    scope_deferral.as_ref().is_some_and(|d| d.records.is_empty())
                                }
                                boss_protocol::OperatorAnswerType::PerItemChoice { items, .. } => items
                                    .iter()
                                    .any(|item| item.scope_deferral.as_ref().is_some_and(|d| d.records.is_empty())),
                                _ => false,
                            };
                            if has_untracked_deferral
                                && crate::finding_confirmation::claims_deferral_tracked(&submitted_user_facing)
                            {
                                return Err(refuse(
                                    Refusal::InvalidResolution,
                                    "No engine-created follow-up work item exists for this deferred scope; state plainly that no follow-up is filed.",
                                ));
                            }
                        }
                        if let Some(deferral) = resolved.answer_type.scope_deferral() {
                            if !rewrites_enabled {
                                let user_facing = format!(
                                    "{text}\n{}",
                                    boss_protocol::explanation_user_facing_text(&explanation)
                                );
                                if deferral.records.is_empty()
                                    && crate::finding_confirmation::claims_deferral_tracked(&user_facing)
                                {
                                    return Err(refuse(
                                        Refusal::InvalidResolution,
                                        "No engine-created follow-up work item exists for this deferred scope; state plainly that no follow-up is filed.",
                                    ));
                                }
                            }
                            if deferral.required_by_original_brief
                                && !explanation.contains("The original brief required this.")
                            {
                                explanation = crate::forwarded_question::with_required_scope_notice(&explanation);
                            }
                            answer_type = answer_type.with_scope_deferral(deferral.clone());
                        }
                    }
                    // Read-time forwarding overlays the persisted resolution, even after the
                    // rewrite switch is turned back on. So a card that stays as built records
                    // its stored prose when the submitted prose was not validated (switch off)
                    // or never replaces it (declared-incomplete). Per-item cards forwarded with
                    // the switch on project the coordinator's rewrite.
                    if immutable && (!rewrites_enabled || crate::declared_incomplete::is_decision(&record.question)) {
                        resolution_detail["text"] = text.clone().into();
                        resolution_detail["explanation"] = explanation.clone().into();
                    } else {
                        resolution_detail["text"] = submitted_text.clone().into();
                        resolution_detail["explanation"] = submitted_explanation.clone().into();
                    }
                    let question = OperatorQuestion { text, explanation, answer_type };
                    if closed_item_card_guard_enabled(tx)? && item_is_closed_for_worker_card(tx, &event.work_item_id)? {
                        withdraw_card_for_closed_item(tx, &record.question.id)?;
                        (Disposition::QuestionWithdrawn, None, Kind::ResolveEvent, event.work_item_id.clone())
                    } else {
                        // Options were checked when the worker filed the card;
                        // their targets may have changed since.
                        if !immutable
                            && crate::operator_disposition::card_effect_guard_enabled(tx)?
                            && let Some(reason) = refused_card_option(tx, &event.work_item_id, &question.answer_type)?
                        {
                            return Err(refuse(
                                Refusal::InvalidResolution,
                                format!(
                                    "This card offers an option the owner's answer could not perform: {reason}. Replace the card with `raise-card`, offering only options that work now."
                                ),
                            ));
                        }
                        // Patch text, explanation, and refreshed answer_type while keeping
                        // option keys, dispositions, proposal id, and on-answer actions intact.
                        let ci_rerun_json = validated_ci_rerun
                            .as_ref()
                            .map(serde_json::to_string)
                            .transpose()?;
                        tx.execute(
                            "UPDATE operator_questions
                                SET question_json = json_set(question_json, '$.text', ?2, '$.explanation', ?3, '$.answer_type', json(?4)),
                                    ci_rerun_json = COALESCE(?5, ci_rerun_json),
                                    status = 'open'
                              WHERE id = ?1 AND status = 'pending_gatekeeper'",
                            params![
                                record.question.id,
                                question.text,
                                question.explanation,
                                serde_json::to_string(&question.answer_type)?,
                                ci_rerun_json
                            ],
                        )?;
                        // The row's detail holds a declared-incomplete
                        // worker's explanation, which the card text would erase.
                        let detail = crate::declared_incomplete::is_decision(&record.question)
                            .then(|| query_task(tx, &event.work_item_id))
                            .transpose()?
                            .flatten()
                            .and_then(|task| task.blocked_detail);
                        publish_card(tx, &event.work_item_id, detail.as_deref().unwrap_or(&question.text), &now)?;
                        (Disposition::Forwarded, Some(record.question.id), Kind::ForwardCard, event.work_item_id.clone())
                    }
                }
                GatekeeperResolution::RaiseCard { on_item, question, complete_item_on_yes, retry_ci_on_yes } => {
                    let id = crate::revision_helpers::resolve_task_id_from_selector(tx, &on_item)?;
                    let task = scoped_task(tx, event, &id)?;
                    boss_protocol::validate_gatekeeper_card(&question).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    if !matches!(question.answer_type, OperatorAnswerType::YesNo | OperatorAnswerType::MultipleChoice { .. }) {
                        return Err(refuse(Refusal::InvalidResolution, "A new card must ask a yes/no or multiple-choice decision."));
                    }
                    let split_guard = over_limit_split_guard_enabled(tx)?;
                    if split_guard {
                        boss_protocol::validate_gatekeeper_card_wired_effects(
                            &question,
                            &boss_protocol::GatekeeperCardWiring {
                                bound_actions: &[],
                                complete_item_on_yes,
                                is_raise_card: true,
                                target_is_revision: task.kind == TaskKind::Revision,
                                has_gating_prerequisites: !deps::gating_prereqs_for(tx, &id)?.is_empty(),
                            },
                        )
                        .map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    }
                    if complete_item_on_yes && retry_ci_on_yes.is_some() {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "Complete-on-yes and retry-CI-on-yes cannot be combined on the same card.",
                        ));
                    }
                    let validated_ci_rerun = if let Some(spec) = retry_ci_on_yes {
                        if question.answer_type != OperatorAnswerType::YesNo {
                            return Err(refuse(
                                Refusal::InvalidResolution,
                                "Retry-CI-on-yes requires a yes/no card.",
                            ));
                        }
                        Some(validate_ci_rerun_on_yes_in_tx(tx, event, &id, spec)?)
                    } else {
                        None
                    };
                    if closed_item_card_guard_enabled(tx)? && item_is_closed_for_worker_card(tx, &id)? {
                        if let Some(pending_id) = event.operator_question_id.as_deref() {
                            withdraw_card_for_closed_item(tx, pending_id)?;
                        }
                        (Disposition::QuestionWithdrawn, None, Kind::ResolveEvent, id)
                    } else {
                    withdraw_replaced_question(tx, event)?;
                    if id != event.work_item_id {
                        check_autostart(tx, event, &id)?;
                        finish_dependency_gate(tx, pending, event, &now)?;
                    }
                    if complete_item_on_yes {
                        if question.answer_type != OperatorAnswerType::YesNo {
                            return Err(refuse(Refusal::InvalidResolution, "Complete-on-yes requires a yes/no card."));
                        }
                        crate::question_completion::validate_target(tx, &task)
                            .map_err(|e| refuse(Refusal::InvalidResolution, e.to_string()))?;
                    }
                    if split_guard && item_has_unfinished_execution(tx, &id)? {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "Cannot raise a decision card while the target item has a running or queued execution; defer to the active run (or stop it first).",
                        ));
                    }
                    let existing: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM operator_questions WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper'))", [&id], |row| row.get(0))?;
                    if existing { return Err(refuse(Refusal::HumanOnly, "The item already has a decision card.")); }
                    crate::operator_disposition::validate_gatekeeper_card_effects(tx, &task, &question)?
                        .map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    let question_id = next_id("oq");
                    let ci_rerun_json = validated_ci_rerun
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?;
                    tx.execute("INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes, ci_rerun_json)
                        VALUES (?1, ?2, NULL, NULL, ?3, 'open', ?4, ?5, ?6, ?7)", params![question_id, id, serde_json::to_string(&question)?, now, event.id, complete_item_on_yes, ci_rerun_json])?;
                    publish_card(tx, &id, &question.text, &now)?;
                    (Disposition::RaisedCard, Some(question_id), Kind::RaiseCard, id)
                    }
                }
                GatekeeperResolution::Answer { answer: None } => {
                    let linked: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM work_item_dependencies d
                        JOIN tasks t ON t.id = d.prerequisite_id WHERE d.dependent_id = ?1 AND d.relation = 'blocks'
                        AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'cancelled')
                        AND EXISTS (SELECT 1 FROM gatekeeper_actions a WHERE a.gatekeeper_event_id = ?2
                            AND a.action_kind = 'add_dependency' AND a.target_id = ?1))",
                        params![event.work_item_id, event.id], |row| row.get(0))?;
                    let retried_ci = has_succeeded_ci_retry_in_tx(tx, &event.id)?;
                    let repaired_self = crate::bg_repair_misfiled::repaired_event_item(tx, event)?;
                    if linked {
                        let human_gate = crate::gatekeeper_human_gate::has_human_gate_in_tx(tx, event)?;
                        withdraw_replaceable_question(tx, event, human_gate)?;
                        finish_dependency_gate(tx, pending, event, &now)?;
                    } else if crate::declared_incomplete::points_to_existing_question(tx, event)? {
                        withdraw_unbound_question(tx, event)?;
                        crate::declared_incomplete::restore_awaiting_answer(tx, &event.work_item_id, &now)?;
                    } else if retried_ci {
                        withdraw_question_after_ci_retry(tx, event)?;
                        finish_ci_retry_gate(tx, pending, event, &now)?;
                    } else if repaired_self {
                        // The repair already withdrew the event's question with
                        // `gatekeeper_replaced`; the old item is archived.
                    } else if over_limit_split_guard_enabled(tx)? && event.trigger_kind.is_live_signal() {
                        // The live-signal guard above already enforced that no open
                        // `worker_blocked` or `worker_escalation` attention remains on
                        // `event.execution_id`: either `auto_apply_effort_escalation`
                        // already applied and released the escalation (leaving a
                        // notify-only event the coordinator defers to the
                        // worker/auto-split path), or this turn probed the live worker
                        // / updated effort.
                        let handled_live_signal = event.trigger_kind == GatekeeperTriggerKind::EffortEscalation
                            || tx.query_row(
                                "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
                                  WHERE gatekeeper_event_id = ?1
                                    AND action_kind IN ('probe_live_worker', 'update_effort'))",
                                [&event.id],
                                |row| row.get(0),
                            )?;
                        if !handled_live_signal {
                            return Err(refuse(
                                Refusal::InvalidResolution,
                                "An answer is required unless an audited prerequisite link, CI job retry, or live-worker action handles the blocker.",
                            ));
                        }
                    } else {
                        return Err(refuse(
                            Refusal::InvalidResolution,
                            "An answer is required unless an audited prerequisite link or CI job retry handles the blocker.",
                        ));
                    }
                    (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::Answer { answer: Some(answer) } => {
                    let record = pending_question(tx, event)?;
                    if crate::declared_incomplete::is_decision(&record.question) {
                        return Err(refuse(Refusal::InvalidResolution, "Do not choose a declared-incomplete card's options: use rerun, park or forward, or answer without `--answer` after a prerequisite link or CI retry."));
                    }
                    let answer_type = &record.question.answer_type;
                    if infra_ci_rerun_enabled(tx)?
                        && has_succeeded_ci_retry_in_tx(tx, &event.id)?
                        && ci_retry_matches_answer(
                            answer_type,
                            &answer,
                            record.complete_item_on_yes,
                            record.ci_rerun_on_yes.is_some(),
                        )
                        && !has_bound_proposal_answer_actions(tx, event)?
                    {
                        withdraw_question_after_ci_retry(tx, event)?;
                        finish_ci_retry_gate(tx, pending, event, &now)?;
                        (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                    } else {
                    let scope_card = crate::finding_confirmation::is_pure_scope_confirmation_decision(&OperatorQuestion {
                        text: record.question.text.clone(),
                        explanation: record.question.explanation.clone(),
                        answer_type: answer_type.clone(),
                    });
                    let disposition_requires_human = owner_disposition_requires_human(tx, answer_type, &answer)?;
                    if answer_type.file_count_bypass().is_some()
                        || record.complete_item_on_yes
                        || record.ci_rerun_on_yes.is_some()
                        || (matches!(answer_type, OperatorAnswerType::PerItemChoice { .. }) && !scope_card)
                        || disposition_requires_human {
                        let wants_retry_ci = match &answer {
                            OperatorAnswer::MultipleChoice { value } => answer_type
                                .choice_disposition(value)
                                .is_some_and(|d| d == ChoiceDisposition::RetryCi),
                            _ => false,
                        };
                        let message = if disposition_requires_human && wants_retry_ci && infra_ci_rerun_enabled(tx)? {
                            "Bypasses and owner dispositions require the human. If this card recommends re-running \
                             infrastructure-failed CI checks on the PR, inspect the failing checks with `bossctl ci log` \
                             and trigger the re-run first with `bossctl ci retry --pr <pr> --reason \"...\"`, then resolve \
                             with `--outcome answer` (forward only when the failure is non-infrastructure or the per-head \
                             retry limit is exhausted)."
                        } else {
                            "Bypasses and owner dispositions require the human."
                        };
                        return Err(refuse(Refusal::HumanOnly, message));
                    }
                    if has_bound_proposal_answer_actions(tx, event)? {
                        return Err(refuse(Refusal::HumanOnly, "Bound owner actions require the human."));
                    }
                    let answer = per_finding_answer(answer_type, answer);
                    answer_type.check_answer(&answer).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    if drops_untracked_work(answer_type, &answer) {
                        return Err(refuse(
                            Refusal::HumanOnly,
                            "Dropping work with no follow-up requires the human (reject to fix in this PR, or forward to the human).",
                        ));
                    }
                    let task = query_task(tx, &event.work_item_id)?.context("asking item missing")?;
                    let existing_prereq_target = match (&answer, answer_type) {
                        (
                            boss_protocol::OperatorAnswer::YesNo { value: true },
                            OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. },
                        ) => match crate::prerequisite_link::explicit_owner(tx, &task, answer_type)? {
                            Some(owner) => Some(owner),
                            None => query_task(tx, work_item_id)?,
                        },
                        (
                            boss_protocol::OperatorAnswer::YesNo { value: true },
                            OperatorAnswerType::CreatePrerequisiteTask { name, .. },
                        ) => match crate::prerequisite_link::explicit_owner(tx, &task, answer_type)? {
                            Some(owner) => Some(owner),
                            None => crate::prerequisite_question::find_equivalent_open_task(tx, &task, name)?,
                        },
                        _ => None,
                    };
                    if let Some(ref prereq) = existing_prereq_target {
                        if prereq.deleted_at.is_some() || prereq.product_id != event.product_id {
                            return Err(refuse(
                                Refusal::Scope,
                                "The prerequisite target is outside the active event's product.",
                            ));
                        }
                        let edited_by_operator: bool = tx.query_row(
                            "SELECT EXISTS (SELECT 1 FROM gatekeeper_event_operator_edits WHERE gatekeeper_event_id = ?1 AND work_item_id = ?2)",
                            params![event.id, prereq.id],
                            |row| row.get(0),
                        )?;
                        if edited_by_operator {
                            return Err(refuse(
                                Refusal::SupersededByOperator,
                                "A human or interactive coordinator edit to the prerequisite target superseded this event.",
                            ));
                        }
                    }
                    tx.execute("UPDATE operator_questions SET status = 'answered', answer_json = ?2, answered_by = ?3, answered_at = ?4 WHERE id = ?1",
                        params![record.question.id, serde_json::to_string(&answer)?, ACTOR, now])?;
                    let answered_at = chrono::DateTime::from_timestamp(now.parse()?, 0).context("invalid answer time")?;
                    let disposition = match &answer {
                        OperatorAnswer::MultipleChoice { value } => answer_type.choice_disposition(value),
                        _ => None,
                    };
                    let ctx = crate::question_dedup::ItemAnswerContext::builder().pr_checker(self.pr_state_checker.as_ref())
                        .chosen(&answer).maybe_disposition(disposition).answered_at(answered_at).now(&now).actor(ACTOR).provenance(&event.id).decision_note(&summary)
                        .suppress_start(true).background_admission(true).is_canonical(true).build();
                    let mut effect = crate::question_dedup::apply_item_answer_in_tx(self, pending, tx,
                        crate::question_dedup::ItemAnswerTarget { task: &task, question: &record, proposal_id: event.proposal_id.as_deref().unwrap_or_default() }, &ctx)?;
                    if matches!(answer_type, OperatorAnswerType::YesNoWait { .. }) {
                        let linked_ctx = crate::question_dedup::ItemAnswerContext {
                            is_canonical: false,
                            existing_prerequisite_id: effect.prerequisite_work_item_id.as_deref(),
                            ..ctx.clone()
                        };
                        let linked = crate::question_dedup::apply_answer_to_linked_items_in_tx(
                            self, pending, tx, &record, &linked_ctx,
                        )?;
                        effect.merge(linked);
                    }
                    if let Some(prereq_id) = effect.prerequisite_work_item_id.as_deref()
                        && existing_prereq_target.as_ref().is_some_and(|t| t.id == prereq_id)
                    {
                        crate::gatekeeper::record_gatekeeper_action_in_tx(
                            tx,
                            &event.id,
                            Kind::AddDependency,
                            prereq_id,
                            &serde_json::json!({"dependent": event.work_item_id, "prerequisite": prereq_id, "via": "answer"}).to_string(),
                            &now,
                        )?;
                    }
                    for touched in effect.touched_work_item_ids {
                        if touched != event.work_item_id {
                            crate::gatekeeper::record_gatekeeper_action_in_tx(
                                tx,
                                &event.id,
                                Kind::ResolveEvent,
                                &touched,
                                &serde_json::json!({"via": "answer"}).to_string(),
                                &now,
                            )?;
                        }
                    }
                    (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                    }
                }
                GatekeeperResolution::Rerun | GatekeeperResolution::Park => {
                    let record = pending_question(tx, event)?;
                    let rerun = matches!(resolution, GatekeeperResolution::Rerun);
                    crate::declared_incomplete::resolve_coordinator_in_tx(tx, pending, event, &record.question, rerun)?;
                    kick = rerun;
                    (Disposition::Answered, None, if rerun { Kind::RestartWorker } else { Kind::ResolveEvent }, event.work_item_id.clone())
                }
                GatekeeperResolution::PushBack { feedback } => {
                    if feedback.trim().is_empty() { return Err(refuse(Refusal::InvalidResolution, "Push-back requires concrete feedback.")); }
                    let task = query_task(tx, &event.work_item_id)?.context("asking item missing")?;
                    let description = format!("{}\n\nCoordinator feedback:\n{}", task.description, feedback);
                    self.gatekeeper_rebrief_in_tx(tx, pending, event, description)?;
                    (Disposition::PushedBack, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::ReBrief { description } => {
                    self.gatekeeper_rebrief_in_tx(tx, pending, event, description)?;
                    (Disposition::ReBriefed, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::RetryWorkspace {
                    ref exclude_workspace_id,
                    ref reason,
                } => {
                    self.retry_workspace_in_tx(tx, pending, event, exclude_workspace_id, reason, &now)?;
                    (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::EnactSplit { plan } => {
                    if event.operator_question_id.is_some() {
                        let record = pending_question(tx, event)?;
                        if record.complete_item_on_yes
                            || matches!(record.question.answer_type, OperatorAnswerType::PerItemChoice { .. })
                            || has_bound_proposal_answer_actions(tx, event)?
                        {
                            return Err(refuse(
                                Refusal::HumanOnly,
                                "A card with bound owner actions, complete-on-yes, or per-item choices requires the human and cannot be replaced by an over-limit split.",
                            ));
                        }
                    }
                    let enacted = crate::prerequisite_question::enact_coordinator_over_limit_split_in_tx(
                        pending,
                        tx,
                        event,
                        &plan,
                        &now,
                    )?;
                    let mut action_lines = Vec::with_capacity(enacted.pieces.len() + 2);
                    for piece in &enacted.pieces {
                        let link = piece.markdown_link();
                        let verb = if piece.created { "Created" } else { "Linked existing" };
                        let line = match &piece.gated_on_name {
                            None => format!("{verb} prerequisite {link} and scheduled it for dispatch."),
                            Some(prev) => format!("{verb} prerequisite {link}, gated on `{prev}`."),
                        };
                        action_lines.push(line);
                    }
                    let last_name = enacted
                        .pieces
                        .last()
                        .map(|p| p.name.as_str())
                        .unwrap_or("prerequisite");
                    action_lines.push(format!(
                        "Parked {} behind `{last_name}`.",
                        enacted.original_markdown_link()
                    ));
                    if !enacted.retired_question_ids.is_empty() {
                        action_lines.push(format!(
                            "Retired earlier open question(s): {}.",
                            enacted.retired_question_ids.join(", ")
                        ));
                    }
                    if let Some(ref mut out) = enriched_outcome {
                        for line in &action_lines {
                            if !out.actions.iter().any(|existing| existing.contains(line)) {
                                out.actions.push(line.clone());
                            }
                        }
                        summary = crate::gatekeeper_bugs::with_bug_outcomes(tx, &event.id, &out.summary())?;
                    } else {
                        for line in &action_lines {
                            if !summary.contains(line) {
                                summary.push_str("\n- ");
                                summary.push_str(line);
                            }
                        }
                    }
                    release_ids = enacted.released_execution_ids;
                    kick = enacted.minted_prerequisite_execution;
                    split_detail = Some(serde_json::json!({
                        "projected_file_count": plan.projected_file_count,
                        "file_count_limit": plan.file_count_limit,
                        "created_or_linked_ids": enacted.pieces.iter().map(|p| &p.id).collect::<Vec<_>>(),
                        "retired_question_ids": enacted.retired_question_ids,
                    }));
                    (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::DeferredScope { .. }
                | GatekeeperResolution::CandidateReview { .. }
                | GatekeeperResolution::ProjectPlanReview { .. }
                | GatekeeperResolution::FleetEpisode { .. }
                | GatekeeperResolution::CiClassify { .. }
                | GatekeeperResolution::CiRefund { .. }
                | GatekeeperResolution::CiGrantExtraAttempt { .. } => {
                    return Err(refuse(
                        Refusal::InvalidResolution,
                        "This resolution outcome is only valid on its matching event kind.",
                    ));
                }
            }
            };
            tx.execute("UPDATE gatekeeper_events SET state = 'resolved', disposition = ?2, decision_summary = ?3, result_question_id = ?4, resolved_at = ?5 WHERE id = ?1",
                params![event.id, disposition.as_str(), summary.trim(), result_question, now])?;
            let mut detail_obj = serde_json::json!({
                "disposition": disposition,
                "summary": summary.trim(),
                "outcome": enriched_outcome,
                "resolution": resolution_detail,
            });
            if let Some(split) = split_detail {
                detail_obj["over_limit_split"] = split;
            }
            Ok(((release_ids, kick), kind, target, detail_obj))
        })?;
        Ok(GatekeeperResolveEffects {
            detail: self.gatekeeper_event_detail(&binding.event_id)?,
            release_execution_ids,
            kick_scheduler,
        })
    }

    fn gatekeeper_rebrief_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        event: &boss_protocol::GatekeeperEvent,
        description: String,
    ) -> Result<()> {
        if description.trim().is_empty() {
            return Err(refuse(Refusal::InvalidResolution, "A new brief must be nonempty."));
        }
        // Retire the pending question before clearing the gate. No owner
        // approval text is invented by a push-back or brief repair.
        withdraw_unbound_question(tx, event)?;
        self.update_task_in_tx(
            tx,
            pending,
            &event.work_item_id,
            WorkItemPatch::builder().description(description).build(),
            crate::task_status_audit::WriteAttribution {
                actor: ACTOR,
                provenance: Some(&event.id),
            },
        )?;
        let now = now_string();
        let resumed = crate::task_status_audit::execute(
            tx,
            "gatekeeper_rebrief",
            ACTOR,
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL, autostart = 1, last_status_actor = ?2, updated_at = ?3 WHERE id = ?1 AND blocked_reason = 'awaiting_gatekeeper'",
            params![event.work_item_id, ACTOR, now],
        )?;
        let Some(task) = query_task(tx, &event.work_item_id)? else {
            return Ok(());
        };
        if !parking::upkeep_eligible(tx, &task.id)? {
            return Ok(());
        }
        // A re-brief that lifts the hold is a recorded decision: re-open a
        // revision's retired spawning attempt so the reconciler queues the
        // retry on the parent PR's branch instead of settling the row straight
        // back to blocked.
        if resumed > 0 && task.kind == TaskKind::Revision {
            reopen_retired_spawning_attempt_after_decision(tx, &task)?;
        }
        if !deps::gating_prereqs_for(tx, &task.id)?.is_empty() {
            maybe_engine_block_dependent(pending, tx, &task.id, &now)?;
            let task = query_task(tx, &task.id).require("task", &task.id)?;
            ensure_gated_continuation(tx, pending, event, &task, &now)?;
            return Ok(());
        }
        if task.kind == TaskKind::Revision {
            if retired_spawning_attempt(tx, &task)?.is_none() {
                reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &task)?;
            }
        } else {
            let view = continuation_view(event, &now);
            crate::prerequisite_question::queue_ready_execution(tx, &task, &view)?;
        }
        Ok(())
    }

    fn retry_workspace_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        event: &boss_protocol::GatekeeperEvent,
        exclude_workspace_id: &str,
        reason: &str,
        now: &str,
    ) -> Result<()> {
        if !workspace_retry_enabled(tx)? {
            return Err(refuse(
                Refusal::HumanOnly,
                "Background workspace-retry resolution is disabled (`bg_coordinator_workspace_retry` is off).",
            ));
        }
        let exclude_ws = exclude_workspace_id.trim();
        let reason_trimmed = reason.trim();
        if exclude_ws.is_empty() {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Retry-workspace requires a non-empty --exclude-workspace.",
            ));
        }
        if reason_trimmed.is_empty() {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Retry-workspace requires a non-empty --reason.",
            ));
        }

        let prior_non_progression = query_latest_execution_for_work_item(tx, &event.work_item_id)?;
        let event_exec = (!event.execution_id.is_empty())
            .then(|| query_execution(tx, &event.execution_id))
            .transpose()?
            .flatten();
        let failed_exec_id = match event_exec.as_ref() {
            Some(exec) if exec.kind != ExecutionKind::Progression => Some(exec.id.as_str()),
            _ => prior_non_progression.as_ref().map(|exec| exec.id.as_str()),
        };
        if !has_pre_start_spawn_failure_on_workspace(tx, &event.work_item_id, failed_exec_id, exclude_ws)? {
            return Err(refuse(
                Refusal::InvalidResolution,
                format!(
                    "Retry-workspace requires a recorded pre-start spawn failure on workspace `{exclude_ws}` for this work item."
                ),
            ));
        }

        if event.operator_question_id.is_some() {
            let record = pending_question(tx, event)?;
            if record.complete_item_on_yes
                || record.ci_rerun_on_yes.is_some()
                || record.question.answer_type.file_count_bypass().is_some()
                || has_non_self_start_bound_actions(tx, event)?
            {
                return Err(refuse(
                    Refusal::HumanOnly,
                    "A card with bound answers must retain its original decision.",
                ));
            }
            match &record.question.answer_type {
                _ if crate::declared_incomplete::is_decision(&record.question) => {}
                OperatorAnswerType::YesNo => {}
                OperatorAnswerType::MultipleChoice { options, .. } => {
                    if options
                        .iter()
                        .any(|option| option.disposition.effect() == ChoiceDispositionEffect::OwnerOnly)
                    {
                        return Err(refuse(
                            Refusal::HumanOnly,
                            "Bypasses and owner dispositions require the human.",
                        ));
                    }
                }
                _ => {
                    return Err(refuse(
                        Refusal::HumanOnly,
                        "A card with bound answers must retain its original decision.",
                    ));
                }
            }
            tx.execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'gatekeeper_replaced'
                 WHERE id = ?1",
                [&record.question.id],
            )?;
        }

        let Some(task_before) = query_task(tx, &event.work_item_id)? else {
            return Err(refuse(Refusal::InvalidResolution, "Work item is missing."));
        };
        if task_before.deleted_at.is_some() || task_before.status.is_terminal() {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Cannot retry workspace on a closed or deleted work item.",
            ));
        }

        let resumed = crate::task_status_audit::execute(
            tx,
            "gatekeeper_retry_workspace",
            ACTOR,
            "UPDATE tasks
                SET status = CASE
                        WHEN status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper' THEN 'todo'
                        ELSE status
                    END,
                    blocked_reason = CASE
                        WHEN blocked_reason = 'awaiting_gatekeeper' THEN NULL
                        ELSE blocked_reason
                    END,
                    blocked_detail = CASE
                        WHEN blocked_reason = 'awaiting_gatekeeper' THEN NULL
                        ELSE blocked_detail
                    END,
                    dispatch_failed_reason = NULL,
                    dispatch_failed_error = NULL,
                    dispatch_failed_at = NULL,
                    autostart = 1,
                    last_status_actor = ?2,
                    updated_at = ?3
              WHERE id = ?1",
            params![event.work_item_id, ACTOR, now],
        )?;
        let Some(task) = query_task(tx, &event.work_item_id)? else {
            return Err(refuse(Refusal::InvalidResolution, "Work item is missing."));
        };
        if parking::upkeep_eligible(tx, &task.id)? {
            if resumed > 0 && task.kind == TaskKind::Revision {
                reopen_retired_spawning_attempt_after_decision(tx, &task)?;
            }
            if !deps::gating_prereqs_for(tx, &task.id)?.is_empty() {
                maybe_engine_block_dependent(pending, tx, &task.id, now)?;
                let task = query_task(tx, &task.id).require("task", &task.id)?;
                ensure_gated_continuation(tx, pending, event, &task, now)?;
            } else if task.kind == TaskKind::Revision {
                if retired_spawning_attempt(tx, &task)?.is_none() {
                    reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &task)?;
                }
            } else {
                crate::prerequisite_question::queue_continuation_for_execution(
                    tx,
                    &task,
                    &event.execution_id,
                    ExecutionStatus::Ready,
                )?;
            }
        }
        let Some(latest) = query_latest_execution_for_work_item(tx, &task.id)?.filter(|exec| {
            matches!(exec.status, ExecutionStatus::Ready | ExecutionStatus::WaitingDependency)
                && Some(exec.id.as_str()) != failed_exec_id
        }) else {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Retry-workspace could not queue a replacement execution for this work item (it may be closed, awaiting review, or missing a repository).",
            ));
        };
        for source_exec_id in [
            (!event.execution_id.is_empty()).then_some(event.execution_id.as_str()),
            prior_non_progression.as_ref().map(|exec| exec.id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if source_exec_id != latest.id {
                tx.execute(
                    "INSERT OR IGNORE INTO execution_excluded_workspaces (execution_id, workspace_id, created_at)
                     SELECT ?1, workspace_id, ?3 FROM execution_excluded_workspaces WHERE execution_id = ?2",
                    params![latest.id, source_exec_id, now],
                )?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO execution_excluded_workspaces (execution_id, workspace_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![latest.id, exclude_ws, now],
        )?;
        tx.execute(
            "UPDATE work_executions
                SET preferred_workspace_id = NULL,
                    allow_dirty = 0
              WHERE id = ?1
                AND preferred_workspace_id IN (
                    SELECT workspace_id FROM execution_excluded_workspaces WHERE execution_id = ?1
                )",
            [&latest.id],
        )?;

        let defect_title = format!("Workspace `{exclude_ws}` unusable for spawn");
        let exec_clause = failed_exec_id
            .map(|id| format!(" (execution `{id}`)"))
            .unwrap_or_default();
        let dispatch_clause = if latest.status == ExecutionStatus::WaitingDependency {
            format!(
                "Excluded `{exclude_ws}` on queued retry execution `{}` (waiting on prerequisites).",
                latest.id
            )
        } else {
            format!(
                "Excluded `{exclude_ws}` for the retried execution (`{}`) and queued a retry on a different workspace.",
                latest.id
            )
        };
        let defect_body = format!(
            "Worker spawn failed on workspace `{exclude_ws}`{exec_clause} due to workspace state: {reason_trimmed}\n\n\
             {dispatch_clause}"
        );
        let attention_kind = boss_engine_storage_values::attention_kinds::WORKSPACE_STATE_DEFECT_ATTENTION_KIND;
        if let Some(existing_id) = reraise_open_work_item_attention(tx, &event.work_item_id, attention_kind)? {
            let (existing_title, existing_body): (String, String) = tx.query_row(
                "SELECT title, body_markdown FROM work_attention_items WHERE id = ?1",
                [&existing_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let updated_title = if existing_title.contains(exclude_ws) {
                existing_title
            } else {
                format!("Multiple workspaces unusable for spawn (latest: `{exclude_ws}`)")
            };
            let updated_body = format!("{existing_body}\n\n---\n\n{defect_body}");
            tx.execute(
                "UPDATE work_attention_items SET title = ?2, body_markdown = ?3 WHERE id = ?1",
                params![existing_id, updated_title, updated_body],
            )?;
        } else {
            let attn_id = next_id("attn");
            tx.execute(
                "INSERT INTO work_attention_items (
                    id, execution_id, work_item_id, kind, status, title, body_markdown,
                    created_at, resolved_at, last_raised_at
                 ) VALUES (?1, NULL, ?2, ?3, 'open', ?4, ?5, ?6, NULL, ?6)",
                params![
                    attn_id,
                    event.work_item_id,
                    attention_kind,
                    defect_title,
                    defect_body,
                    now
                ],
            )?;
        }
        stage_task_board_change(pending, tx, &task.id)?;
        Ok(())
    }
}

fn resolve_ci_judgement_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    event: &boss_protocol::GatekeeperEvent,
    summary: &str,
    resolution: &GatekeeperResolution,
    now: &str,
) -> Result<(Disposition, Option<String>, Kind, String)> {
    use boss_protocol::{
        BG_COORDINATOR_CI_SIGNATURE, CiAmbiguousClassificationRequest, CiCoordinatorClassification,
        CiExhaustedBudgetRequest, CiFairTestJudgementRequest, GatekeeperTriggerKind,
    };

    let reason = summary.trim();
    match (event.trigger_kind, resolution) {
        (GatekeeperTriggerKind::CiAmbiguousClassification, GatekeeperResolution::CiClassify { classification }) => {
            let req: CiAmbiguousClassificationRequest = serde_json::from_str(&event.original_payload_json)
                .context("invalid ci_ambiguous_classification payload")?;
            match classification {
                CiCoordinatorClassification::Infrastructure => {
                    // Leave `ci_failure_classifications` unrecorded here so the
                    // next `ci_infra_triage` pass reserves `pending_retry`,
                    // calls Buildkite `retry_job`, and records `retried` /
                    // `retried_and_refunded` with `matched_signature = "bg_coordinator"`.
                }
                CiCoordinatorClassification::Code | CiCoordinatorClassification::Unclear => {
                    crate::ci_failure_classifications::insert_classification_in_tx(
                        tx,
                        crate::ci_failure_classifications::CiFailureClassificationInsertInput::builder()
                            .product_id(event.product_id.clone())
                            .work_item_id(event.work_item_id.clone())
                            .pr_url(req.pr_url.clone())
                            .head_sha(req.head_sha)
                            .check_name(req.check_name)
                            .maybe_build_id(req.build_id)
                            .job_id(req.job_id)
                            .maybe_host(req.host)
                            .verdict(classification.as_str())
                            .decision("dispatch_fix")
                            .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
                            .signal_label(reason)
                            .maybe_log_excerpt(req.log_excerpt)
                            .maybe_provider_url((!req.provider_url.is_empty()).then_some(req.provider_url))
                            .build(),
                    )?;
                    stage_task_board_change(pending, tx, &event.work_item_id)?;
                }
            }
            if !req.pr_url.is_empty() {
                pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url: req.pr_url });
            }
            Ok((
                Disposition::Judged,
                None,
                Kind::ClassifyCiFailure,
                event.work_item_id.clone(),
            ))
        }
        (GatekeeperTriggerKind::CiFairTestJudgement, GatekeeperResolution::CiRefund { refund }) => {
            let req: CiFairTestJudgementRequest =
                serde_json::from_str(&event.original_payload_json).context("invalid ci_fair_test_judgement payload")?;
            let refund_used =
                crate::ci_failure_classifications::coordinator_refund_used_in_tx(tx, &event.work_item_id, &req.pr_url)?;
            let actually_refunded = if *refund && !refund_used {
                crate::ci_failure_classifications::refund_ci_attempt_by_id_in_tx(
                    tx,
                    &event.work_item_id,
                    &req.attempt_id,
                    "coordinator_fair_test_refunded",
                    crate::ci_repair_outcomes::CiRepairExclusion::CoordinatorFairTestRefund,
                )?
            } else {
                false
            };
            let check_name = req
                .unclear_jobs
                .first()
                .map(|j| j.check_name.clone())
                .or_else(|| req.prior_failed_checks.first().cloned())
                .unwrap_or_else(|| "CI".to_owned());
            crate::ci_failure_classifications::insert_classification_in_tx(
                tx,
                crate::ci_failure_classifications::CiFailureClassificationInsertInput::builder()
                    .product_id(event.product_id.clone())
                    .work_item_id(event.work_item_id.clone())
                    .pr_url(req.pr_url.clone())
                    .head_sha(req.head_sha)
                    .check_name(check_name)
                    .job_id(format!("fair-test:{}", req.attempt_id))
                    .verdict("unclear")
                    .decision(if actually_refunded {
                        "attempt_refunded"
                    } else {
                        "attempt_not_refunded"
                    })
                    .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
                    .signal_label(reason)
                    .maybe_refunded_attempt_id(actually_refunded.then(|| req.attempt_id.clone()))
                    .build(),
            )?;
            stage_task_board_change(pending, tx, &event.work_item_id)?;
            if !req.pr_url.is_empty() {
                pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url: req.pr_url });
            }
            Ok((
                Disposition::Judged,
                None,
                Kind::RefundCiAttempt,
                event.work_item_id.clone(),
            ))
        }
        (GatekeeperTriggerKind::CiExhaustedBudget, GatekeeperResolution::CiGrantExtraAttempt { grant, focus }) => {
            let req: CiExhaustedBudgetRequest =
                serde_json::from_str(&event.original_payload_json).context("invalid ci_exhausted_budget payload")?;
            let normalized_focus = if *grant {
                let raw = focus.as_deref().unwrap_or_default();
                let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                if collapsed.is_empty() || collapsed.len() > 500 {
                    return Err(refuse(
                        Refusal::InvalidResolution,
                        "Granting one extra CI attempt requires a concise single-line diagnosis focus (at most 500 characters).",
                    ));
                }
                if crate::ci_coordinator_judgement::has_granted_extra_attempt_in_tx(
                    tx,
                    &event.work_item_id,
                    &req.pr_url,
                )? {
                    return Err(refuse(
                        Refusal::CreationLimit,
                        "At most one extra coordinator-granted CI attempt is allowed per PR.",
                    ));
                }
                Some(collapsed)
            } else {
                if focus.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                    return Err(refuse(
                        Refusal::InvalidResolution,
                        "Declining an extra CI attempt must not supply a diagnosis focus.",
                    ));
                }
                None
            };
            crate::ci_coordinator_judgement::record_extra_attempt_in_tx(
                tx,
                event,
                &req,
                *grant,
                normalized_focus.as_deref(),
                reason,
                now,
            )?;
            let check_name = req
                .current_failures
                .first()
                .map(|f| f.check_name.clone())
                .unwrap_or_else(|| "CI".to_owned());
            crate::ci_failure_classifications::insert_classification_in_tx(
                tx,
                crate::ci_failure_classifications::CiFailureClassificationInsertInput::builder()
                    .product_id(event.product_id.clone())
                    .work_item_id(event.work_item_id.clone())
                    .pr_url(req.pr_url.clone())
                    .head_sha(req.head_sha.clone())
                    .check_name(check_name)
                    .job_id(format!("budget-exhausted:{}", req.head_sha))
                    .verdict("code")
                    .decision(if *grant {
                        "extra_attempt_granted"
                    } else {
                        "extra_attempt_declined"
                    })
                    .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
                    .signal_label(reason)
                    .maybe_log_excerpt(normalized_focus)
                    .build(),
            )?;
            stage_task_board_change(pending, tx, &event.work_item_id)?;
            if !req.pr_url.is_empty() {
                pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url: req.pr_url });
            }
            Ok((
                Disposition::Judged,
                None,
                Kind::GrantCiExtraAttempt,
                event.work_item_id.clone(),
            ))
        }
        _ => Err(refuse(
            Refusal::InvalidResolution,
            "This CI judgement event only accepts its matching single resolution action.",
        )),
    }
}

impl WorkDb {
    /// The question `execution_id` is waiting on, as the owner or the
    /// coordinator should see it now.
    pub fn execution_operator_question(&self, execution_id: &str) -> Result<Option<OperatorQuestion>> {
        let conn = self.connect()?;
        // Engine-owned or engine-resolved confirmation / mismatch questions live
        // authoritatively on `operator_questions.question_json`.
        let stored: Option<String> = conn
            .query_row(
                "SELECT question_json FROM operator_questions
                 WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                   AND (conflict_resolution_id IS NOT NULL
                        OR id IN (SELECT confirmation_question_id FROM pr_review_finding_dispositions
                                  WHERE confirmation_question_id IS NOT NULL))
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = stored {
            let question = serde_json::from_str(&json)?;
            let execution = query_execution(&conn, execution_id)?.context("execution missing")?;
            return Ok(Some(crate::finding_confirmation::resolve_scope_decision_question(
                &conn,
                &execution.work_item_id,
                execution_id,
                &question,
            )?));
        }
        let payload: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals
             WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'
             ORDER BY created_at DESC, id DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?;
        payload
            .map(|json| serde_json::from_str::<boss_protocol::RunDoneProposalPayload>(&json).map(|p| p.question))
            .transpose()
            .map(Option::flatten)
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod scoped_notes_tests {
    use super::*;

    #[test]
    fn upgrade_clears_legacy_shared_notes_once_without_erasing_new_session_notes() {
        let (_dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        db.set_metadata(BG_COORDINATOR_NOTES_KEY, "Mixed legacy observations")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261206_1919_gatekeeper_scoped_notes'",
                [],
            )
            .unwrap();
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        assert_eq!(db.gatekeeper_notes().unwrap(), "");
        db.set_metadata(BG_COORDINATOR_NOTES_KEY, "New cross-cutting state")
            .unwrap();
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        assert_eq!(db.gatekeeper_notes().unwrap(), "New cross-cutting state");
        assert_eq!(db.gatekeeper_digest(None, 10).unwrap().notes, "New cross-cutting state");
        assert!(db.gatekeeper_digest(Some("product"), 10).unwrap().notes.is_empty());
        assert!(
            db.gatekeeper_digest_filtered(None, Some("item"), 10)
                .unwrap()
                .notes
                .is_empty()
        );
    }

    #[test]
    fn session_note_write_stays_in_event_detail_without_body_and_excluded_from_item_digest() {
        let (_dir, db) = crate::test_support::open_db();
        let product = db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Test")
                    .repo_remote_url("https://github.com/example/test")
                    .build(),
            )
            .unwrap();
        let task = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Scoped note item")
                    .description("desc")
                    .build(),
            )
            .unwrap();
        let exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.enqueue_gatekeeper_live_signal(&exec.id, boss_protocol::GatekeeperTriggerKind::LiveBlocked, "{}")
            .unwrap();
        let event_id = db.list_gatekeeper_events_for_item(&task.id).unwrap()[0].id.clone();
        db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-secret"))
            .unwrap()
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
                 VALUES ('gka_legacy_unscoped', ?1, 'write_notes', ?2, ?3, '1756800016')",
                params![event_id, task.id, serde_json::json!({"body": "legacy unscoped"}).to_string()],
            )
            .unwrap();
        }
        let binding = GatekeeperBinding {
            event_id: event_id.clone(),
            spawn_token: "tok-secret".to_owned(),
        };
        db.write_gatekeeper_notes(&binding, "tok-secret", "event-only note", false)
            .unwrap();
        db.write_gatekeeper_notes(&binding, "tok-secret", "cross-cutting session note", true)
            .unwrap();

        let detail = db.gatekeeper_event_detail(&event_id).unwrap();
        let note_actions: Vec<_> = detail
            .actions
            .iter()
            .filter(|a| a.action_kind == Kind::WriteNotes)
            .collect();
        assert_eq!(
            note_actions.len(),
            2,
            "event and session writes stay in detail; legacy row is dropped: {note_actions:?}"
        );
        let event_action = note_actions
            .iter()
            .find(|a| a.event_note_body().as_deref() == Some("event-only note"))
            .expect("event-scoped note action present with body");
        assert!(event_action.detail_json.contains("event-only note"));

        let session_action = note_actions
            .iter()
            .find(|a| a.event_note_body().is_none())
            .expect("session-scoped note action present in event detail");
        let parsed: serde_json::Value = serde_json::from_str(&session_action.detail_json).unwrap();
        assert_eq!(parsed["scope"], "session");
        assert!(
            parsed.get("body").is_none(),
            "session body must be stripped from event detail: {parsed}"
        );
        assert!(!session_action.detail_json.contains("cross-cutting session note"));
        assert_eq!(
            session_action.detail_summary().as_deref(),
            Some("recorded coordinator note")
        );

        let global_digest = db.gatekeeper_digest(None, 10).unwrap();
        assert_eq!(global_digest.events.len(), 1);
        assert_eq!(global_digest.events[0].actions.len(), 2);
        assert!(global_digest.notes.contains("cross-cutting session note"));

        let item_digest = db.gatekeeper_digest_filtered(None, Some(&task.id), 10).unwrap();
        assert_eq!(item_digest.events.len(), 1);
        let item_note_actions: Vec<_> = item_digest.events[0]
            .actions
            .iter()
            .filter(|a| a.action_kind == Kind::WriteNotes)
            .collect();
        assert_eq!(
            item_note_actions.len(),
            1,
            "item-filtered digest must exclude session-scoped writes: {item_note_actions:?}"
        );
        assert_eq!(
            item_note_actions[0].event_note_body().as_deref(),
            Some("event-only note")
        );
    }

    #[test]
    fn upgrade_clears_orphaned_notes_event_ids_only_when_notes_absent() {
        let (_dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        db.set_metadata(
            crate::gatekeeper_notes::NOTES_EVENTS_KEY,
            r#"{"stale line":"gk_old_1"}"#,
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261214_0311_gatekeeper_scoped_notes_sources'",
                [],
            )
            .unwrap();
        drop(db);

        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let remaining: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [crate::gatekeeper_notes::NOTES_EVENTS_KEY],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            remaining, None,
            "orphaned notes_event_ids must be cleared when bg_coordinator.notes is absent"
        );

        // When a new --session write has populated both keys, the migration must preserve them.
        db.set_metadata(BG_COORDINATOR_NOTES_KEY, "Active session note")
            .unwrap();
        db.set_metadata(
            crate::gatekeeper_notes::NOTES_EVENTS_KEY,
            r#"{"Active session note":"gk_new_1"}"#,
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261214_0311_gatekeeper_scoped_notes_sources'",
                [],
            )
            .unwrap();
        drop(db);

        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        let preserved: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [crate::gatekeeper_notes::NOTES_EVENTS_KEY],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            preserved.as_deref(),
            Some(r#"{"Active session note":"gk_new_1"}"#),
            "notes_event_ids must be preserved when bg_coordinator.notes is present"
        );
    }
}
