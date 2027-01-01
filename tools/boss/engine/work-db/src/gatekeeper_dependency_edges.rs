//! Audited dependency-edge changes made inside a background coordinator event.
//!
//! The background coordinator may add a prerequisite to the asking item (see
//! `apply_gatekeeper_mutation`) and, here, drop a spurious edge that stands in
//! the way, for example one that makes the fix it needs to link a cycle. Each
//! change records the edge, the reason and the state on both sides in the
//! event's `gatekeeper_actions` row.
use super::*;
use crate::gatekeeper_guard::{ACTOR, refuse};
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{
    ChoiceDisposition, FrontendEvent, GatekeeperEvent, GatekeeperRefusal as Refusal, OperatorAnswerType,
    OperatorQuestion, RemoveDependencyInput,
};
use serde_json::{Value, json};

/// The edge and its dependent's gating state, recorded before and after an
/// audited change.
pub(crate) fn edge_state(conn: &Connection, dependent_id: &str, prerequisite_id: &str) -> Result<Value> {
    let edge = deps::query_edge(conn, dependent_id, prerequisite_id, RELATION_BLOCKS)?;
    let dependent = query_task(conn, dependent_id)?;
    Ok(json!({
        "edge_present": edge.is_some(),
        "edge_created_at": edge.map(|edge| edge.created_at),
        "dependent_status": dependent.as_ref().map(|task| task.status.to_string()),
        "dependent_blocked_reason": dependent.and_then(|task| task.blocked_reason),
    }))
}

/// Whether an in-scope edge may reach into another product. On unless the
/// `bg_coordinator_cross_product_edge_removal` flag was turned off.
fn cross_product_removal_enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG],
        |row| row.get(0),
    )?)
}

/// An edge is in scope when one endpoint is on the event item's PR chain (the
/// item, its chain root, or another revision of that root). The edge then
/// links that work to one of its own prerequisites or dependents, whichever
/// product the other end belongs to; edges elsewhere in the graph stay out of
/// reach.
fn check_edge_scope(conn: &Connection, event: &GatekeeperEvent, dependent: &Task, prerequisite: &Task) -> Result<()> {
    let crosses_products = dependent.product_id != event.product_id || prerequisite.product_id != event.product_id;
    if crosses_products && !cross_product_removal_enabled(conn)? {
        return Err(refuse(
            Refusal::Scope,
            "Dependency changes must stay in the asking product.",
        ));
    }
    let root = crate::chain_helpers::chain_root(conn, &event.work_item_id)?;
    for id in [&dependent.id, &prerequisite.id] {
        if crate::chain_helpers::chain_root(conn, id)? == root {
            return Ok(());
        }
    }
    Err(refuse(
        Refusal::Scope,
        "The edge does not touch the active event's item or its pull request chain.",
    ))
}

