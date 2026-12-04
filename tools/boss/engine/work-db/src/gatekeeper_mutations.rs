//! Reuse ordinary mutation helpers within the gatekeeper's audited transaction.
use super::*;
use crate::gatekeeper_guard::{ACTOR, GatekeeperBinding, check_autostart, refuse, scoped_task};
use boss_protocol::{FrontendEvent, FrontendRequest, GatekeeperActionKind as Kind, GatekeeperRefusal as Refusal};

pub struct GatekeeperMutationResult {
    pub response: FrontendEvent,
    pub release_execution_ids: Vec<String>,
}

fn creation_allowed(conn: &Connection, event: &boss_protocol::GatekeeperEvent) -> Result<()> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM gatekeeper_actions WHERE gatekeeper_event_id = ?1
         AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision')",
        [&event.id],
        |row| row.get(0),
    )?;
    if count != 0 {
        return Err(refuse(
            Refusal::CreationLimit,
            "An event may create at most one work item.",
        ));
    }
    Ok(())
}

/// Mirror the `UpdateWorkItem` allowlist on gatekeeper creation: refuse
/// duplicate-guard bypasses, human-driven/deferred flags, unaudited
/// create-time dependency edges, and repo/driver/model/reasoning/priority
/// overrides. Dependencies must be routed through the audited `AddDependency`
/// verb so every edge is recorded in `gatekeeper_actions`.
fn refuse_forbidden_create_fields(label: &str, checks: &[(&str, bool)]) -> Result<()> {
    if let Some((field, _)) = checks.iter().find(|(_, forbidden)| *forbidden) {
        return Err(refuse(Refusal::Scope, format!("{label} cannot set {field}.")));
    }
    Ok(())
}

fn task_id(conn: &Connection, selector: &str) -> Result<String> {
    crate::revision_helpers::resolve_task_id_from_selector(conn, selector)
}

