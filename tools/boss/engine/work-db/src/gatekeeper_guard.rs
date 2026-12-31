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

pub(crate) fn ensure_autonomous_resolution_allowed(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
) -> Result<()> {
    if event.trigger_kind != boss_protocol::GatekeeperTriggerKind::FollowupProposals
        && crate::gatekeeper::consecutive_autonomous_resolutions_in_tx(conn, &event.work_item_id)?
            >= crate::gatekeeper::MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS
    {
        return Err(refuse(
            GatekeeperRefusal::InvalidResolution,
            "The autonomous resolution limit requires forwarding or raising a human card.",
        ));
    }
    Ok(())
}

pub(crate) fn load_event(conn: &Connection, id: &str) -> Result<GatekeeperEvent> {
    if crate::fleet_episodes::is_fleet_event(id) {
        return crate::fleet_episodes::load(conn, id)?
            .as_ref()
            .map(crate::fleet_episodes::event)
            .transpose()?
            .ok_or_else(|| refuse(GatekeeperRefusal::EventRequired, "Fleet episode not found."));
    }
    conn.query_row(
        &format!("{GATEKEEPER_EVENT_SELECT} WHERE id = ?1"),
        [id],
        map_gatekeeper_event,
    )
    .optional()?
    .ok_or_else(|| refuse(GatekeeperRefusal::EventRequired, "No active gatekeeper event exists."))
}

