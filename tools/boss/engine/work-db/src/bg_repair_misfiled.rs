//! Repair an item filed in the wrong product, for the background coordinator.
//!
//! The coordinator names the product or repository that owns the work. In one
//! transaction the engine creates the replacement there with the same brief,
//! effort, reasoning and autostart setting, moves the dependency edges to it
//! (every new edge is in place before any old one is removed, so nothing is
//! released early), closes open worker questions on the old item and archives
//! it with a reason that names the replacement. Any failure rolls the whole
//! operation back. An item with a live run or a pull request is left for the
//! owner. A project member is repaired as a chore in the owning product; the
//! moved edges keep the project's dependent gated, and the action records that
//! the replacement is outside the project.

use super::*;
use crate::bg_cross_product_target::{creation_allowed, declare_target_repo_in_tx, resolve_creation_target};
use crate::gatekeeper_guard::{ACTOR, refuse};
use crate::task_status_audit::WriteAttribution;
use boss_protocol::{FrontendEvent, GatekeeperActionKind as Kind, GatekeeperEvent, GatekeeperRefusal as Refusal};

/// The coordinator's naming of the item to repair and where it belongs.
pub(crate) struct RepairRequest<'a> {
    pub item_id: &'a str,
    pub product_id: Option<&'a str>,
    pub target_repo: Option<&'a str>,
    pub reason: &'a str,
}

/// What a repair produced, for the audit row and the caller.
pub(crate) struct Repaired {
    pub response: FrontendEvent,
    pub replacement_id: String,
    pub release_execution_ids: Vec<String>,
    pub detail: serde_json::Value,
}

/// An old item the repair would leave behind, or why it cannot be repaired.
fn check_repairable(tx: &Connection, event: &GatekeeperEvent, old: &Task) -> Result<Vec<String>> {
    let to_owner = "Forward this to the owner as a decision card; do not repair it here.";
    if old.product_id != event.product_id {
        return Err(refuse(
            Refusal::Scope,
            "Only an item in the asking product can be repaired.",
        ));
    }
    let linked: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM work_item_dependencies
          WHERE (dependent_id = ?1 AND prerequisite_id = ?2) OR (dependent_id = ?2 AND prerequisite_id = ?1))
         OR EXISTS (SELECT 1 FROM gatekeeper_actions WHERE gatekeeper_event_id = ?3 AND target_id = ?2
          AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision'))",
        params![event.work_item_id, old.id, event.id],
        |row| row.get(0),
    )?;
    if old.id != event.work_item_id && !linked {
        return Err(refuse(
            Refusal::Scope,
            "The item is neither the event's item, linked to it by a dependency, nor created by this event.",
        ));
    }
    if matches!(old.status, TaskStatus::Done | TaskStatus::Archived) {
        return Err(refuse(Refusal::Scope, "The item is already closed."));
    }
    if old.pr_url.as_deref().is_some_and(|url| !url.trim().is_empty())
        || old.parent_task_id.is_some()
        || tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL)",
            [&old.id],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(refuse(
            Refusal::HumanOnly,
            format!("The item has a pull request or revisions, so it cannot be replaced. {to_owner}"),
        ));
    }
    let mut queued = Vec::new();
    let mut stmt = tx.prepare("SELECT id, status FROM work_executions WHERE work_item_id = ?1")?;
    let rows = stmt.query_map([&old.id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, status) = row?;
        let status: ExecutionStatus = status.parse().map_err(anyhow::Error::msg)?;
        if status.is_terminal() {
            continue;
        }
        if matches!(
            status,
            ExecutionStatus::Queued | ExecutionStatus::Ready | ExecutionStatus::WaitingDependency
        ) {
            queued.push(id);
        } else {
            return Err(refuse(
                Refusal::HumanOnly,
                format!("The item has a live or starting run. {to_owner}"),
            ));
        }
    }
    Ok(queued)
}

