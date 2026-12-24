//! Joins a run's stop to the question it already asked: one decision raises
//! one card, and the owner's answer settles both.
//!
//! Card wording lives in `boss-stop-card` and question records in
//! `origin_gaps`. This module picks the card, moves the question onto it, and
//! performs what the chosen button says. Behind the
//! `single_stop_decision_card` kill switch.

use super::*;
use crate::operator_disposition::ExecutableChoice;
use crate::origin_gaps::OriginGap;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    ChoiceDisposition, DECLARED_INCOMPLETE_QUESTION_ID_PREFIX, GatekeeperEvent, GatekeeperRefusal,
    GatekeeperResolution, LAST_STATUS_ACTOR_BOSS, LAST_STATUS_ACTOR_HUMAN, OperatorAnswer, OperatorAnswerType,
    OperatorQuestion, OperatorQuestionStatus, OperatorQuestionView,
};
use boss_stop_card::{Decline, LEAVE_IT};

pub(crate) const FLAG_KEY: &str = "single_stop_decision_card";
const MAX_BRIEF_CHANGE_CHARS: usize = 500;
/// The button that marks a stop card built before questions were paired.
const LEGACY_EDIT_CHOICE: &str = "Edit brief and re-run";

/// Missing metadata keeps pairing on (default-on kill switch).
pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Whether `actor` answers `question` as the owner. On a stop card the
/// interactive coordinator session types the owner's choice, so it counts
/// there as the app and a terminal do. No other automated actor ever does.
pub(crate) fn answers_as_owner(conn: &Connection, question: &OperatorQuestionView, actor: &str) -> Result<bool> {
    Ok(actor == LAST_STATUS_ACTOR_HUMAN
        || (actor == LAST_STATUS_ACTOR_BOSS && crate::declared_incomplete::is_decision(question) && enabled(conn)?))
}

/// Whether the stop card `card_id` carries a question the run asked.
pub(crate) fn is_paired(conn: &Connection, card_id: &str) -> Result<bool> {
    Ok(crate::origin_gaps::gap_for_question(conn, card_id)?.is_some())
}

/// The buttons a coordinator's prepared `brief_change` gives a card that asked
/// for typed direction, or why that card cannot take one.
pub(crate) fn prepared_answer_type(
    conn: &Connection,
    question: &OperatorQuestionView,
    brief_change: &str,
) -> Result<std::result::Result<OperatorAnswerType, &'static str>> {
    let change = brief_change.trim();
    if change.is_empty() || change.contains('\n') || change.chars().count() > MAX_BRIEF_CHANGE_CHARS {
        return Ok(Err("--brief-change is one line of at most 500 characters"));
    }
    let asks_for_direction = question.answer_type.accepts_typed_reply();
    if !(crate::declared_incomplete::is_decision(question) && asks_for_direction && enabled(conn)?) {
        return Ok(Err(
            "--brief-change applies only to a stop card that asks for typed direction",
        ));
    }
    // With rewriting off the card keeps its stored words, which would not
    // explain the new buttons.
    if !crate::declared_incomplete::forward_requires_decision(conn)? {
        return Ok(Err("--brief-change needs forwarded stop cards to be rewritable"));
    }
    Ok(Ok(boss_stop_card::prepared_answer_type(change)))
}

/// Ready a coordinator's forward of a pending card: a prepared brief change
/// becomes a plain forward with the new buttons, and what a button adds to the
/// brief is made readable in the submitted words. Other resolutions pass.
pub(crate) fn prepare_forward(
    conn: &Connection,
    event: &GatekeeperEvent,
    resolution: GatekeeperResolution,
) -> Result<(GatekeeperResolution, Option<OperatorAnswerType>)> {
    let (text, explanation, retry_ci_on_yes, brief_change) = match resolution {
        GatekeeperResolution::Forward {
            text,
            explanation,
            retry_ci_on_yes,
        } => (text, explanation, retry_ci_on_yes, None),
        GatekeeperResolution::ForwardBriefChange {
            text,
            explanation,
            brief_change,
        } => (text, explanation, None, Some(brief_change)),
        other => return Ok((other, None)),
    };
    let question = pending_question(conn, event)?.question;
    let buttons = match brief_change {
        Some(change) => Some(
            prepared_answer_type(conn, &question, &change)?
                .map_err(|reason| crate::gatekeeper_guard::refuse(GatekeeperRefusal::InvalidResolution, reason))?,
        ),
        None => None,
    };
    let answer_type = buttons.as_ref().unwrap_or(&question.answer_type);
    let explanation = boss_stop_card::with_visible_changes(&explanation, answer_type);
    let forward = GatekeeperResolution::Forward {
        text,
        explanation,
        retry_ci_on_yes,
    };
    Ok((forward, buttons))
}