pub(crate) fn check_active_turn(event: &GatekeeperEvent, binding: &GatekeeperBinding) -> Result<()> {
    if event.disposition == Some(GatekeeperDisposition::SupersededByOperator) {
        return Err(refuse(
            GatekeeperRefusal::SupersededByOperator,
            "A human or interactive coordinator edit superseded this event.",
        ));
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
    Ok(())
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
    let routed = crate::bg_cross_product_target::created_in_this_event(conn, event, id)?;
    if (task.product_id != event.product_id && !routed) || (task.id != event.work_item_id && !created) {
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

fn check_over_limit_split_autostart(conn: &Connection, event: &GatekeeperEvent, id: &str) -> Result<()> {
    if id == event.work_item_id {
        return Ok(());
    }
    // In an enacted multi-piece split (`P_1 -> P_2 -> ... -> asking_item`, or
    // an in-review parent's continuation revision gated on `P_k`), every
    // autostarting piece must transitively block `event.work_item_id` or its
    // continuation revision.
    let linked: bool = conn.query_row(
        "WITH RECURSIVE prereqs(id) AS (
             SELECT prerequisite_id FROM work_item_dependencies
              WHERE relation = 'blocks'
                AND (dependent_id = ?1
                     OR dependent_id IN (SELECT id FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL))
             UNION
             SELECT d.prerequisite_id
               FROM work_item_dependencies d
               JOIN prereqs p ON d.dependent_id = p.id
              WHERE d.relation = 'blocks'
         )
         SELECT EXISTS (
             SELECT 1 FROM prereqs WHERE id = ?2
             UNION ALL
             SELECT 1 FROM tasks WHERE id = ?2 AND parent_task_id = ?1 AND deleted_at IS NULL
         )",
        params![event.work_item_id, id],
        |row| row.get(0),
    )?;
    if !linked {
        return Err(refuse(
            GatekeeperRefusal::Scope,
            "Every autostarting split piece must transitively block the asking item.",
        ));
    }
    Ok(())
}

impl WorkDb {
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
        if crate::fleet_episodes::is_fleet_event(&binding.event_id) {
            let episode = crate::fleet_episodes::check_active(&tx, binding)?;
            let event = crate::fleet_episodes::event(&episode)?;
            let mut pending = PendingEvents::new();
            let (result, kind, target, detail) = apply(&tx, &mut pending, &event)?;
            if kind != GatekeeperActionKind::RetryCiJob {
                return Err(refuse(
                    GatekeeperRefusal::Scope,
                    "Fleet reviews permit only existing CI remedies and fleet resolution.",
                ));
            }
            tx.execute("INSERT INTO fleet_episode_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![next_id("fla"), event.id, kind.as_str(), target, detail.to_string(), now_string()])?;
            tx.commit()?;
            return Ok(result);
        }
        let event = load_event(&tx, &binding.event_id)?;
        if event.disposition == Some(GatekeeperDisposition::QuestionWithdrawn) {
            return Err(refuse(
                GatekeeperRefusal::EventRequired,
                event
                    .decision_summary
                    .as_deref()
                    .unwrap_or("question withdrawn: unknown reason"),
            ));
        }
        if event.disposition == Some(GatekeeperDisposition::Answered) {
            let answered_by_edge: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE id = ?1 AND answered_by = 'dependency_edge')",
                [event.operator_question_id.as_deref()],
                |row| row.get(0),
            )?;
            if answered_by_edge {
                return Err(refuse(
                    GatekeeperRefusal::EventRequired,
                    "The dependency edge already answered this event.",
                ));
            }
        }
        check_active_turn(&event, binding)?;
        let task = query_task(&tx, &event.work_item_id)?;
        let snapshot_stale = task.as_ref().is_none_or(|task| {
            task.deleted_at.is_some() || task_description_sha256(&task.description) != event.task_description_sha256
        });
        if snapshot_stale {
            tx.execute(
                "UPDATE gatekeeper_events
                 SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = ?2,
                     decision_summary = CASE
                         WHEN COALESCE(decision_summary, '') = '' THEN ?3
                         ELSE decision_summary || char(10) || ?3
                     END
                 WHERE id = ?1",
                params![
                    event.id,
                    now_string(),
                    "Superseded because the work item changed after the event snapshot"
                ],
            )?;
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
                    "UPDATE gatekeeper_events
                     SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = ?2,
                         decision_summary = CASE
                             WHEN COALESCE(decision_summary, '') = '' THEN ?3
                             ELSE decision_summary || char(10) || ?3
                         END
                     WHERE id = ?1",
                    params![
                        event.id,
                        now_string(),
                        "Superseded by an operator edit while the action was being applied"
                    ],
                )?;
                tx.commit()?;
                return Err(error);
            }
            Err(error)
                if error
                    .downcast_ref::<crate::bg_cross_product_target::RepoMismatch>()
                    .is_some() =>
            {
                // A refused start must retain its hold, without committing any
                // other effects of the refused coordinator mutation.
                tx.execute_batch("ROLLBACK TO gatekeeper_apply; RELEASE gatekeeper_apply")?;
                tx.execute("DELETE FROM gatekeeper_mutation_context", [])?;
                let mut held = PendingEvents::new();
                let mismatch = error
                    .downcast_ref::<crate::bg_cross_product_target::RepoMismatch>()
                    .unwrap();
                crate::bg_cross_product_target::hold_for_repo_mismatch(
                    &tx,
                    &mut held,
                    &mismatch.work_item_id,
                    mismatch,
                )?;
                self.commit_pending(tx, held)?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::DeferredScope
            && kind != GatekeeperActionKind::WriteNotes
            && (!matches!(
                kind,
                GatekeeperActionKind::ResolveEvent | GatekeeperActionKind::RaiseCard
            ) || detail.get("verdict").is_none())
        {
            return Err(refuse(
                GatekeeperRefusal::Scope,
                "Deferred scope can only be changed through its recorded triage verdict.",
            ));
        }
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::RequiredHumanSetup
            && kind != GatekeeperActionKind::WriteNotes
            && (kind != GatekeeperActionKind::ResolveEvent || detail.get("verdict").is_none())
        {
            return Err(refuse(
                GatekeeperRefusal::Scope,
                "Required human setup can only change through its recorded review verdict.",
            ));
        }
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::CandidateReview
            && kind != GatekeeperActionKind::WriteNotes
            && (!matches!(
                kind,
                GatekeeperActionKind::ResolveEvent | GatekeeperActionKind::RaiseCard
            ) || detail.get("verdict").is_none())
        {
            return Err(refuse(
                GatekeeperRefusal::Scope,
                "A stored candidate can only be changed through its recorded review verdict.",
            ));
        }
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::ProjectPlanReview
            && !matches!(
                kind,
                GatekeeperActionKind::WriteNotes
                    | GatekeeperActionKind::SearchBossBugs
                    | GatekeeperActionKind::FileBossBug
                    | GatekeeperActionKind::LinkBossBug
            )
            && (!matches!(
                kind,
                GatekeeperActionKind::ResolveEvent | GatekeeperActionKind::RaiseCard
            ) || detail.get("verdict").is_none())
        {
            return Err(refuse(
                GatekeeperRefusal::Scope,
                "Project plan editorial review can only record its verdict; it cannot modify tasks or rewrite the plan.",
            ));
        }
        let mut created = {
            let mut statement = tx.prepare("SELECT id, autostart, created_via FROM tasks WHERE rowid > ?1")?;
            statement
                .query_map([last_task_row], |row| {
                    let via: String = row.get(2)?;
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, via))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let prior_count: i64 = tx.query_row("SELECT COUNT(*) FROM gatekeeper_actions WHERE gatekeeper_event_id = ?1 AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision')", [&event.id], |row| row.get(0))?;
        let is_bug_filing = kind == GatekeeperActionKind::FileBossBug;
        let is_over_limit_split =
            kind == GatekeeperActionKind::ResolveEvent && detail.get("over_limit_split").is_some();
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::CandidateReview && !created.is_empty() {
            return Err(refuse(
                GatekeeperRefusal::CreationLimit,
                "Candidate review must not create a work item.",
            ));
        }
        if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::ProjectPlanReview
            && !is_bug_filing
            && !created.is_empty()
        {
            return Err(refuse(
                GatekeeperRefusal::CreationLimit,
                "Project plan editorial review must not create work items.",
            ));
        }
        // Answering a left-out work card files the work that card named. It
        // waits for the originating PR, so the limits below on work the
        // coordinator starts itself do not apply to it.
        created.retain(|(_, _, via)| !via.starts_with(boss_protocol::CREATED_VIA_CANDIDATE_PREFIX));
        let is_followup_triage =
            event.trigger_kind == boss_protocol::GatekeeperTriggerKind::FollowupProposals && !is_bug_filing;
        if is_bug_filing && (created.len() != 1 || created[0].0 != target || !created[0].1) {
            return Err(refuse(
                GatekeeperRefusal::CreationLimit,
                "A Boss bug filing must create exactly its one autostarting chore.",
            ));
        }
        if is_followup_triage {
            if created.len() > 1 {
                return Err(refuse(
                    GatekeeperRefusal::CreationLimit,
                    "A follow-up triage action may create at most one work item.",
                ));
            }
            // A repair keeps the old item's autostart; it is not a newly
            // filed follow-up and must not trip this triage hold.
            if kind != GatekeeperActionKind::RepairMisfiledItem && created.iter().any(|(_, autostart, _)| *autostart) {
                return Err(refuse(
                    GatekeeperRefusal::Scope,
                    "Follow-up tasks created by automatic triage must have autostart off.",
                ));
            }
        } else if is_over_limit_split {
            if created.len() > 9 {
                return Err(refuse(
                    GatekeeperRefusal::CreationLimit,
                    "An over-limit split may create at most 8 prerequisite items.",
                ));
            }
        } else if !is_bug_filing && prior_count + created.len() as i64 > 1 {
            let replacing_own_creation =
                if kind == GatekeeperActionKind::RepairMisfiledItem && prior_count == 1 && created.len() == 1 {
                    match detail.pointer("/repair/old_item").and_then(|value| value.as_str()) {
                        Some(old) => tx.query_row(
                            "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
                          WHERE gatekeeper_event_id = ?1 AND target_id = ?2
                            AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision'))",
                            params![event.id, old],
                            |row| row.get(0),
                        )?,
                        None => false,
                    }
                } else {
                    false
                };
            if !replacing_own_creation {
                return Err(refuse(
                    GatekeeperRefusal::CreationLimit,
                    "An event may create at most one work item, including items created by answers.",
                ));
            }
        }
        for (id, autostart, _) in created {
            // A repair replaces an item that was already queued for dispatch,
            // so it grants no new autonomy and keeps the old autostart setting.
            if autostart && !is_bug_filing && kind != GatekeeperActionKind::RepairMisfiledItem {
                if is_over_limit_split {
                    check_over_limit_split_autostart(&tx, &event, &id)?;
                } else {
                    check_autostart(&tx, &event, &id)?;
                }
            }
            if target != id
                || !matches!(
                    kind,
                    GatekeeperActionKind::FileBossBug
                        | GatekeeperActionKind::CreateFollowup
                        | GatekeeperActionKind::CreatePrerequisite
                        | GatekeeperActionKind::CreateRevision
                        | GatekeeperActionKind::RaiseCard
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