impl WorkDb {
    pub(crate) fn repair_misfiled_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        event: &GatekeeperEvent,
        request: RepairRequest<'_>,
    ) -> Result<Repaired> {
        let RepairRequest {
            item_id,
            product_id,
            target_repo,
            reason,
        } = request;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(refuse(Refusal::InvalidResolution, "A repair requires a reason."));
        }
        if !creation_allowed(tx)? {
            return Err(refuse(
                Refusal::Scope,
                "Background repair of a misfiled item is disabled (`bg_cross_product_creation` is off).",
            ));
        }
        let old = crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(tx, event, item_id, false)?;
        let queued = check_repairable(tx, event, &old)?;
        let named_product = product_id.unwrap_or(&old.product_id);
        let Some(target) = resolve_creation_target(tx, &old.product_id, named_product, target_repo)? else {
            return Err(refuse(
                Refusal::Scope,
                "Name the product or repository that owns the work; the item is already in the product it names.",
            ));
        };
        if !target.cross_product {
            return Err(refuse(
                Refusal::Scope,
                "Name the product or repository that owns the work; the item is already in the product it names.",
            ));
        }
        let new_product_id = target.product.id.clone();

        let now = now_string();
        let provenance = crate::work_provenance::CreationProvenance::builder()
            .source_kind("gatekeeper_repair")
            .gatekeeper_event_id(&event.id)
            .handled_work_item_id(&event.work_item_id)
            .source_work_item_id(&old.id)
            .reason(format!(
                "Replaces {} ({}), which was filed in the wrong product: {reason}",
                old.short_label(),
                old.id
            ))
            .build();
        // A project member is replaced by a product-level chore. Copied kind
        // would leave a `project_task` with no project; other kinds stay.
        let left_project = old.project_id.clone();
        let input = CreateChoreInput::builder()
            .product_id(&new_product_id)
            .name(&old.name)
            .description(old.description.clone())
            .autostart(old.autostart)
            .deferred(old.deferred)
            .human_driven(old.human_driven)
            .maybe_kind_override(left_project.is_none().then_some(old.kind.clone()))
            .maybe_effort_level(old.effort_level)
            .maybe_effort_matched_rule(old.effort_matched_rule.clone())
            .maybe_effort_reasons(old.effort_reasons.clone())
            .maybe_model_override(old.model_override.clone())
            .maybe_reasoning(old.reasoning)
            .maybe_driver(old.driver.clone())
            .priority(old.priority)
            .created_via(ACTOR)
            .build();
        let replacement = insert_chore_in_tx_with_creation_provenance(
            tx,
            input,
            ACTOR,
            Some(&event.id),
            Some(&provenance),
            boss_protocol::CreationTrigger::GatekeeperAction {
                gatekeeper_event_id: event.id.clone(),
            },
        )?;
        let declared = target
            .named_repo
            .as_deref()
            .or(target.product.repo_remote_url.as_deref());
        if let Some(repo) = declared {
            declare_target_repo_in_tx(tx, &replacement.id, repo, ACTOR, Some(&event.id))?;
        }

        // Every new edge first; the old ones go only after all are in place.
        // Neighbours that are archived or deleted cannot be re-linked, so those
        // edges drop with the old item rather than rolling the repair back.
        let edges = crate::work_dependencies::list_edges_touching(tx, &old.id)?;
        let mut release = Vec::new();
        let mut moved = Vec::new();
        let mut not_carried = Vec::new();
        for edge in &edges {
            let other = if edge.dependent_id == old.id {
                edge.prerequisite_id.as_str()
            } else {
                edge.dependent_id.as_str()
            };
            if let Some(reason) = neighbor_not_carried(tx, other)? {
                not_carried.push(serde_json::json!({
                    "dependent": edge.dependent_id,
                    "prerequisite": edge.prerequisite_id,
                    "relation": edge.relation,
                    "reason": reason,
                }));
                continue;
            }
            let (dependent, prerequisite) = if edge.dependent_id == old.id {
                (replacement.id.clone(), edge.prerequisite_id.clone())
            } else {
                (edge.dependent_id.clone(), replacement.id.clone())
            };
            let (_, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_with_attribution(
                pending,
                tx,
                &dependent,
                &prerequisite,
                &edge.relation,
                &now,
                WriteAttribution {
                    actor: ACTOR,
                    provenance: None,
                },
            )?;
            release.extend(reaped.map(|execution| execution.id));
            moved.push(serde_json::json!({
                "dependent": dependent,
                "prerequisite": prerequisite,
                "relation": edge.relation,
                "replaces": {"dependent": edge.dependent_id, "prerequisite": edge.prerequisite_id},
            }));
        }
        for edge in &edges {
            deps::delete_edge(tx, &edge.dependent_id, &edge.prerequisite_id, &edge.relation)?;
        }
        for edge in &moved {
            crate::gatekeeper::record_gatekeeper_action_in_tx(
                tx,
                &event.id,
                Kind::AddDependency,
                edge["dependent"].as_str().unwrap_or_default(),
                &serde_json::json!({
                    "dependent": edge["dependent"],
                    "prerequisite": edge["prerequisite"],
                    "via": "repair_misfiled_item",
                })
                .to_string(),
                &now,
            )?;
        }

        for execution_id in &queued {
            crate::executions_runs::cancel_execution_in_tx(
                tx,
                pending,
                execution_id,
                CancelExecutionOpts {
                    reason: Some(format!("replaced by {}", replacement.id)),
                    queued_only: true,
                    ..Default::default()
                },
            )?;
            release.push(execution_id.clone());
        }
        // Worker questions on the old item close with it. When the event's
        // own item is the one being replaced, withdraw its bound question
        // with `gatekeeper_replaced` so the event stays evaluating and the
        // later answer-less resolve can finish.
        let event_question = event.operator_question_id.clone().unwrap_or_default();
        let mut closed = Vec::new();
        if old.id == event.work_item_id && !event_question.is_empty() {
            let n = tx.execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'gatekeeper_replaced'
                 WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')",
                [&event_question],
            )?;
            if n > 0 {
                closed.push(event_question.clone());
            }
        }
        let others: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM operator_questions
                 WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper') AND id != ?2",
            )?;
            let rows = stmt.query_map(params![old.id, event_question], |row| row.get(0))?;
            collect_rows(rows)?
        };
        for id in &others {
            tx.execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'item_closed' WHERE id = ?1",
                [id],
            )?;
        }
        closed.extend(others);

        let archived_reason = format!(
            "Filed in the wrong product; replaced by {} in product `{}` ({}): {reason}",
            replacement.short_label(),
            target.product.slug,
            replacement.id
        );
        self.update_task_in_tx(
            tx,
            pending,
            &old.id,
            WorkItemPatch::builder()
                .status("archived")
                .archived_reason(archived_reason.clone())
                .build(),
            WriteAttribution {
                actor: ACTOR,
                provenance: Some(&event.id),
            },
        )?;
        stage_task_board_change(pending, tx, &replacement.id)?;

        let detail = serde_json::json!({
            "product_id": target.product.id,
            "repair": {
                "old_item": old.id,
                "replacement": replacement.id,
                "reason": reason,
                "archived_reason": archived_reason,
                "product_id": target.product.id,
                "product_slug": target.product.slug,
                "repository": declared,
                "deferred": old.deferred,
                "human_driven": old.human_driven,
                "kind": old.kind.as_str(),
                "edges_moved": moved,
                "edges_not_carried": not_carried,
                "questions_closed": closed,
                "executions_cancelled": queued,
                "left_project": left_project,
                "replacement_outside_project": left_project.is_some(),
            },
            "routed_target": {
                "product_id": target.product.id,
                "product_slug": target.product.slug,
                "repository": declared,
                "cross_product": target.cross_product,
                "originating_item": event.work_item_id,
            },
        });
        Ok(Repaired {
            replacement_id: replacement.id.clone(),
            response: FrontendEvent::WorkItemCreated {
                item: task_to_item(replacement),
            },
            release_execution_ids: release,
            detail,
        })
    }
}

/// Why an edge neighbour cannot be re-linked onto the replacement.
fn neighbor_not_carried(tx: &Connection, id: &str) -> Result<Option<&'static str>> {
    match query_task(tx, id)? {
        None => Ok(Some("deleted")),
        Some(task) if task.deleted_at.is_some() => Ok(Some("deleted")),
        Some(task) if matches!(task.status, TaskStatus::Archived) => Ok(Some("archived")),
        Some(_) => Ok(None),
    }
}

/// True when this event already repaired its own asking item.
pub(crate) fn repaired_event_item(conn: &Connection, event: &GatekeeperEvent) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
          WHERE gatekeeper_event_id = ?1 AND action_kind = 'repair_misfiled_item'
            AND json_extract(detail_json, '$.repair.old_item') = ?2)",
        params![event.id, event.work_item_id],
        |row| row.get(0),
    )?)
}