/// The event's pending owner question, with its scope record refreshed.
pub(crate) fn pending_question(
    conn: &Connection,
    event: &GatekeeperEvent,
) -> Result<boss_protocol::OperatorQuestionRecord> {
    let id = event.operator_question_id.as_deref().ok_or_else(|| {
        crate::gatekeeper_guard::refuse(
            GatekeeperRefusal::InvalidResolution,
            "This event has no pending question.",
        )
    })?;
    let record = conn.query_row(
        &format!("{} WHERE id = ?1", crate::mappers::OPERATOR_QUESTION_RECORD_SELECT),
        [id],
        crate::mappers::map_question,
    )?;
    if record.status != OperatorQuestionStatus::PendingGatekeeper
        || record.gatekeeper_event_id.as_deref() != Some(&event.id)
    {
        return Err(crate::gatekeeper_guard::refuse(
            GatekeeperRefusal::HumanOnly,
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

/// What a stopped run needs from the owner.
pub(crate) enum StopCard {
    /// Raise `question`; `gap` is the earlier question it also settles.
    Raise {
        question: OperatorQuestion,
        gap: Option<Box<OriginGap>>,
    },
    /// The owner already answered before the run stopped: carry that out.
    Settle {
        question: OperatorQuestion,
        gap: Box<OriginGap>,
        answer: OperatorAnswer,
    },
}

/// Choose the card for `execution_id`, which stopped on `task`.
pub(crate) fn card_for_stop(
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    temporary_failure: bool,
    details: &str,
) -> Result<StopCard> {
    if temporary_failure {
        return Ok(StopCard::Raise {
            question: boss_stop_card::temporary_card(details),
            gap: None,
        });
    }
    if let Some(gap) = crate::origin_gaps::gap_for_run(conn, &task.id, execution_id)?
        && let Some(question) = paired_card(conn, task, &gap, details)?
    {
        if gap.state != "answered" {
            return Ok(StopCard::Raise {
                question,
                gap: Some(Box::new(gap)),
            });
        }
        if let Some(answer) = recorded_answer(&gap, &question)
            && answer_still_works(conn, task, &question, &answer)?
        {
            return Ok(StopCard::Settle {
                question,
                gap: Box::new(gap),
                answer,
            });
        }
    }
    Ok(StopCard::Raise {
        question: boss_stop_card::open_card(details),
        gap: None,
    })
}

fn paired_card(conn: &Connection, task: &Task, gap: &OriginGap, details: &str) -> Result<Option<OperatorQuestion>> {
    let Some(asked) = gap.question.as_ref() else {
        return Ok(None);
    };
    Ok(boss_stop_card::paired_card(
        asked,
        finding_decline(conn, task, gap)?,
        details,
    ))
}

/// The owner's earlier answer to `gap`, named as a button of `card`.
fn recorded_answer(gap: &OriginGap, card: &OperatorQuestion) -> Option<OperatorAnswer> {
    let decided_by_owner = matches!(
        gap.decided_by.as_deref(),
        Some(LAST_STATUS_ACTOR_HUMAN | LAST_STATUS_ACTOR_BOSS)
    );
    if !decided_by_owner {
        return None;
    }
    let OperatorAnswerType::MultipleChoice { choices, .. } = &card.answer_type else {
        return None;
    };
    let value = match serde_json::from_str(gap.decision_json.as_deref()?).ok()? {
        OperatorAnswer::YesNo { value } => choices.get(usize::from(!value))?.clone(),
        OperatorAnswer::MultipleChoice { value } => value,
        _ => return None,
    };
    choices
        .contains(&value)
        .then_some(OperatorAnswer::MultipleChoice { value })
}

/// Whether carrying out `answer` would still succeed. An edge, revision or CI
/// run it names can change while the run finishes; the stop then raises a new
/// card instead of failing.
fn answer_still_works(
    conn: &Connection,
    task: &Task,
    card: &OperatorQuestion,
    answer: &OperatorAnswer,
) -> Result<bool> {
    let OperatorAnswer::MultipleChoice { value } = answer else {
        return Ok(true);
    };
    let Some(option) = card.answer_type.choice_option(value) else {
        return Ok(false);
    };
    Ok(!matches!(
        option.disposition,
        ChoiceDisposition::RemoveDependency | ChoiceDisposition::ArchiveRevision | ChoiceDisposition::RetryCi
    ) || crate::operator_disposition::option_effect_refusal(conn, task, option)?.is_none())
}

/// What leaving this finding unfixed does to the item that was asked to fix it.
fn finding_decline(conn: &Connection, task: &Task, gap: &OriginGap) -> Result<Option<Decline>> {
    let Some(finding) = gap.review_finding_id.as_deref() else {
        return Ok(None);
    };
    let sections = boss_pr_review::parse_revision_finding_sections(&task.description);
    let sole_scope = matches!(sections.as_slice(), [only] if only.id.as_deref() == Some(finding))
        && !crate::origin_gaps::has_other_unanswered(conn, &task.id, &gap.id)?;
    Ok(Some(match (sole_scope, task.pr_url.is_some()) {
        (false, _) => Decline::FinishRest,
        (true, true) => Decline::Park,
        (true, false) => Decline::Archive,
    }))
}

/// One owner answer to a stop card.
#[derive(Clone, Copy, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct StopAnswer<'a> {
    pub work_item_id: &'a str,
    pub question: &'a OperatorQuestionView,
    pub answer: &'a OperatorAnswer,
    pub actor: &'a str,
    pub now: &'a str,
    pub answered_at: chrono::DateTime<chrono::Utc>,
    pub background_admission: bool,
}

/// What carrying out an answer left for the caller to do.
pub(crate) struct Applied {
    pub restart: crate::pr_flow::question_restart::RestartAfterAnswer,
    pub touched_work_item_ids: Vec<String>,
    /// Set when the answer retires the item.
    pub archive_reason: Option<String>,
}

/// Perform what the chosen button (or typed reply) says.
pub(crate) fn apply_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    input: StopAnswer<'_>,
) -> Result<Applied> {
    anyhow::ensure!(
        answers_as_owner(tx, input.question, input.actor)?,
        "Use the declared-incomplete coordinator resolution actions."
    );
    // Read afresh: settling the paired question already added to the brief.
    let task = query_task(tx, input.work_item_id)?.context("Decision task missing")?;
    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(input.answered_at.timestamp());
    let attribution = crate::task_status_audit::WriteAttribution {
        actor: input.actor,
        provenance: Some("declared_incomplete_decision"),
    };
    let mut applied = Applied {
        restart: crate::pr_flow::question_restart::RestartAfterAnswer::none(),
        touched_work_item_ids: Vec::new(),
        archive_reason: None,
    };
    let restart = |pending: &mut PendingEvents, block: &str| {
        crate::pr_flow::restart_after_answer_from(
            pending,
            tx,
            &task,
            input.question,
            block,
            RestartOptions::new(input.now, false).with_background_admission(input.background_admission),
            attribution,
        )
    };
    match input.answer {
        OperatorAnswer::Text { value } => {
            let block = crate::answer_blocks::reply_block(input.question, value, &timestamp, input.actor);
            applied.restart = restart(pending, &block)?;
        }
        OperatorAnswer::MultipleChoice { value } => {
            let option = input
                .question
                .answer_type
                .choice_option(value)
                .with_context(|| format!("`{value}` is not an offered answer for this question"))?;
            let block = crate::answer_blocks::choice_block(input.question, value, &timestamp, input.actor);
            match option.disposition {
                // Only the unpaired "Re-run as is" keeps the brief as it was. A
                // paired option with text too long to store on the button still
                // carries it in the recorded answer.
                ChoiceDisposition::Restart => {
                    let unchanged = option.addendum.is_none() && !is_paired(tx, &input.question.id)?;
                    let block = if unchanged { "" } else { &block };
                    applied.restart = restart(pending, block)?;
                }
                ChoiceDisposition::Resume => {
                    crate::declared_incomplete::begin_edit(tx, &task, input.question, input.actor)?;
                }
                ChoiceDisposition::Park => {
                    applied.touched_work_item_ids = crate::operator_disposition::park_answer_in_tx(
                        tx,
                        pending,
                        &task,
                        input.question,
                        &block,
                        input.now,
                        attribution,
                    )?;
                }
                ChoiceDisposition::Archive => {
                    append_to_brief(tx, &task.id, &block, input.now)?;
                    applied.archive_reason = Some(value.clone());
                }
                // Copied from the run's own question onto a paired card.
                ChoiceDisposition::RemoveDependency
                | ChoiceDisposition::ArchiveRevision
                | ChoiceDisposition::RetryCi => {
                    crate::operator_disposition::apply_executable_choice_in_tx(
                        tx,
                        pending,
                        ExecutableChoice::builder()
                            .task(&task)
                            .question(input.question)
                            .choice(value)
                            .now(input.now)
                            .answered_at(&input.answered_at)
                            .suppress_start(false)
                            .background_admission(input.background_admission)
                            .attribution(attribution)
                            .build(),
                    )?
                    .apply_to(
                        &mut applied.restart.minted,
                        &mut applied.restart.dispatch_work_item_id,
                        &mut applied.touched_work_item_ids,
                    );
                }
                other => anyhow::bail!("disposition `{other}` is not a stop decision"),
            }
            if value == LEAVE_IT {
                record_declined_finding(tx, &task, &input.question.id, input.now)?;
            }
        }
        _ => anyhow::bail!("that answer does not fit this card"),
    }
    Ok(applied)
}

fn append_to_brief(tx: &Connection, work_item_id: &str, block: &str, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![work_item_id, block, now],
    )?;
    Ok(())
}

/// Close the finding behind a "Leave it" as declined by the owner.
fn record_declined_finding(tx: &Connection, task: &Task, card_id: &str, now: &str) -> Result<()> {
    let Some(gap) = crate::origin_gaps::gap_for_question(tx, card_id)? else {
        return Ok(());
    };
    // Only a Yes/No question about a finding turns "Leave it" into a decline.
    let finding_question = gap
        .question
        .as_ref()
        .is_some_and(|asked| asked.answer_type == OperatorAnswerType::YesNo);
    let Some(finding) = gap.review_finding_id.as_deref().filter(|_| finding_question) else {
        return Ok(());
    };
    tx.execute(
        "UPDATE pr_review_finding_dispositions SET owner_answer = ?4, owner_answered_at = ?5
         WHERE finding_id = ?1 AND work_item_id IN (?2, ?3) AND owner_answer IS NULL",
        params![
            finding,
            task.id,
            gap.chain_root_id,
            crate::finding_confirmation::ANSWER_CONFIRMED,
            now
        ],
    )?;
    append_to_brief(
        tx,
        &task.id,
        &format!(
            "\n\nReview finding `{}` was declined by the owner. Do not implement it.",
            crate::deferred_scope::sanitize_marker_field(finding)
        ),
        now,
    )
}

/// A stop card to record as answered, with the earlier answer it carries.
#[derive(Clone, Copy, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct Settlement<'a> {
    pub work_item_id: &'a str,
    pub execution_id: &'a str,
    pub card: &'a OperatorQuestion,
    pub gap: &'a OriginGap,
    pub answer: &'a OperatorAnswer,
}