/// Removing a wait that an open card offers as an owner choice stays the
/// owner's decision (`remove_dependency` is an owner-only disposition).
fn refuse_owner_offered_removal(conn: &Connection, dependent_id: &str, prerequisite_id: &str) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT question_json FROM operator_questions
         WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')",
    )?;
    let questions = statement
        .query_map([dependent_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for json in questions {
        let Ok(question) = serde_json::from_str::<OperatorQuestion>(&json) else {
            continue;
        };
        let OperatorAnswerType::MultipleChoice { options, .. } = &question.answer_type else {
            continue;
        };
        if options.iter().any(|option| {
            option.disposition == ChoiceDisposition::RemoveDependency
                && option.target.as_deref() == Some(prerequisite_id)
        }) {
            return Err(refuse(
                Refusal::HumanOnly,
                "An open card offers removing this wait as the owner's choice; forward it instead.",
            ));
        }
    }
    Ok(())
}

/// Resolve a task selector inside a gatekeeper transaction. Bare short ids
/// (`T<n>`) are scoped to `event.product_id` rather than the app's selected
/// product; explicit cross-product selectors (`slug/n`, `prod_.../n`, or a
/// full `task_...` id) still resolve so the caller's scope check refuses them
/// with `Refusal::Scope`.
pub(crate) fn resolve_edge_task_in_event(
    conn: &Connection,
    event: &GatekeeperEvent,
    selector: &str,
    include_deleted: bool,
) -> Result<Task> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        bail!("could not resolve id: empty selector");
    }
    let id = match boss_protocol::parse_work_item_selector(trimmed) {
        boss_protocol::WorkItemSelector::ShortId(n) => {
            let candidates =
                crate::dep_helpers::lookup_short_id_candidates(conn, n, Some(&event.product_id), include_deleted)?;
            match candidates.len() {
                0 => bail!(
                    "could not resolve id {trimmed}: {}",
                    boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER
                ),
                1 => candidates.into_iter().next().unwrap().id,
                _ => bail!(
                    "{}",
                    crate::dep_helpers::format_short_id_ambiguous(trimmed, &candidates)
                ),
            }
        }
        boss_protocol::WorkItemSelector::ProductShortId { product_slug, n } => {
            let product_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM products WHERE slug = ?1 OR id = ?1",
                    params![product_slug],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(pid) = product_id else {
                bail!(
                    "could not resolve id {trimmed}: {}",
                    boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER
                );
            };
            let candidates = crate::dep_helpers::lookup_short_id_candidates(conn, n, Some(&pid), include_deleted)?;
            match candidates.len() {
                0 => bail!(
                    "could not resolve id {trimmed}: {}",
                    boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER
                ),
                1 => candidates.into_iter().next().unwrap().id,
                _ => bail!(
                    "{}",
                    crate::dep_helpers::format_short_id_ambiguous(trimmed, &candidates)
                ),
            }
        }
        boss_protocol::WorkItemSelector::PrimaryId(_) | boss_protocol::WorkItemSelector::Other(_) => {
            if trimmed.starts_with("task_") {
                trimmed.to_owned()
            } else {
                bail!(
                    "unsupported selector {trimmed:?}; pass a full task id (task_<hex>) or friendly selector (T<n>, slug/n)."
                );
            }
        }
    };
    let task = query_task(conn, &id)?.ok_or_else(|| anyhow::anyhow!("unknown task: {trimmed}"))?;
    if !include_deleted && task.deleted_at.is_some() {
        return Err(refuse(Refusal::Scope, "The target item is unavailable."));
    }
    Ok(task)
}

/// Drop one `blocks` edge under the active event. Returns the response, the
/// audited target (the dependent) and the action detail.
pub(crate) fn remove_edge_in_gatekeeper_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    event: &GatekeeperEvent,
    input: RemoveDependencyInput,
) -> Result<(FrontendEvent, String, Value)> {
    let relation = input
        .relation
        .as_deref()
        .map(str::trim)
        .filter(|relation| !relation.is_empty())
        .unwrap_or(RELATION_BLOCKS);
    if relation != RELATION_BLOCKS {
        return Err(refuse(Refusal::Scope, "Only blocks dependencies are permitted."));
    }
    let reason = input
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| {
            refuse(
                Refusal::InvalidResolution,
                "Removing a dependency requires a reason (--reason).",
            )
        })?
        .to_owned();
    let dependent = resolve_edge_task_in_event(tx, event, &input.dependent, false)?;
    // Match the human `depend rm` path by tolerating a tombstoned prerequisite
    // so historical edges pointing at deleted items can still be cleaned up.
    let prerequisite = resolve_edge_task_in_event(tx, event, &input.prerequisite, true)?;
    check_edge_scope(tx, event, &dependent, &prerequisite)?;
    if deps::query_edge(tx, &dependent.id, &prerequisite.id, RELATION_BLOCKS)?.is_none() {
        return Err(refuse(Refusal::InvalidResolution, "No such dependency edge exists."));
    }
    refuse_owner_offered_removal(tx, &dependent.id, &prerequisite.id)?;
    let before = edge_state(tx, &dependent.id, &prerequisite.id)?;
    deps::delete_edge(tx, &dependent.id, &prerequisite.id, RELATION_BLOCKS)?;
    crate::dep_helpers::maybe_engine_unblock_dependent_with_attribution(
        pending,
        tx,
        &dependent.id,
        &now_string(),
        WriteAttribution {
            actor: ACTOR,
            provenance: None,
        },
    )?;
    let after = edge_state(tx, &dependent.id, &prerequisite.id)?;
    let mut detail = json!({
        "type": "remove_dependency",
        "dependent": dependent.id,
        "prerequisite": prerequisite.id,
        "relation": RELATION_BLOCKS,
        "reason": reason,
        "before": before,
        "after": after,
    });
    // The app refreshes the board of each product an action names.
    if let Some(other) = [&dependent.product_id, &prerequisite.product_id]
        .into_iter()
        .find(|product| **product != event.product_id)
    {
        detail["product_id"] = json!(other);
    }
    Ok((
        FrontendEvent::DependencyRemoved {
            dependent_id: dependent.id.clone(),
            prerequisite_id: prerequisite.id,
            relation: RELATION_BLOCKS.to_owned(),
            removed: true,
        },
        dependent.id,
        detail,
    ))
}