impl WorkDb {
    /// The caller must authenticate and bind the turn. This second allowlist
    /// is deliberately explicit: new frontend mutations cannot bypass audit.
    pub fn apply_gatekeeper_mutation(
        &self,
        binding: &GatekeeperBinding,
        request: FrontendRequest,
        is_live: impl FnOnce(&str) -> bool,
    ) -> Result<GatekeeperMutationResult> {
        self.gatekeeper_transaction(binding, |tx, pending, event| {
            let detail = serde_json::to_value(&request)?;
            let mut release_execution_ids = Vec::new();
            let (response, kind, target) = match request {
                FrontendRequest::UpdateWorkItem { id, patch } => {
                    let id = task_id(tx, &id)?;
                    scoped_task(tx, event, &id)?;
                    // Scope edits must not clear human-only holds, change PR
                    // ownership, or turn an unrelated follow-up into live work.
                    let fields = serde_json::to_value(&patch)?;
                    for (field, value) in fields.as_object().context("patch object")? {
                        if value.is_null() || (field == "force_shrink" && value == false) {
                            continue;
                        }
                        if !matches!(
                            field.as_str(),
                            "name"
                                | "description"
                                | "effort_level"
                                | "effort_matched_rule"
                                | "effort_reasons"
                                | "autostart"
                        ) {
                            return Err(refuse(
                                Refusal::Scope,
                                format!("Background updates cannot change {field}."),
                            ));
                        }
                    }
                    if patch.autostart == Some(true) {
                        check_autostart(tx, event, &id)?;
                    }
                    let kind = if patch.description.is_some() || patch.name.is_some() {
                        Kind::UpdateBrief
                    } else {
                        Kind::UpdateEffort
                    };
                    let item = self.update_task_in_tx(
                        tx,
                        pending,
                        &id,
                        *patch,
                        crate::task_status_audit::WriteAttribution {
                            actor: ACTOR,
                            provenance: Some(&event.id),
                        },
                    )?;
                    (FrontendEvent::WorkItemUpdated { item }, kind, id)
                }
                FrontendRequest::CreateChore { mut input } => {
                    creation_allowed(tx, event)?;
                    if input.product_id != event.product_id {
                        return Err(refuse(Refusal::Scope, "Creation must stay in the asking product."));
                    }
                    refuse_forbidden_create_fields(
                        "Background creation",
                        &[
                            ("force_duplicate", input.force_duplicate),
                            ("human_driven", input.human_driven),
                            ("deferred", input.deferred),
                            ("depends_on", !input.depends_on.is_empty()),
                            ("repo_remote_url", input.repo_remote_url.is_some()),
                            ("driver", input.driver.is_some()),
                            ("model_override", input.model_override.is_some()),
                            ("reasoning", input.reasoning.is_some()),
                            ("priority", input.priority.is_some()),
                        ],
                    )?;
                    // Force autostart=false on creation; enabling autostart
                    // requires linking a blocks prerequisite via AddDependency
                    // and then updating autostart.
                    input.autostart = false;
                    input.created_via = Some(ACTOR.to_owned());
                    let task = insert_chore_in_tx_as_actor_with_provenance(tx, input, ACTOR, Some(&event.id))?;
                    let id = task.id.clone();
                    (
                        FrontendEvent::WorkItemCreated {
                            item: task_to_item(task),
                        },
                        Kind::CreateFollowup,
                        id,
                    )
                }
                FrontendRequest::CreateTask { mut input } => {
                    creation_allowed(tx, event)?;
                    if input.product_id != event.product_id {
                        return Err(refuse(Refusal::Scope, "Creation must stay in the asking product."));
                    }
                    refuse_forbidden_create_fields(
                        "Background creation",
                        &[
                            ("force_duplicate", input.force_duplicate),
                            ("human_driven", input.human_driven),
                            ("deferred", input.deferred),
                            ("depends_on", !input.depends_on.is_empty()),
                            ("repo_remote_url", input.repo_remote_url.is_some()),
                            ("driver", input.driver.is_some()),
                            ("model_override", input.model_override.is_some()),
                            ("reasoning", input.reasoning.is_some()),
                            ("priority", input.priority.is_some()),
                        ],
                    )?;
                    input.autostart = false;
                    input.created_via = Some(ACTOR.to_owned());
                    let task = insert_task_in_tx_as_actor_with_provenance(tx, input, ACTOR, Some(&event.id))?;
                    let id = task.id.clone();
                    (
                        FrontendEvent::WorkItemCreated {
                            item: task_to_item(task),
                        },
                        Kind::CreateFollowup,
                        id,
                    )
                }
                FrontendRequest::CreateRevision { mut input } => {
                    creation_allowed(tx, event)?;
                    refuse_forbidden_create_fields(
                        "Background revision creation",
                        &[
                            ("force_duplicate", input.force_duplicate),
                            ("depends_on", !input.depends_on.is_empty()),
                            ("driver", input.driver.is_some()),
                            ("model_override", input.model_override.is_some()),
                            ("reasoning", input.reasoning.is_some()),
                            ("priority", input.priority.is_some()),
                            (
                                "ci_fix",
                                input.ci_fix
                                    || input.ci_fix_target_head_sha.is_some()
                                    || input.ci_fix_target_attempt_id.is_some(),
                            ),
                        ],
                    )?;
                    input.parent_task_id = task_id(tx, &input.parent_task_id)?;
                    let asking = query_task(tx, &event.work_item_id)?.context("asking item missing")?;
                    let parent = query_task(tx, &input.parent_task_id)?.context("revision parent missing")?;
                    let asking_root = asking.parent_task_id.as_deref().unwrap_or(&asking.id);
                    let parent_root = parent.parent_task_id.as_deref().unwrap_or(&parent.id);
                    if asking_root != parent_root {
                        return Err(refuse(
                            Refusal::Scope,
                            "Revisions must stay on the asking item's PR chain.",
                        ));
                    }
                    input.autostart = false;
                    input.created_via = Some(ACTOR.to_owned());
                    let task = crate::revision_helpers::assert_parent_revisable_and_insert_as_actor_with_provenance(
                        pending,
                        tx,
                        input,
                        self.pr_state_checker.as_ref(),
                        ACTOR,
                        Some(&event.id),
                    )?;
                    let id = task.id.clone();
                    (
                        FrontendEvent::WorkItemCreated {
                            item: task_to_item(task),
                        },
                        Kind::CreateRevision,
                        id,
                    )
                }
                FrontendRequest::AddDependency { input } => {
                    let dependent = task_id(tx, &input.dependent)?;
                    let prerequisite = task_id(tx, &input.prerequisite)?;
                    scoped_task(tx, event, &dependent)?;
                    if input.relation.as_deref().is_some_and(|r| r != RELATION_BLOCKS) {
                        return Err(refuse(Refusal::Scope, "Only blocks dependencies are permitted."));
                    }
                    let (edge, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
                        pending,
                        tx,
                        &dependent,
                        &prerequisite,
                        RELATION_BLOCKS,
                        &now_string(),
                        ACTOR,
                    )?;
                    release_execution_ids.extend(reaped.map(|execution| execution.id));
                    (FrontendEvent::DependencyAdded { edge }, Kind::AddDependency, dependent)
                }
                FrontendRequest::RequestExecution { mut input } => {
                    if input.force || input.bypass_dispatch_pause {
                        return Err(refuse(Refusal::HumanOnly, "Dispatch overrides require the human."));
                    }
                    input.work_item_id = task_id(tx, &input.work_item_id)?;
                    scoped_task(tx, event, &input.work_item_id)?;
                    check_autostart(tx, event, &input.work_item_id)?;
                    input.explicit_start = false;
                    input.audit_actor = Some(ACTOR.to_owned());
                    input.audit_basis = Some(event.id.clone());
                    let target = input.work_item_id.clone();
                    let execution = crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
                        pending,
                        tx,
                        input,
                        is_live,
                        ACTOR,
                        self.pr_state_checker.as_ref(),
                    )?;
                    (
                        FrontendEvent::ExecutionRequested { execution },
                        Kind::RestartWorker,
                        target,
                    )
                }
                FrontendRequest::CancelExecution {
                    execution_id,
                    reason,
                    queued_only,
                } => {
                    let execution = query_execution(tx, &execution_id)?.context("execution missing")?;
                    scoped_task(tx, event, &execution.work_item_id)?;
                    let execution = crate::executions_runs::cancel_execution_in_tx(
                        tx,
                        pending,
                        &execution_id,
                        CancelExecutionOpts {
                            reason,
                            queued_only,
                            ..Default::default()
                        },
                    )?;
                    release_execution_ids.push(execution_id);
                    let target = execution.work_item_id.clone();
                    (
                        FrontendEvent::ExecutionCancelled { execution },
                        Kind::StopWorker,
                        target,
                    )
                }
                FrontendRequest::StopRun { run_id } => {
                    let Some(run) = query_run(tx, &run_id)? else {
                        return Err(refuse(Refusal::InvalidResolution, "The named run does not exist."));
                    };
                    let execution = query_execution(tx, &run.execution_id)?.context("execution missing")?;
                    scoped_task(tx, event, &execution.work_item_id)?;
                    let execution = crate::executions_runs::cancel_execution_in_tx(
                        tx,
                        pending,
                        &run.execution_id,
                        CancelExecutionOpts {
                            reason: Some("background coordinator stopped worker".into()),
                            queued_only: false,
                            ..Default::default()
                        },
                    )?;
                    release_execution_ids.push(run.execution_id);
                    let target = execution.work_item_id.clone();
                    (FrontendEvent::RunStopped { run_id }, Kind::StopWorker, target)
                }
                _ => return Err(refuse(Refusal::Scope, "This mutation has no gatekeeper transaction.")),
            };
            Ok((
                GatekeeperMutationResult {
                    response,
                    release_execution_ids,
                },
                kind,
                target,
                detail,
            ))
        })
    }

    pub fn record_gatekeeper_probe(
        &self,
        binding: &GatekeeperBinding,
        run_id: &str,
        detail: serde_json::Value,
    ) -> Result<()> {
        self.gatekeeper_transaction(binding, |tx, _, event| {
            let execution_id: String = tx
                .query_row("SELECT execution_id FROM work_runs WHERE id = ?1", [run_id], |row| {
                    row.get(0)
                })
                .optional()?
                .unwrap_or_else(|| run_id.to_owned());
            let execution = query_execution(tx, &execution_id)?.context("probe execution missing")?;
            scoped_task(tx, event, &execution.work_item_id)?;
            Ok(((), Kind::ProbeLiveWorker, execution.work_item_id, detail))
        })
    }
}