/// Record a stop card as already answered and carry the answer out, for a
/// question the owner settled while the run was still going.
pub(crate) fn settle_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    settlement: Settlement<'_>,
) -> Result<()> {
    let Settlement {
        work_item_id,
        execution_id,
        card,
        gap,
        answer,
    } = settlement;
    let actor = gap.decided_by.as_deref().context("the recorded answer has no author")?;
    let now = now_string();
    let id = format!("{DECLARED_INCOMPLETE_QUESTION_ID_PREFIX}{}", next_id("oq"));
    tx.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, question_json, status, created_at, answered_at, answer_json,
          answered_by, question_kind)
         VALUES (?1, ?2, ?3, ?4, 'answered', ?5, ?5, ?6, ?7, 'worker')",
        params![
            id,
            work_item_id,
            execution_id,
            serde_json::to_string(card)?,
            now,
            serde_json::to_string(answer)?,
            actor
        ],
    )?;
    crate::origin_gaps::adopt_card_in_tx(tx, gap, &id, &now)?;
    let view = OperatorQuestionView::builder()
        .id(id)
        .text(card.text.clone())
        .answer_type(card.answer_type.clone())
        .explanation(card.explanation.clone())
        .asked_at(now.clone())
        .execution_id(execution_id)
        .build();
    let answered_at = chrono::DateTime::from_timestamp(now.parse::<i64>()?, 0).context("answer time out of range")?;
    let applied = apply_in_tx(
        pending,
        tx,
        StopAnswer::builder()
            .work_item_id(work_item_id)
            .question(&view)
            .answer(answer)
            .actor(actor)
            .now(&now)
            .answered_at(answered_at)
            .background_admission(false)
            .build(),
    )?;
    if let Some(reason) = applied.archive_reason {
        db.update_task_in_tx(
            tx,
            pending,
            work_item_id,
            WorkItemPatch::builder()
                .status("archived")
                .archived_reason(reason)
                .build(),
            crate::task_status_audit::WriteAttribution {
                actor,
                provenance: Some("declared_incomplete_decision"),
            },
        )?;
    }
    stage_task_board_change(pending, tx, work_item_id)?;
    for touched in applied.touched_work_item_ids.iter().filter(|id| *id != work_item_id) {
        stage_task_board_change(pending, tx, touched)?;
    }
    Ok(())
}

