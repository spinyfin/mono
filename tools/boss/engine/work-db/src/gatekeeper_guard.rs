//! Transaction boundary for authenticated, engine-bound gatekeeper actions.
use super::*;
use crate::gatekeeper::{
    GATEKEEPER_EVENT_SELECT, map_gatekeeper_event, record_gatekeeper_action_in_tx, task_description_sha256,
};
use boss_protocol::{
    GatekeeperActionKind, GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState, GatekeeperRefusal,
};

pub(crate) const ACTOR: &str = "bg_coordinator";

/// Issued by the engine's turn dispatcher, never accepted from a worker RPC.
#[derive(Clone, Debug)]
pub struct GatekeeperBinding {
    pub event_id: String,
    pub spawn_token: String,
}

#[derive(Debug)]
pub struct GatekeeperError {
    pub reason: GatekeeperRefusal,
    pub message: String,
}

impl std::fmt::Display for GatekeeperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for GatekeeperError {}

pub(crate) fn refuse(reason: GatekeeperRefusal, message: impl Into<String>) -> anyhow::Error {
    GatekeeperError {
        reason,
        message: message.into(),
    }
    .into()
}

pub(crate) fn load_event(conn: &Connection, id: &str) -> Result<GatekeeperEvent> {
    conn.query_row(
        &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
        [id],
        map_gatekeeper_event,
    )
    .optional()?
    .ok_or_else(|| refuse(GatekeeperRefusal::EventRequired, "No active gatekeeper event exists."))
}

pub(crate) fn withdrawn_question_message(conn: &Connection, event: &GatekeeperEvent) -> Result<Option<String>> {
    if event.disposition == Some(GatekeeperDisposition::QuestionWithdrawn) {
        let reason = event.raw_withdrawn_reason().unwrap_or("unknown");
        return Ok(Some(format!("question withdrawn: {reason}")));
    }
    let Some(oq_id) = event.operator_question_id.as_deref() else {
        return Ok(None);
    };
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, withdrawn_reason FROM operator_questions WHERE id = ?1",
            [oq_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(Some("question withdrawn: missing".to_owned())),
        Some((status, reason)) if status == "withdrawn" => {
            let reason = reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            Ok(Some(format!("question withdrawn: {reason}")))
        }
        Some(_) => Ok(None),
    }
}

/// Mutations may affect the asking item or the one item this event created.
/// Existing shared prerequisites can be linked, but not silently rewritten.
pub(crate) fn scoped_task(conn: &Connection, event: &GatekeeperEvent, id: &str) -> Result<Task> {
    let task = query_task(conn, id)?
        .filter(|task| task.deleted_at.is_none())
        .ok_or_else(|| refuse(GatekeeperRefusal::Scope, "The target item is unavailable."))?;
    let created: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions WHERE gatekeeper_event_id = ?1 AND target_id = ?2
         AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision'))",
        params![event.id, id],
        |row| row.get(0),
    )?;
    if task.product_id != event.product_id || (task.id != event.work_item_id && !created) {
        return Err(refuse(
            GatekeeperRefusal::Scope,
            "The target is outside the active event's work.",
        ));
    }
    Ok(task)
}

pub(crate) fn check_autostart(conn: &Connection, event: &GatekeeperEvent, id: &str) -> Result<()> {
    // Restarting the asking item is allowed; newly filed work must first be
    // linked in the prerequisite direction, never merely depend on the asker.
    if id == event.work_item_id {
        return Ok(());
    }
    let linked: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM work_item_dependencies
         WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = 'blocks')",
        params![event.work_item_id, id],
        |row| row.get(0),
    )?;
    if !linked {
        return Err(refuse(
            GatekeeperRefusal::Scope,
            "Autostart requires a blocks prerequisite link from the asking item.",
        ));
    }
    Ok(())
}

impl WorkDb {
    /// If `event_id` is a gatekeeper event whose worker question was withdrawn
    /// or deleted, finalize any still-active row to `question_withdrawn` and
    /// return the canonical `"question withdrawn: <reason>"` message.
    pub fn check_gatekeeper_event_withdrawn(&self, event_id: &str) -> Result<Option<String>> {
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
        if event.disposition == Some(GatekeeperDisposition::SupersededByOperator) {
            return Ok(None);
        }
        let Some(message) = withdrawn_question_message(&tx, &event)? else {
            return Ok(None);
        };
        if event.state.is_active() {
            tx.execute(
                "UPDATE gatekeeper_events
                 SET state = 'resolved',
                     disposition = 'question_withdrawn',
                     decision_summary = ?2,
                     resolved_at = ?3
                 WHERE id = ?1 AND state IN ('queued', 'evaluating')",
                params![event.id, message, now_string()],
            )?;
            tx.commit()?;
        }
        Ok(Some(message))
    }

