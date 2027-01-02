//! Reuse ordinary mutation helpers within the gatekeeper's audited transaction.
use super::*;
use crate::gatekeeper_guard::{ACTOR, GatekeeperBinding, check_autostart, refuse, scoped_task};
use crate::task_status_audit::WriteAttribution;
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
/// create-time dependency edges, and repo/driver/model/reasoning overrides,
/// and any priority other than `high` (allowed behind the coordinator switch). Dependencies must be routed through the audited `AddDependency`
/// verb so every edge is recorded in `gatekeeper_actions`.
fn refuse_forbidden_create_fields(label: &str, checks: &[(&str, bool)]) -> Result<()> {
    if let Some((field, _)) = checks.iter().find(|(_, forbidden)| *forbidden) {
        return Err(refuse(Refusal::Scope, format!("{label} cannot set {field}.")));
    }
    Ok(())
}

/// Only the background coordinator's `high` priority is allowed (behind the
/// `coordinator_critical_suggestions` kill switch); every other creation
/// priority, including `critical`, stays refused.
fn priority_forbidden(priority: Option<&str>, allow_high: bool) -> bool {
    match priority {
        None => false,
        Some(value) => !(allow_high && value == "high"),
    }
}

/// Where a background creation lands. A request that names another product, or
/// a repository, is routed to the one active product that owns it, and the
/// input is rewritten to that product; anything else stays in the asking
/// product.
fn route_creation(
    tx: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    product_id: &mut String,
    repo_remote_url: &mut Option<String>,
) -> Result<Option<crate::bg_cross_product_target::ResolvedTarget>> {
    let target = crate::bg_cross_product_target::resolve_creation_target(
        tx,
        &event.product_id,
        product_id,
        repo_remote_url.as_deref(),
    )?;
    match target {
        Some(target) => {
            // The destination product owns the repository, so the row inherits
            // it rather than carrying an override.
            *product_id = target.product.id.clone();
            *repo_remote_url = None;
            Ok(Some(target))
        }
        None => {
            if *product_id != event.product_id {
                return Err(refuse(Refusal::Scope, "Creation must stay in the asking product."));
            }
            Ok(None)
        }
    }
}