/// Repair stop cards on the recovery pass: give a question back its own card
/// when the stop card carrying it was taken away, and rebuild open old-shape
/// stop cards whose run also asked a question.
pub(crate) fn reconcile_in_tx(pending: &mut PendingEvents, tx: &rusqlite::Transaction<'_>) -> Result<usize> {
    if !enabled(tx)? {
        return Ok(0);
    }
    for work_item_id in crate::origin_gaps::restore_orphaned_questions_in_tx(tx)? {
        stage_task_board_change(pending, tx, &work_item_id)?;
    }
    let cards: Vec<(String, String, String, String)> = tx
        .prepare(
            "SELECT id, work_item_id, execution_id, question_json FROM operator_questions
             WHERE status IN ('open', 'pending_gatekeeper') AND execution_id IS NOT NULL
               AND substr(id, 1, length(?1)) = ?1
               AND instr(question_json, ?2) > 0",
        )?
        .query_map(
            params![DECLARED_INCOMPLETE_QUESTION_ID_PREFIX, LEGACY_EDIT_CHOICE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut converted = 0;
    for (card_id, work_item_id, execution_id, question_json) in cards {
        let old: OperatorQuestion = serde_json::from_str(&question_json)?;
        let offers_edit = matches!(
            &old.answer_type,
            OperatorAnswerType::MultipleChoice { choices, .. } if choices.iter().any(|c| c == LEGACY_EDIT_CHOICE)
        );
        let Some(task) = query_task(tx, &work_item_id)?.filter(|task| task.deleted_at.is_none()) else {
            continue;
        };
        let Some(gap) = crate::origin_gaps::gap_for_run(tx, &task.id, &execution_id)?.filter(|_| offers_edit) else {
            continue;
        };
        let details = old
            .explanation
            .split_once("\nDetails:\n")
            .map_or("", |(_, details)| details);
        let Some(mut card) = paired_card(tx, &task, &gap, details)? else {
            continue;
        };
        if let Some(decision) = gap.decision.as_deref() {
            card.explanation = card.explanation.replacen(
                "Context:\n",
                &format!(
                    "Context:\nYou already answered this question with \"{decision}\"; this card carries it out.\n"
                ),
                1,
            );
        }
        tx.execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
            params![card_id, serde_json::to_string(&card)?],
        )?;
        supersede_forward_in_tx(tx, &card_id, &card)?;
        crate::origin_gaps::adopt_card_in_tx(tx, &gap, &card_id, &now_string())?;
        stage_task_board_change(pending, tx, &task.id)?;
        converted += 1;
    }
    Ok(converted)
}

/// A forwarded card is read with the words of its latest forward laid over
/// it, so record the rebuilt words as a newer one. Earlier forwards stay in
/// the audit log.
fn supersede_forward_in_tx(conn: &Connection, card_id: &str, card: &OperatorQuestion) -> Result<()> {
    let forwarded: Option<(String, String)> = conn
        .query_row(
            "SELECT a.gatekeeper_event_id, a.target_id FROM gatekeeper_actions a
             JOIN operator_questions q ON q.gatekeeper_event_id = a.gatekeeper_event_id
             WHERE q.id = ?1 AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
             ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1",
            [card_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((event_id, target_id)) = forwarded else {
        return Ok(());
    };
    let detail = serde_json::json!({
        "rebuilt_by": FLAG_KEY,
        "resolution": {"outcome": "forward", "text": card.text, "explanation": card.explanation},
    });
    crate::gatekeeper::record_gatekeeper_action_in_tx(
        conn,
        &event_id,
        boss_protocol::GatekeeperActionKind::ForwardCard,
        &target_id,
        &detail.to_string(),
        &now_string(),
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "stop_card_pairing_tests.rs"]
mod tests;
