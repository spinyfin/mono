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
use boss_protocol::{FrontendEvent, GatekeeperEvent, GatekeeperRefusal as Refusal};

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
        &creation_provenance,
        crate::task_status_audit::WriteAttribution {
            actor: ACTOR,
            provenance: Some(&event.id),
        },
    )?;
    let now = now_string();
    crate::prerequisite_question::order_project_prerequisites(tx, &dependent, &gate, &now)?;
    let before = crate::gatekeeper_dependency_edges::edge_state(tx, &dependent.id, &gate.id)?;
    let (_, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
        pending,
        tx,
        &dependent.id,
        &gate.id,
        RELATION_BLOCKS,
        &now,
        ACTOR,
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