    pub(crate) fn gatekeeper_transaction<T>(
        &self,
        binding: &GatekeeperBinding,
        apply: impl FnOnce(
            &rusqlite::Transaction<'_>,
            &mut PendingEvents,
            &GatekeeperEvent,
        ) -> Result<(T, GatekeeperActionKind, String, serde_json::Value)>,
    ) -> Result<T> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event = load_event(&tx, &binding.event_id)?;
        if event.disposition == Some(GatekeeperDisposition::SupersededByOperator) {
            return Err(refuse(
                GatekeeperRefusal::SupersededByOperator,
                "A human or interactive coordinator edit superseded this event.",
            ));
        }
        if let Some(message) = withdrawn_question_message(&tx, &event)? {
            if event.state.is_active() {
                tx.execute(
                    "UPDATE gatekeeper_events
                     SET state = 'resolved',
                         disposition = 'question_withdrawn',
                         decision_summary = ?2,
                         resolved_at = ?3
                     WHERE id = ?1 AND state IN ('queued', 'evaluating')",
                    params![event.id, message, now_string()],
                )?;
                tx.commit()?;
            }
            return Err(refuse(GatekeeperRefusal::QuestionWithdrawn, message));
        }
        if event.state != GatekeeperEventState::Evaluating
            || binding.spawn_token.is_empty()
            || event.coordinator_spawn_token.as_deref() != Some(binding.spawn_token.as_str())
        {
            return Err(refuse(
                GatekeeperRefusal::EventRequired,
                "The event is not evaluating in the current coordinator session.",
            ));
        }
        let task = query_task(&tx, &event.work_item_id)?;
        if task.as_ref().is_none_or(|task| {
            task.deleted_at.is_some() || task_description_sha256(&task.description) != event.task_description_sha256
        }) {
            tx.execute("UPDATE gatekeeper_events SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = ?2 WHERE id = ?1", params![event.id, now_string()])?;
            tx.commit()?;
            return Err(refuse(
                GatekeeperRefusal::SupersededByOperator,
                "The work item changed after the event snapshot.",
            ));
        }
        tx.execute(
            "INSERT INTO gatekeeper_mutation_context (singleton, event_id) VALUES (1, ?1)",
            [&event.id],
        )?;
        let last_task_row: i64 = tx.query_row("SELECT COALESCE(MAX(rowid), 0) FROM tasks", [], |row| row.get(0))?;
        let mut pending = PendingEvents::new();
        tx.execute_batch("SAVEPOINT gatekeeper_apply")?;
        let (result, kind, target, detail) = match apply(&tx, &mut pending, &event) {
            Ok(outcome) => {
                tx.execute_batch("RELEASE SAVEPOINT gatekeeper_apply")?;
                outcome
            }
            Err(error)
                if error
                    .downcast_ref::<GatekeeperError>()
                    .is_some_and(|e| e.reason == GatekeeperRefusal::SupersededByOperator) =>
            {
                tx.execute_batch("ROLLBACK TO SAVEPOINT gatekeeper_apply; RELEASE SAVEPOINT gatekeeper_apply;")?;
                tx.execute("DELETE FROM gatekeeper_mutation_context", [])?;
                tx.execute(
                    "UPDATE gatekeeper_events SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = ?2 WHERE id = ?1",
                    params![event.id, now_string()],
                )?;
                tx.commit()?;
                return Err(error);
            }
            Err(error)
                if error
                    .downcast_ref::<GatekeeperError>()
                    .is_some_and(|e| e.reason == GatekeeperRefusal::QuestionWithdrawn) =>
            {
                let summary = error
                    .downcast_ref::<GatekeeperError>()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "question withdrawn: unknown".to_owned());
                tx.execute_batch("ROLLBACK TO SAVEPOINT gatekeeper_apply; RELEASE SAVEPOINT gatekeeper_apply;")?;
                tx.execute("DELETE FROM gatekeeper_mutation_context", [])?;
                tx.execute(
                    "UPDATE gatekeeper_events
                     SET state = 'resolved',
                         disposition = 'question_withdrawn',
                         decision_summary = ?2,
                         resolved_at = ?3
                     WHERE id = ?1",
                    params![event.id, summary, now_string()],
                )?;
                tx.commit()?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let created = {
            let mut statement = tx.prepare("SELECT id, autostart FROM tasks WHERE rowid > ?1")?;
            statement
                .query_map([last_task_row], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let prior_count: i64 = tx.query_row("SELECT COUNT(*) FROM gatekeeper_actions WHERE gatekeeper_event_id = ?1 AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision')", [&event.id], |row| row.get(0))?;
        if prior_count + created.len() as i64 > 1 {
            return Err(refuse(
                GatekeeperRefusal::CreationLimit,
                "An event may create at most one work item, including items created by answers.",
            ));
        }
        for (id, autostart) in created {
            if autostart {
                check_autostart(&tx, &event, &id)?;
            }
            if target != id
                || !matches!(
                    kind,
                    GatekeeperActionKind::CreateFollowup
                        | GatekeeperActionKind::CreatePrerequisite
                        | GatekeeperActionKind::CreateRevision
                )
            {
                record_gatekeeper_action_in_tx(
                    &tx,
                    &event.id,
                    GatekeeperActionKind::CreatePrerequisite,
                    &id,
                    &serde_json::json!({"created_by": kind}).to_string(),
                    &now_string(),
                )?;
            }
        }
        record_gatekeeper_action_in_tx(&tx, &event.id, kind, &target, &detail.to_string(), &now_string())?;
        if let Some(task) = query_task(&tx, &event.work_item_id)? {
            tx.execute("UPDATE gatekeeper_events SET task_description_sha256 = ?2, task_snapshot_updated_at = ?3 WHERE id = ?1",
                params![event.id, task_description_sha256(&task.description), task.updated_at])?;
        }
        tx.execute("DELETE FROM gatekeeper_mutation_context", [])?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(result)
    }
}
