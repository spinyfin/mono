//! The background coordinator's human-gate verb.
//!
//! When the right answer to a worker's question is "not yet: a person has to
//! do something first", the coordinator settles it itself rather than
//! forwarding a yes/no card. It creates a human-driven work item (a gate only
//! a person completes) in the item's project and adds a `blocks` edge so the
//! item waits on it. Resolving the event with an answer-less `answer` outcome
//! then closes the question and parks the item without restarting a worker;
//! completing the gate releases the item through the ordinary dependency
//! cascade. This is the same gate a declining owner answer to a
//! `yes_no_wait` question creates.

use super::*;
use crate::gatekeeper_guard::{ACTOR, refuse, scoped_task};
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{FrontendEvent, GatekeeperEvent, GatekeeperRefusal as Refusal};

pub(crate) fn question_guard_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// What adding a gate did, for the caller's audited transaction.
pub(crate) struct HumanGateAdded {
    pub response: FrontendEvent,
    /// The item that now waits on the gate; the audit action's target.
    pub dependent_id: String,
    pub release_execution_ids: Vec<String>,
}

/// Create the gate and its edge inside the gatekeeper transaction, recording
/// the edge's before and after state in `detail`.
pub(crate) fn add_human_gate_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    (work_item_id, name, brief): (&str, &str, &str),
    detail: &mut serde_json::Value,
) -> Result<HumanGateAdded> {
    let dependent = crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(tx, event, work_item_id, false)?;
    scoped_task(tx, event, &dependent.id)?;
    if dependent.status.is_terminal() {
        return Err(refuse(Refusal::Scope, "A finished item cannot wait on a human gate."));
    }
    boss_protocol::OperatorAnswerType::validate_human_prerequisite(name, brief)
        .map_err(|message| refuse(Refusal::InvalidResolution, message))?;
    crate::gatekeeper_resolution::ensure_human_gate_can_close_question(tx, event)?;
    let creation_provenance = crate::work_provenance::CreationProvenance::builder()
        .source_kind("human_prerequisite")
        .gatekeeper_event_id(&event.id)
        .handled_work_item_id(&event.work_item_id)
        .source_work_item_id(&dependent.id)
        .build();
    let gate = crate::prerequisite_question::insert_prerequisite_in_tx(
        tx,
        &dependent,
        (name, brief),
        true,
        (
            &creation_provenance,
            boss_protocol::CreationTrigger::GatekeeperAction {
                gatekeeper_event_id: event.id.clone(),
            },
        ),
        WriteAttribution {
            actor: ACTOR,
            provenance: Some(&event.id),
        },
    )?;
    let now = now_string();
    let question: Option<String> = tx
        .query_row(
            "SELECT json_extract(question_json, '$.text') FROM operator_questions WHERE id = ?1",
            [&event.operator_question_id],
            |row| row.get(0),
        )
        .optional()?;
    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(now.parse::<i64>()?);
    let description = format!(
        "{}{}",
        dependent.description,
        crate::prerequisite_question::human_confirmation_note(
            question.as_deref().unwrap_or(&dependent.name),
            &gate,
            &timestamp
        )
    );
    crate::description_guard::validate_description_update(&dependent.description, &description, false)?;
    tx.execute(
        "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
        params![dependent.id, description, now],
    )?;
    crate::prerequisite_question::order_project_prerequisites(tx, &dependent, &gate, &now)?;
    let before = crate::gatekeeper_dependency_edges::edge_state(tx, &dependent.id, &gate.id)?;
    let (_, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_with_attribution(
        pending,
        tx,
        &dependent.id,
        &gate.id,
        RELATION_BLOCKS,
        &now,
        WriteAttribution {
            actor: ACTOR,
            provenance: None,
        },
    )?;
    detail["dependent"] = serde_json::json!(dependent.id);
    detail["prerequisite"] = serde_json::json!(gate.id);
    detail["human_gate"] = serde_json::json!(true);
    detail["before"] = before;
    detail["after"] = crate::gatekeeper_dependency_edges::edge_state(tx, &dependent.id, &gate.id)?;
    Ok(HumanGateAdded {
        response: FrontendEvent::WorkItemCreated {
            item: task_to_item(gate),
        },
        dependent_id: dependent.id,
        release_execution_ids: reaped.map(|execution| execution.id).into_iter().collect(),
    })
}

/// True when this event's human gate still blocks the asking item.
pub(crate) fn has_human_gate_in_tx(conn: &Connection, event: &GatekeeperEvent) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions a
            JOIN work_item_dependencies d ON d.dependent_id = a.target_id
                AND d.prerequisite_id = json_extract(a.detail_json, '$.prerequisite') AND d.relation = 'blocks'
            JOIN tasks t ON t.id = d.prerequisite_id
            WHERE a.gatekeeper_event_id = ?1 AND a.action_kind = 'add_dependency' AND a.target_id = ?2
                AND json_extract(a.detail_json, '$.human_gate') = 1
                AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'cancelled'))",
        params![event.id, event.work_item_id],
        |row| row.get(0),
    )?)
}