/// Provenance for a creation routed by [`route_creation`]: the link back to the
/// asking item and why the item is in the product it is in.
fn routed_provenance(
    event: &boss_protocol::GatekeeperEvent,
    target: Option<&crate::bg_cross_product_target::ResolvedTarget>,
) -> crate::work_provenance::CreationProvenance {
    let cross = target.filter(|t| t.cross_product);
    crate::work_provenance::CreationProvenance::builder()
        .source_kind("gatekeeper_followup")
        .gatekeeper_event_id(&event.id)
        .handled_work_item_id(&event.work_item_id)
        .maybe_source_work_item_id(cross.map(|_| event.work_item_id.clone()))
        .maybe_reason(cross.map(|t| {
            format!(
                "Created in product `{}` because it owns the target repository{}; asked from {}",
                t.product.slug,
                t.named_repo
                    .as_deref()
                    .map(|repo| format!(" `{repo}`"))
                    .unwrap_or_default(),
                event.work_item_id
            )
        }))
        .build()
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
            if event.trigger_kind.is_ci_judgement() {
                return Err(refuse(
                    Refusal::Scope,
                    "CI judgement events permit only the matching gatekeeper resolution.",
                ));
            }
            let high_priority_allowed =
                crate::placement_switch::enabled(tx, crate::flags::COORDINATOR_CRITICAL_SUGGESTIONS_KEY)?;
            let mut detail = serde_json::to_value(&request)?;
            let mut release_execution_ids = Vec::new();
            let (response, kind, target) = match request {
                FrontendRequest::UpdateWorkItem { id, patch } => {
                    let id = task_id(tx, &id)?;
                    let task = scoped_task(tx, event, &id)?;
                    // Scope edits must not clear human-only holds, change PR
                    // ownership, or turn an unrelated follow-up into live work.
                    let fields = serde_json::to_value(&patch)?;
                    for (field, value) in fields.as_object().context("patch object")? {
                        if value.is_null() || (field == "force_shrink" && value == false) {
                            continue;
                        }
                        if field == "priority" {
                            if crate::critical_priority::is_critical(&task.priority) {
                                return Err(refuse(
                                    Refusal::Scope,
                                    "Background updates cannot change the priority of a critical item.",
                                ));
                            }
                            // A chain root's priority cascades onto its open revisions.
                            if task.kind != TaskKind::Revision
                                && crate::chain_helpers::has_open_critical_revision(tx, &id)?
                            {
                                return Err(refuse(
                                    Refusal::Scope,
                                    "Background updates cannot change the priority of an item with a critical open revision.",
                                ));
                            }
                        }
                        let allowed_field =
                            matches!(
                                field.as_str(),
                                "name"
                                    | "description"
                                    | "effort_level"
                                    | "effort_matched_rule"
                                    | "effort_reasons"
                                    | "autostart"
                                    | "target_repo_remote_url"
                            ) || (field == "priority" && value.as_str() == Some("high") && high_priority_allowed);
                        if !allowed_field {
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
                        WriteAttribution {
                            actor: ACTOR,
                            provenance: Some(&event.id),
                        },
                    )?;
                    (FrontendEvent::WorkItemUpdated { item }, kind, id)
                }
                FrontendRequest::CreateChore { mut input } => {
                    creation_allowed(tx, event)?;
                    let routed = route_creation(tx, event, &mut input.product_id, &mut input.repo_remote_url)?;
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
                            (
                                "priority",
                                priority_forbidden(input.priority.as_deref(), high_priority_allowed),
                            ),
                        ],
                    )?;
                    // Force autostart=false on creation; enabling autostart
                    // requires linking a blocks prerequisite via AddDependency
                    // and then updating autostart.
                    input.autostart = false;
                    input.created_via = Some(ACTOR.to_owned());
                    let creation_provenance = routed_provenance(event, routed.as_ref());
                    let task = insert_chore_in_tx_with_creation_provenance(
                        tx,
                        input,
                        ACTOR,
                        Some(&event.id),
                        Some(&creation_provenance),
                        boss_protocol::CreationTrigger::GatekeeperAction {
                            gatekeeper_event_id: event.id.clone(),
                        },
                    )?;
                    let id = task.id.clone();
                    if let Some(target) = routed.as_ref() {
                        crate::bg_cross_product_target::record_routed_target(
                            tx,
                            &event.id,
                            &event.work_item_id,
                            target,
                            &id,
                            &mut detail,
                        )?;
                    }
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
                    let routed = route_creation(tx, event, &mut input.product_id, &mut input.repo_remote_url)?;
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
                            (
                                "priority",
                                priority_forbidden(input.priority.as_deref(), high_priority_allowed),
                            ),
                        ],
                    )?;
                    input.autostart = false;
                    input.created_via = Some(ACTOR.to_owned());
                    let creation_provenance = routed_provenance(event, routed.as_ref());
                    let task = insert_task_in_tx_with_creation_provenance(
                        tx,
                        input,
                        ACTOR,
                        Some(&event.id),
                        Some(&creation_provenance),
                        boss_protocol::CreationTrigger::GatekeeperAction {
                            gatekeeper_event_id: event.id.clone(),
                        },
                    )?;
                    let id = task.id.clone();
                    if let Some(target) = routed.as_ref() {
                        crate::bg_cross_product_target::record_routed_target(
                            tx,
                            &event.id,
                            &event.work_item_id,
                            target,
                            &id,
                            &mut detail,
                        )?;
                    }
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
                            (
                                "priority",
                                priority_forbidden(input.priority.as_deref(), high_priority_allowed),
                            ),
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
                    let creation_provenance = crate::work_provenance::CreationProvenance::builder()
                        .source_kind("gatekeeper_revision")
                        .gatekeeper_event_id(&event.id)
                        .handled_work_item_id(&event.work_item_id)
                        .source_work_item_id(&input.parent_task_id)
                        .build();
                    let task = crate::revision_helpers::assert_parent_revisable_and_insert_inner(
                        pending,
                        tx,
                        input,
                        self.pr_state_checker.as_ref(),
                        crate::revision_helpers::RevisionInsertOptions {
                            actor: ACTOR,
                            provenance: Some(&event.id),
                            creation_provenance: Some(&creation_provenance),
                            hold_merge_intent_for_review_fix: false,
                            post_cap_release_max_cycles: None,
                            trigger: boss_protocol::CreationTrigger::GatekeeperAction {
                                gatekeeper_event_id: event.id.clone(),
                            }
                            .into(),
                        },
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
                FrontendRequest::RepairMisfiledItem {
                    item_id,
                    product_id,
                    target_repo,
                    reason,
                    ..
                } => {
                    let old =
                        crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(tx, event, &item_id, false)?;
                    let replacing_own_creation: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
                          WHERE gatekeeper_event_id = ?1 AND target_id = ?2
                            AND action_kind IN ('create_followup', 'create_prerequisite', 'create_revision'))",
                        params![event.id, old.id],
                        |row| row.get(0),
                    )?;
                    if !replacing_own_creation {
                        creation_allowed(tx, event)?;
                    }
                    let repaired = self.repair_misfiled_in_tx(
                        tx,
                        pending,
                        event,
                        crate::bg_repair_misfiled::RepairRequest {
                            item_id: &item_id,
                            product_id: product_id.as_deref(),
                            target_repo: target_repo.as_deref(),
                            reason: &reason,
                        },
                    )?;
                    release_execution_ids.extend(repaired.release_execution_ids);
                    for (key, value) in repaired.detail.as_object().into_iter().flatten() {
                        detail[key] = value.clone();
                    }
                    (repaired.response, Kind::RepairMisfiledItem, repaired.replacement_id)
                }
                FrontendRequest::AddDependency { input } => {
                    let dependent = crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(
                        tx,
                        event,
                        &input.dependent,
                        false,
                    )?;
                    let prerequisite = crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(
                        tx,
                        event,
                        &input.prerequisite,
                        false,
                    )?;
                    scoped_task(tx, event, &dependent.id)?;
                    if prerequisite.product_id != event.product_id
                        && !crate::bg_cross_product_target::created_in_this_event(tx, event, &prerequisite.id)?
                    {
                        return Err(refuse(
                            Refusal::Scope,
                            "Dependency changes must stay in the asking product.",
                        ));
                    }
                    if input.relation.as_deref().is_some_and(|r| r != RELATION_BLOCKS) {
                        return Err(refuse(Refusal::Scope, "Only blocks dependencies are permitted."));
                    }
                    let before = crate::gatekeeper_dependency_edges::edge_state(tx, &dependent.id, &prerequisite.id)?;
                    let (edge, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_with_attribution(
                        pending,
                        tx,
                        &dependent.id,
                        &prerequisite.id,
                        RELATION_BLOCKS,
                        &now_string(),
                        WriteAttribution {
                            actor: ACTOR,
                            provenance: None,
                        },
                    )?;
                    release_execution_ids.extend(reaped.map(|execution| execution.id));
                    detail["dependent"] = serde_json::json!(dependent.id);
                    detail["prerequisite"] = serde_json::json!(prerequisite.id);
                    detail["before"] = before;
                    detail["after"] =
                        crate::gatekeeper_dependency_edges::edge_state(tx, &dependent.id, &prerequisite.id)?;
                    (
                        FrontendEvent::DependencyAdded { edge },
                        Kind::AddDependency,
                        dependent.id,
                    )
                }
                FrontendRequest::AddGatekeeperHumanGate {
                    work_item_id,
                    name,
                    brief,
                    ..
                } => {
                    creation_allowed(tx, event)?;
                    let added = crate::gatekeeper_human_gate::add_human_gate_in_tx(
                        tx,
                        pending,
                        event,
                        (&work_item_id, &name, &brief),
                        &mut detail,
                    )?;
                    release_execution_ids.extend(added.release_execution_ids);
                    // Recorded as an edge on the item so an answer-less
                    // resolution recognises the linked gate and parks the
                    // item; the guard records the gate's creation.
                    (added.response, Kind::AddDependency, added.dependent_id)
                }
                FrontendRequest::RemoveDependency { input } => {
                    let (response, target, removal) =
                        crate::gatekeeper_dependency_edges::remove_edge_in_gatekeeper_tx(tx, pending, event, input)?;
                    detail = removal;
                    (response, Kind::RemoveDependency, target)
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
            if event.trigger_kind.is_ci_judgement() {
                return Err(refuse(
                    Refusal::Scope,
                    "CI judgement events permit only the matching gatekeeper resolution.",
                ));
            }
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

    /// Pre-flight check for a background coordinator CI job retry: validates
    /// active evaluating turn ownership, verifies `pr_url` belongs to the
    /// active event's work item or PR revision chain, and enforces the
    /// per-head-SHA bound (or the 1-hour fallback when `head_sha` is unknown).
    pub fn check_bg_ci_retry_allowed(
        &self,
        binding: &GatekeeperBinding,
        pr_url: &str,
        job_key: &str,
        build_scope: Option<&str>,
    ) -> Result<()> {
        self.check_bg_ci_retry_allowed_for_head(binding, pr_url, None, job_key, build_scope)
    }

    /// Head-scoped pre-flight check for a background coordinator CI job retry.
    pub fn check_bg_ci_retry_allowed_for_head(
        &self,
        binding: &GatekeeperBinding,
        pr_url: &str,
        head_sha: Option<&str>,
        job_key: &str,
        build_scope: Option<&str>,
    ) -> Result<()> {
        let conn = self.connect()?;
        let event = crate::gatekeeper_guard::load_event(&conn, &binding.event_id)?;
        crate::gatekeeper_guard::check_active_turn(&event, binding)?;
        if crate::fleet_episodes::is_fleet_event(&binding.event_id) {
            crate::fleet_episodes::check_active(&conn, binding)?;
        }
        check_bg_ci_retry_pr_scope(&conn, &event, pr_url)?;
        check_bg_ci_retry_rate_limit(
            &conn,
            pr_url,
            head_sha,
            job_key,
            build_scope,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )?;
        Ok(())
    }

    /// Atomically reserve a background coordinator CI job retry in
    /// `gatekeeper_actions` (visible in `boss gatekeeper digest`) under the
    /// active gatekeeper turn, re-checking PR scope and the per-head-SHA (or
    /// 1-retry-per-hour fallback) bound inside the transaction.
    pub fn reserve_gatekeeper_ci_retry(
        &self,
        binding: &GatekeeperBinding,
        pr_url: &str,
        job_key: &str,
        build_scope: Option<&str>,
        mut detail: serde_json::Value,
    ) -> Result<String> {
        let reservation = next_id("ci_retry");
        let head_sha = detail
            .get("head_sha")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        detail["pr_url"] = serde_json::json!(
            boss_github::pr_url::canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_ascii_lowercase())
        );
        detail["job_key"] = serde_json::json!(job_key.trim().to_ascii_lowercase());
        if let Some(ref sha) = head_sha {
            detail["head_sha"] = serde_json::json!(sha);
        }
        if let Some(scope) = build_scope.map(str::trim).filter(|s| !s.is_empty()) {
            detail["build_scope"] = serde_json::json!(scope);
        }
        detail["reservation"] = serde_json::json!(reservation);
        detail["status"] = serde_json::json!("pending");
        self.gatekeeper_transaction(binding, |tx, _, event| {
            check_bg_ci_retry_pr_scope(tx, event, pr_url)?;
            check_bg_ci_retry_rate_limit(
                tx,
                pr_url,
                head_sha.as_deref(),
                job_key,
                build_scope,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )?;
            Ok(((), Kind::RetryCiJob, event.work_item_id.clone(), detail))
        })?;
        let conn = self.connect()?;
        let action_id: String = conn
            .query_row(
                &format!("SELECT id FROM {}
                  WHERE gatekeeper_event_id = ?1 AND action_kind = 'retry_ci_job' AND json_extract(detail_json, '$.reservation') = ?2
                  ORDER BY CAST(created_at AS INTEGER) DESC, id DESC
                  LIMIT 1", crate::fleet_episodes::ACTIONS),
                params![binding.event_id, reservation],
                |row| row.get(0),
            )
            .context("reading recorded retry_ci_job gatekeeper action")?;
        Ok(action_id)
    }
    /// Complete a reserved provider call even if its gatekeeper turn was superseded.
    pub fn complete_gatekeeper_ci_retry(&self, action_id: &str, outcome: serde_json::Value) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let table = if action_id.starts_with("fla_") {
            "fleet_episode_actions"
        } else {
            "gatekeeper_actions"
        };
        let changed = tx.execute(
            &format!(
                "UPDATE {table} SET detail_json = json_patch(detail_json, ?2)
             WHERE id = ?1 AND action_kind = 'retry_ci_job'
             AND json_extract(detail_json, '$.status') = 'pending'"
            ),
            params![action_id, outcome.to_string()],
        )?;
        anyhow::ensure!(changed == 1, "pending CI retry reservation missing");
        if action_id.starts_with("fla_")
            && outcome.get("status").and_then(serde_json::Value::as_str) == Some("succeeded")
        {
            tx.execute(
                "UPDATE fleet_episodes SET review_decision = 'acted'
                 WHERE id = (SELECT gatekeeper_event_id FROM fleet_episode_actions WHERE id = ?1)",
                [action_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Reserve an owner-approved CI job retry in `gatekeeper_actions` when the
    /// repo owner answers Yes on a card carrying `ci_rerun_on_yes`.
    ///
    /// Enforces single-use per `question_id`: refuses if a non-failed
    /// (`pending` or `succeeded`) `retry_ci_job` audit row already exists for
    /// this question, while permitting a retry if a previous provider call
    /// recorded `status = 'failed'`.
    pub fn reserve_owner_approved_ci_retry(
        &self,
        gatekeeper_event_id: Option<&str>,
        work_item_id: &str,
        question_id: &str,
        target: &OwnerCiRetryTarget<'_>,
        mut detail: serde_json::Value,
    ) -> Result<Option<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if owner_question_ci_retry_already_used_in_tx(&tx, question_id)? {
            anyhow::bail!("owner-approved CI retry for question `{question_id}` was already requested or succeeded");
        }
        let Some(event_id) = gatekeeper_event_id.map(str::trim).filter(|s| !s.is_empty()) else {
            tx.commit()?;
            return Ok(None);
        };
        stamp_owner_retry_detail(&mut detail, target, &next_id("ci_retry"), question_id);
        let now = now_string();
        let action = crate::gatekeeper::record_gatekeeper_action_in_tx(
            &tx,
            event_id,
            Kind::RetryCiJob,
            work_item_id,
            &detail.to_string(),
            &now,
        )?;
        tx.commit()?;
        Ok(Some(action.id))
    }

    /// The most recent non-failed (`pending` or `succeeded`) owner-approved
    /// `retry_ci_job` audit row for `question_id`, if any. Lets the owner Yes
    /// path resume idempotently after a provider timeout or a failure that
    /// happened after the provider retry already succeeded.
    pub fn owner_question_ci_retry_action(&self, question_id: &str) -> Result<Option<OwnerCiRetryAction>> {
        let row = self.query_opt(
            "SELECT id, COALESCE(json_extract(detail_json, '$.status'), 'pending')
                   FROM gatekeeper_actions
                  WHERE action_kind = 'retry_ci_job'
                    AND json_extract(detail_json, '$.owner_question_id') = ?1
                    AND COALESCE(json_extract(detail_json, '$.status'), 'pending') != 'failed'
                  ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC
                  LIMIT 1",
            [question_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        Ok(row.map(|(action_id, status)| OwnerCiRetryAction {
            action_id,
            succeeded: status == "succeeded",
        }))
    }

    /// Look up an unused, human-answered `ci_rerun_on_yes` owner approval on the
    /// active gatekeeper event's work item or PR revision chain matching the
    /// exact `(pr_url, head_sha, job)`.
    pub fn find_unused_owner_ci_rerun_approval(
        &self,
        binding: &GatekeeperBinding,
        pr_url: &str,
        head_sha: &str,
        job_candidates: &[&str],
    ) -> Result<Option<OwnerCiRerunApproval>> {
        let head = head_sha.trim();
        if head.is_empty() {
            return Ok(None);
        }
        let conn = self.connect()?;
        let event = crate::gatekeeper_guard::load_event(&conn, &binding.event_id)?;
        crate::gatekeeper_guard::check_active_turn(&event, binding)?;
        check_bg_ci_retry_pr_scope(&conn, &event, pr_url)?;
        find_unused_owner_ci_rerun_approval_in_tx(&conn, &event.work_item_id, pr_url, head, job_candidates)
    }

    /// Atomically reserve a background coordinator CI job retry authorized by a
    /// structured human-approved `ci_rerun_on_yes` card on the event's chain,
    /// re-verifying inside the transaction that the approval matches `(pr_url,
    /// head_sha, job)` and has not yet been consumed.
    pub fn reserve_gatekeeper_ci_retry_for_owner_approval(
        &self,
        binding: &GatekeeperBinding,
        owner_question_id: &str,
        target: &OwnerCiRetryTarget<'_>,
        job_candidates: &[&str],
        mut detail: serde_json::Value,
    ) -> Result<String> {
        let OwnerCiRetryTarget {
            pr_url,
            head_sha,
            job_key,
            ..
        } = *target;
        let reservation = next_id("ci_retry");
        stamp_owner_retry_detail(&mut detail, target, &reservation, owner_question_id);
        self.gatekeeper_transaction(binding, |tx, _, event| {
            check_bg_ci_retry_pr_scope(tx, event, pr_url)?;
            let matched = find_unused_owner_ci_rerun_approval_in_tx(
                tx,
                &event.work_item_id,
                pr_url,
                head_sha.trim(),
                job_candidates,
            )?;
            if !matched.is_some_and(|a| a.question_id == owner_question_id) {
                return Err(refuse(
                    Refusal::RateLimited,
                    format!(
                        "Owner approval `{owner_question_id}` for `{job_key}` on `{pr_url}` at `{head_sha}` is no longer available or was already used."
                    ),
                ));
            }
            Ok(((), Kind::RetryCiJob, event.work_item_id.clone(), detail))
        })?;
        let conn = self.connect()?;
        let action_id: String = conn
            .query_row(
                "SELECT id FROM gatekeeper_actions
                  WHERE gatekeeper_event_id = ?1 AND action_kind = 'retry_ci_job' AND json_extract(detail_json, '$.reservation') = ?2
                  ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC
                  LIMIT 1",
                params![binding.event_id, reservation],
                |row| row.get(0),
            )
            .context("reading recorded owner-approved retry_ci_job gatekeeper action")?;
        Ok(action_id)
    }
}

/// Shared post-update sequence for returning an item to `in_review` after a
/// CI retry (or retiring a stale CI-rerun card): clears the chain root's
/// `ci_failure_exhausted` signal, moves a `ci_failure_exhausted`-blocked root
/// back to `in_review`, stages board changes, and queues
/// `PrReconcileRequested`. Returns the root id if a distinct root was touched.
pub(crate) fn complete_ci_retry_return_to_review(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    pr_url: String,
    basis: &str,
    actor: &str,
    now: &str,
) -> Result<Option<String>> {
    let root_id = crate::chain_helpers::chain_root(tx, work_item_id)?;
    tx.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason = 'ci_failure_exhausted'
            AND cleared_at IS NULL",
        params![root_id, now],
    )?;
    let touched_root = if root_id != work_item_id {
        crate::task_status_audit::execute(
            tx,
            basis,
            actor,
            "UPDATE tasks
                SET status = 'in_review',
                    blocked_reason = NULL,
                    blocked_detail = NULL,
                    blocked_attempt_id = NULL,
                    updated_at = ?2,
                    last_status_actor = ?3
              WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'ci_failure_exhausted'",
            params![root_id, now, actor],
        )?;
        stage_task_board_change(pending, tx, &root_id)?;
        Some(root_id)
    } else {
        None
    };
    stage_task_board_change(pending, tx, work_item_id)?;
    pending.push(boss_event_bus::Event::PrReconcileRequested { pr_url });
    Ok(touched_root)
}

/// Verified human owner approval for re-running a specific CI check on a
/// specific PR head commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCiRerunApproval {
    pub question_id: String,
    pub spec: boss_protocol::CiRerunOnYes,
}

/// Exact `(PR, head commit, check)` an owner-approved CI re-run is bounded to.
#[derive(Debug, Clone, Copy)]
pub struct OwnerCiRetryTarget<'a> {
    pub pr_url: &'a str,
    pub head_sha: &'a str,
    pub job_key: &'a str,
    pub build_scope: Option<&'a str>,
}

/// A non-failed owner-approved `retry_ci_job` audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCiRetryAction {
    pub action_id: String,
    /// `true` once the provider retry completed; `false` while still `pending`.
    pub succeeded: bool,
}

fn stamp_owner_retry_detail(
    detail: &mut serde_json::Value,
    target: &OwnerCiRetryTarget<'_>,
    reservation: &str,
    question_id: &str,
) {
    detail["pr_url"] = serde_json::json!(
        boss_github::pr_url::canonical_pr_url(target.pr_url).unwrap_or_else(|| target.pr_url.to_ascii_lowercase())
    );
    detail["head_sha"] = serde_json::json!(target.head_sha.trim());
    detail["job_key"] = serde_json::json!(target.job_key.trim().to_ascii_lowercase());
    if let Some(scope) = target.build_scope.map(str::trim).filter(|s| !s.is_empty()) {
        detail["build_scope"] = serde_json::json!(scope);
    }
    detail["reservation"] = serde_json::json!(reservation);
    detail["status"] = serde_json::json!("pending");
    detail["approved_by"] = serde_json::json!(boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    detail["owner_question_id"] = serde_json::json!(question_id);
}

fn owner_question_ci_retry_already_used_in_tx(conn: &Connection, question_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM gatekeeper_actions
              WHERE action_kind = 'retry_ci_job'
                AND json_extract(detail_json, '$.owner_question_id') = ?1
                AND COALESCE(json_extract(detail_json, '$.status'), 'pending') != 'failed'
         )",
        [question_id],
        |row| row.get(0),
    )?)
}

