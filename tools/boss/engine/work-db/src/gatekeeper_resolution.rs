//! Resolution, immutable card bindings, digest and background-only notes.
use super::*;
use crate::gatekeeper_guard::{ACTOR, GatekeeperBinding, check_autostart, refuse, scoped_task};
use boss_protocol::{
    GatekeeperActionKind as Kind, GatekeeperDigest, GatekeeperDisposition as Disposition, GatekeeperEventDetail,
    GatekeeperRefusal as Refusal, GatekeeperResolution, OperatorAnswerType, OperatorQuestion, OperatorQuestionStatus,
};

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
    Ok(record)
}

fn publish_card(conn: &Connection, item: &str, text: &str, now: &str) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        "gatekeeper_card",
        ACTOR,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
         updated_at = ?3, last_status_actor = ?4 WHERE id = ?1",
        params![item, text, now, ACTOR],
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

fn withdraw_unbound_question(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<()> {
    if event.operator_question_id.is_none() {
        return Ok(());
    }
    let record = pending_question(conn, event)?;
    if record.question.answer_type != OperatorAnswerType::YesNo || record.complete_item_on_yes {
        return Err(refuse(
            Refusal::HumanOnly,
            "A card with bound answers must retain its original decision.",
        ));
    }
    if let Some(id) = event.proposal_id.as_deref() {
        let payload: String =
            conn.query_row("SELECT payload_json FROM worker_proposals WHERE id = ?1", [id], |row| {
                row.get(0)
            })?;
        if !boss_protocol::run_done_answer_actions(&payload)
            .map_err(anyhow::Error::msg)?
            .is_empty()
        {
            return Err(refuse(
                Refusal::HumanOnly,
                "Bound owner actions must retain their original card.",
            ));
        }
    }
    conn.execute(
        "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'gatekeeper_replaced'
        WHERE id = ?1",
        [&record.question.id],
    )?;
    Ok(())
}

/// Metadata key storing explicitly cross-cutting background session notes.
pub const BG_COORDINATOR_NOTES_KEY: &str = "bg_coordinator.notes";

/// Maximum size in bytes of one event note or the session notes document.
pub const MAX_GATEKEEPER_NOTES_BYTES: usize = 8 * 1024;

impl WorkDb {
    pub fn gatekeeper_notes(&self) -> Result<String> {
        Ok(self.get_metadata(BG_COORDINATOR_NOTES_KEY)?.unwrap_or_default())
    }

    pub fn gatekeeper_event_detail(&self, event_id: &str) -> Result<GatekeeperEventDetail> {
        let mut event = self
            .get_gatekeeper_event(event_id)?
            .context("gatekeeper event not found")?;
        // Session credentials are never part of the read surface.
        event.coordinator_spawn_token = None;
        Ok(GatekeeperEventDetail {
            event,
            actions: self
                .list_gatekeeper_actions_for_event(event_id)?
                .into_iter()
                .filter(|action| {
                    // Legacy rolling notes could concern any item. Preserve their audit
                    // rows, but only expose explicitly scoped notes on events.
                    action.action_kind != Kind::WriteNotes || action.event_note_body().is_some()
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
        let (ids, notes) = {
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
            let notes = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1 AND ?2 IS NULL AND ?3 IS NULL",
                    params![BG_COORDINATOR_NOTES_KEY, work_item_id, product_id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or_default();
            (ids, notes)
        };
        let events = ids
            .iter()
            .map(|id| {
                let mut detail = self.gatekeeper_event_detail(id)?;
                if let Some(item) = work_item_id {
                    detail
                        .actions
                        .retain(|action| action.action_kind != Kind::WriteNotes || action.target_id == item);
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
        if body.len() > MAX_GATEKEEPER_NOTES_BYTES {
            return Err(refuse(Refusal::Scope, "Notes are at most 8 KiB."));
        }
        self.gatekeeper_transaction(binding, |tx, _, event| {
            if session {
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

    pub fn resolve_gatekeeper_event(
        &self,
        binding: &GatekeeperBinding,
        summary: &str,
        resolution: GatekeeperResolution,
    ) -> Result<GatekeeperEventDetail> {
        if summary.trim().is_empty() || summary.len() > 8192 {
            return Err(refuse(
                Refusal::InvalidResolution,
                "A nonempty decision summary of at most 8 KiB is required.",
            ));
        }
        self.gatekeeper_transaction(binding, |tx, pending, event| {
            let now = now_string();
            let resolution_detail = serde_json::to_value(&resolution)?;
            let autonomous = matches!(resolution, GatekeeperResolution::Answer { .. } | GatekeeperResolution::PushBack { .. } | GatekeeperResolution::ReBrief { .. });
            if autonomous && crate::gatekeeper::consecutive_autonomous_resolutions_in_tx(tx, &event.work_item_id)? >= crate::gatekeeper::MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
                return Err(refuse(Refusal::InvalidResolution, "The autonomous resolution limit requires forwarding or raising a human card."));
            }
            if autonomous && event.trigger_kind.is_live_signal() {
                let waiting: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM work_attention_items
                    WHERE execution_id = ?1 AND status = 'open' AND kind IN ('worker_blocked', 'worker_escalation'))",
                    [&event.execution_id], |row| row.get(0))?;
                if waiting { return Err(refuse(Refusal::InvalidResolution, "Deliver a worker probe before resolving a live blocker.")); }
            }
            let (disposition, result_question, kind, target) = match resolution {
                GatekeeperResolution::Forward { text, explanation } => {
                    let record = pending_question(tx, event)?;
                    let question = OperatorQuestion { text, explanation, answer_type: record.question.answer_type.clone() };
                    boss_protocol::validate_gatekeeper_card(&question).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    // Patch only these two keys. Original payload, option keys,
                    // dispositions, proposal id and on-answer actions stay intact.
                    tx.execute("UPDATE operator_questions SET question_json = json_set(question_json, '$.text', ?2, '$.explanation', ?3), status = 'open' WHERE id = ?1 AND status = 'pending_gatekeeper'",
                        params![record.question.id, question.text, question.explanation])?;
                    publish_card(tx, &event.work_item_id, &question.text, &now)?;
                    (Disposition::Forwarded, Some(record.question.id), Kind::ForwardCard, event.work_item_id.clone())
                }
                GatekeeperResolution::RaiseCard { on_item, question, complete_item_on_yes } => {
                    let id = crate::revision_helpers::resolve_task_id_from_selector(tx, &on_item)?;
                    let task = scoped_task(tx, event, &id)?;
                    boss_protocol::validate_gatekeeper_card(&question).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
                    if !matches!(question.answer_type, OperatorAnswerType::YesNo | OperatorAnswerType::MultipleChoice { .. }) {
                        return Err(refuse(Refusal::InvalidResolution, "A new card must ask a yes/no or multiple-choice decision."));
                    }
                    withdraw_unbound_question(tx, event)?;
                    if id != event.work_item_id {
                        check_autostart(tx, event, &id)?;
                        finish_dependency_gate(tx, pending, event, &now)?;
                    }
                    if complete_item_on_yes {
                        let ran: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM work_executions WHERE work_item_id = ?1)", [&id], |row| row.get(0))?;
                        if id == event.work_item_id || task.kind != TaskKind::Chore || ran || question.answer_type != OperatorAnswerType::YesNo {
                            return Err(refuse(Refusal::InvalidResolution, "Complete-on-yes requires an unrun prerequisite chore and a yes/no card."));
                        }
                    }
                    let existing: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM operator_questions WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper'))", [&id], |row| row.get(0))?;
                    if existing { return Err(refuse(Refusal::HumanOnly, "The item already has a decision card.")); }
                    let question_id = next_id("oq");
                    tx.execute("INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
                        VALUES (?1, ?2, NULL, NULL, ?3, 'open', ?4, ?5, ?6)", params![question_id, id, serde_json::to_string(&question)?, now, event.id, complete_item_on_yes])?;
                    publish_card(tx, &id, &question.text, &now)?;
                    (Disposition::RaisedCard, Some(question_id), Kind::RaiseCard, id)
                }
                GatekeeperResolution::Answer { answer: None } => {
                    let linked: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM work_item_dependencies d
                        JOIN tasks t ON t.id = d.prerequisite_id WHERE d.dependent_id = ?1 AND d.relation = 'blocks'
                        AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'cancelled')
                        AND EXISTS (SELECT 1 FROM gatekeeper_actions a WHERE a.gatekeeper_event_id = ?2
                            AND a.action_kind = 'add_dependency' AND a.target_id = ?1))",
                        params![event.work_item_id, event.id], |row| row.get(0))?;
                    if !linked { return Err(refuse(Refusal::InvalidResolution, "An answer is required unless an audited prerequisite link handles the blocker.")); }
                    withdraw_unbound_question(tx, event)?;
                    finish_dependency_gate(tx, pending, event, &now)?;
                    (Disposition::Answered, None, Kind::ResolveEvent, event.work_item_id.clone())
                }
                GatekeeperResolution::Answer { answer: Some(answer) } => {
                    let record = pending_question(tx, event)?;
                    let answer_type = &record.question.answer_type;
                    if answer_type.file_count_bypass().is_some() || record.complete_item_on_yes
                        || matches!(answer_type, OperatorAnswerType::PerItemChoice { .. })
                        || matches!(answer_type, OperatorAnswerType::MultipleChoice { options, .. } if options.iter().any(|o| o.disposition != boss_protocol::ChoiceDisposition::Resume)) {
                        return Err(refuse(Refusal::HumanOnly, "Bypasses and owner dispositions require the human."));
                    }
                    if let Some(proposal) = event.proposal_id.as_deref() {
                        let payload: String = tx.query_row("SELECT payload_json FROM worker_proposals WHERE id = ?1", [proposal], |row| row.get(0))?;
                        if !boss_protocol::run_done_answer_actions(&payload).map_err(anyhow::Error::msg)?.is_empty() {
                            return Err(refuse(Refusal::HumanOnly, "Bound owner actions require the human."));
                        }
                    }
                    answer_type.check_answer(&answer).map_err(|e| refuse(Refusal::InvalidResolution, e))?;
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
                    let ctx = crate::question_dedup::ItemAnswerContext::builder().pr_checker(self.pr_state_checker.as_ref())
                        .chosen(&answer).answered_at(answered_at).now(&now).actor(ACTOR).provenance(&event.id)
                        .suppress_start(true).background_admission(true).is_canonical(true).build();
                    let effect = crate::question_dedup::apply_item_answer_in_tx(self, pending, tx,
                        crate::question_dedup::ItemAnswerTarget { task: &task, question: &record, proposal_id: event.proposal_id.as_deref().unwrap_or_default() }, &ctx)?;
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
            };
            tx.execute("UPDATE gatekeeper_events SET state = 'resolved', disposition = ?2, decision_summary = ?3, result_question_id = ?4, resolved_at = ?5 WHERE id = ?1",
                params![event.id, disposition.as_str(), summary, result_question, now])?;
            Ok(((), kind, target, serde_json::json!({"disposition": disposition, "summary": summary, "resolution": resolution_detail})))
        })?;
        self.gatekeeper_event_detail(&binding.event_id)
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
        crate::task_status_audit::execute(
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
        let db = WorkDb::open(path.clone()).unwrap();
        assert_eq!(db.gatekeeper_notes().unwrap(), "");
        db.set_metadata(BG_COORDINATOR_NOTES_KEY, "New cross-cutting state")
            .unwrap();
        drop(db);
        let db = WorkDb::open(path).unwrap();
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
}