/// Whether an approved check name identifies one of the resolved check's
/// identities. A qualified approval (`provider/pipeline/step`) matches only the
/// identical qualified name, never an unqualified key or another pipeline's
/// check that shares its last segment. An unqualified shorthand matches an
/// identical identity or the last segment of a qualified one.
fn ci_rerun_job_matches(spec_job: &str, job_candidates: &[&str]) -> bool {
    let want = spec_job.trim();
    if want.is_empty() {
        return false;
    }
    let qualified = want.contains('/');
    job_candidates.iter().map(|raw| raw.trim()).any(|candidate| {
        if candidate.is_empty() {
            false
        } else if candidate.eq_ignore_ascii_case(want) {
            true
        } else if qualified {
            false
        } else {
            candidate
                .rsplit_once('/')
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(want))
        }
    })
}

fn find_unused_owner_ci_rerun_approval_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    head_sha: &str,
    job_candidates: &[&str],
) -> Result<Option<OwnerCiRerunApproval>> {
    let root_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let mut stmt = conn.prepare(
        "SELECT oq.id, oq.answer_json, oq.ci_rerun_json
           FROM operator_questions oq
           JOIN tasks t ON t.id = oq.work_item_id
          WHERE oq.status = 'answered'
            AND oq.answered_by = ?1
            AND oq.ci_rerun_json IS NOT NULL
            AND t.deleted_at IS NULL
            AND (t.id = ?2 OR t.id = ?3 OR t.parent_task_id = ?3)
          ORDER BY CAST(COALESCE(oq.answered_at, '0') AS INTEGER) DESC, oq.id DESC",
    )?;
    let rows: Vec<(String, Option<String>, String)> = collect_rows(stmt.query_map(
        params![boss_protocol::LAST_STATUS_ACTOR_HUMAN, work_item_id, root_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)?;
    for (question_id, answer_json, ci_rerun_json) in rows {
        let approved = answer_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<boss_protocol::OperatorAnswer>(raw).ok())
            == Some(boss_protocol::OperatorAnswer::YesNo { value: true });
        if !approved {
            continue;
        }
        let Ok(spec) = serde_json::from_str::<boss_protocol::CiRerunOnYes>(&ci_rerun_json) else {
            continue;
        };
        if !boss_github::pr_url::same_pr(&spec.pr_url, pr_url) {
            continue;
        }
        if !spec.head_sha.trim().eq_ignore_ascii_case(head_sha) {
            continue;
        }
        if !ci_rerun_job_matches(&spec.job, job_candidates) {
            continue;
        }
        if owner_question_ci_retry_already_used_in_tx(conn, &question_id)? {
            continue;
        }
        return Ok(Some(OwnerCiRerunApproval { question_id, spec }));
    }
    Ok(None)
}

/// Non-empty PR URLs recorded on `work_item_id` and on its revision-chain root.
fn item_and_chain_pr_urls(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let mut urls: Vec<String> = Vec::new();
    if let Some(task) = query_task(conn, work_item_id)?
        && let Some(url) = task.pr_url.filter(|u| !u.trim().is_empty())
    {
        urls.push(url);
    }
    if let Ok(root_id) = crate::chain_helpers::chain_root(conn, work_item_id)
        && let Some(root) = query_task(conn, &root_id)?
        && let Some(url) = root.pr_url.filter(|u| !u.trim().is_empty())
    {
        urls.push(url);
    }
    Ok(urls)
}

pub(crate) fn pr_url_for_item_or_chain(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    Ok(item_and_chain_pr_urls(conn, work_item_id)?
        .iter()
        .find_map(|url| boss_github::pr_url::canonical_pr_url(url)))
}

pub(crate) fn check_ci_rerun_pr_scope_for_item(
    conn: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    target_item_id: &str,
    pr_url: &str,
) -> Result<()> {
    check_bg_ci_retry_pr_scope(conn, event, pr_url)?;
    let target_prs = item_and_chain_pr_urls(conn, target_item_id)?;
    if target_prs
        .iter()
        .any(|bound| boss_github::pr_url::same_pr(bound, pr_url))
    {
        return Ok(());
    }
    Err(refuse(
        Refusal::Scope,
        format!("PR `{pr_url}` does not belong to target item `{target_item_id}` or its revision chain."),
    ))
}

/// Rolling fallback rate-limit window for background coordinator CI job retries
/// when `head_sha` is unknown.
pub const BG_CI_RETRY_RATE_LIMIT_WINDOW_SECS: i64 = 3600;

/// Maximum automatic background-coordinator CI retries allowed per
/// `(pr_url, head_sha, job_key)`. Combined with at most one pre-dispatch
/// `ci_infra_triage` retry, this bounds total automatic re-runs to at most two
/// per check on any single head commit.
pub const MAX_BG_CI_RETRIES_PER_HEAD_JOB: i64 = 1;

fn check_bg_ci_retry_pr_scope(conn: &Connection, event: &boss_protocol::GatekeeperEvent, pr_url: &str) -> Result<()> {
    if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::FleetEpisode {
        let episode = crate::fleet_episodes::load(conn, &event.id)?.context("fleet episode missing")?;
        if let Some(boss_protocol::FleetConditionEvidence::CiStalled { waiting_pr_urls, .. }) =
            &episode.condition.fleet_evidence
            && waiting_pr_urls
                .iter()
                .any(|url| boss_github::pr_url::same_pr(url, pr_url))
        {
            return Ok(());
        }
        return Err(refuse(
            Refusal::Scope,
            "The PR is not in this fleet episode's engine evidence.",
        ));
    }
    if event.trigger_kind.is_ci_judgement() {
        return Err(refuse(
            Refusal::Scope,
            "CI judgement events permit only the matching gatekeeper resolution.",
        ));
    }
    let mut allowed_prs = item_and_chain_pr_urls(conn, &event.work_item_id)?;
    if let Some(exec) = query_execution(conn, &event.execution_id)?
        && let Some(url) = exec.pr_url.filter(|u| !u.trim().is_empty())
    {
        allowed_prs.push(url);
    }
    if allowed_prs
        .iter()
        .any(|bound| boss_github::pr_url::same_pr(bound, pr_url))
    {
        return Ok(());
    }
    Err(refuse(
        Refusal::Scope,
        format!("PR `{pr_url}` does not belong to the active gatekeeper event's work item or revision chain."),
    ))
}

fn check_bg_ci_retry_rate_limit(
    conn: &Connection,
    pr_url: &str,
    head_sha: Option<&str>,
    job_key: &str,
    build_scope: Option<&str>,
    now_epoch: i64,
) -> Result<()> {
    let canonical_pr = boss_github::pr_url::canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_ascii_lowercase());
    let normalized_job = job_key.trim().to_ascii_lowercase();
    // A rebuild's new number inherits its predecessor's reservation. While
    // the result is unknown, fail closed for that pipeline: a timed-out PUT
    // may already have created the next build. Callers pass the pipeline
    // scope computed by incomplete_build::scope_key so this check cannot
    // drift from the build-key format.
    let build_scope = build_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase();
    let cutoff = now_epoch.saturating_sub(BG_CI_RETRY_RATE_LIMIT_WINDOW_SECS);
    if let Some(head) = head_sha.map(str::trim).filter(|s| !s.is_empty()) {
        let normalized_head = head.to_ascii_lowercase();
        let head_retries: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*)
               FROM {}
              WHERE action_kind = 'retry_ci_job'
                AND LOWER(COALESCE(json_extract(detail_json, '$.pr_url'), '')) = ?1
                AND LOWER(COALESCE(json_extract(detail_json, '$.head_sha'), '')) = ?2
                AND (LOWER(COALESCE(json_extract(detail_json, '$.job_key'), '')) = ?3
                     OR LOWER(COALESCE(json_extract(detail_json, '$.retry_build_key'), '')) = ?3
                     OR (?4 != '' AND LOWER(COALESCE(json_extract(detail_json, '$.build_scope'), '')) = ?4
                         AND COALESCE(json_extract(detail_json, '$.status'), 'pending') != 'succeeded'))",
                crate::fleet_episodes::ACTIONS
            ),
            params![canonical_pr, normalized_head, normalized_job, build_scope],
            |row| row.get(0),
        )?;
        if head_retries >= MAX_BG_CI_RETRIES_PER_HEAD_JOB {
            return Err(refuse(
                Refusal::RateLimited,
                format!(
                    "Rate limit exceeded for head `{head}`: background coordinator already retried job `{job_key}` \
                     on `{canonical_pr}` at commit `{head}` (limit: {MAX_BG_CI_RETRIES_PER_HEAD_JOB} automatic retry \
                     per check per head commit). Escalate to the human instead."
                ),
            ));
        }
        // Still honour recent reservations recorded without a head SHA.
        let headless_last_retry_at: Option<i64> = conn
            .query_row(
                &format!(
                    "SELECT MAX(CAST(created_at AS INTEGER))
                   FROM {}
                  WHERE action_kind = 'retry_ci_job'
                    AND CAST(created_at AS INTEGER) > ?1
                    AND LOWER(COALESCE(json_extract(detail_json, '$.pr_url'), '')) = ?2
                    AND TRIM(COALESCE(json_extract(detail_json, '$.head_sha'), '')) = ''
                    AND (LOWER(COALESCE(json_extract(detail_json, '$.job_key'), '')) = ?3
                         OR LOWER(COALESCE(json_extract(detail_json, '$.retry_build_key'), '')) = ?3
                         OR (?4 != '' AND LOWER(COALESCE(json_extract(detail_json, '$.build_scope'), '')) = ?4
                             AND COALESCE(json_extract(detail_json, '$.status'), 'pending') != 'succeeded'))",
                    crate::fleet_episodes::ACTIONS
                ),
                params![cutoff, canonical_pr, normalized_job, build_scope],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(ts) = headless_last_retry_at {
            let elapsed = now_epoch.saturating_sub(ts);
            let remaining = BG_CI_RETRY_RATE_LIMIT_WINDOW_SECS.saturating_sub(elapsed).max(1);
            return Err(refuse(
                Refusal::RateLimited,
                format!(
                    "Rate limit exceeded: background coordinator already retried job `{job_key}` on `{canonical_pr}` \
                     {elapsed}s ago (limit: 1 retry per job per hour; retry allowed again in {remaining}s)."
                ),
            ));
        }
        return Ok(());
    }
    let last_retry_at: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT MAX(CAST(created_at AS INTEGER))
               FROM {}
              WHERE action_kind = 'retry_ci_job'
                AND CAST(created_at AS INTEGER) > ?1
                AND LOWER(COALESCE(json_extract(detail_json, '$.pr_url'), '')) = ?2
                AND (LOWER(COALESCE(json_extract(detail_json, '$.job_key'), '')) = ?3
                     OR LOWER(COALESCE(json_extract(detail_json, '$.retry_build_key'), '')) = ?3
                     OR (?4 != '' AND LOWER(COALESCE(json_extract(detail_json, '$.build_scope'), '')) = ?4
                         AND COALESCE(json_extract(detail_json, '$.status'), 'pending') != 'succeeded'))",
                crate::fleet_episodes::ACTIONS
            ),
            params![cutoff, canonical_pr, normalized_job, build_scope],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(ts) = last_retry_at {
        let elapsed = now_epoch.saturating_sub(ts);
        let remaining = BG_CI_RETRY_RATE_LIMIT_WINDOW_SECS.saturating_sub(elapsed).max(1);
        return Err(refuse(
            Refusal::RateLimited,
            format!(
                "Rate limit exceeded: background coordinator already retried job `{job_key}` on `{canonical_pr}` \
                 {elapsed}s ago (limit: 1 retry per job per hour; retry allowed again in {remaining}s)."
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod owner_ci_rerun_match_tests {
    use super::ci_rerun_job_matches;

    #[test]
    fn qualified_approval_does_not_match_another_pipelines_check_with_the_same_step_key() {
        // Check in pipeline B: qualified name, unqualified key and job id.
        let pipeline_b = ["buildkite/pipeline-b/tests", "tests", "job-uuid-b"];
        assert!(!ci_rerun_job_matches("buildkite/pipeline-a/tests", &pipeline_b));
        let pipeline_a = ["buildkite/pipeline-a/tests", "tests", "job-uuid-a"];
        assert!(ci_rerun_job_matches("buildkite/pipeline-a/tests", &pipeline_a));
        assert!(ci_rerun_job_matches("BUILDKITE/Pipeline-A/Tests", &pipeline_a));
    }

    #[test]
    fn unqualified_shorthand_matches_identical_identity_or_qualified_suffix() {
        assert!(ci_rerun_job_matches("tests", &["buildkite/pipeline-a/tests"]));
        assert!(ci_rerun_job_matches("tests", &["x", "tests"]));
        assert!(!ci_rerun_job_matches("tests", &["buildkite/pipeline-a/lint"]));
        assert!(!ci_rerun_job_matches("  ", &["tests"]));
    }
}
