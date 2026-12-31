//! RPC data-access helpers, resolvers, and selectors

use crate::*;
use boss_protocol::{WorkRun, WorkerTierDenial};

use crate::execution_lines::{display_time, execution_detail_lines, truncate_one_line};

// Re-export the shared selector grammar from boss_protocol so every
// CLI surface uses the same choke-point types as bossctl / engine RPC.
// Must live above any `#[cfg(test)]` modules in this file (clippy
// `items_after_test_module`).
pub(crate) use boss_protocol::{WorkItemSelector, is_typed_work_item_id, parse_work_item_selector};

/// Preserve ordinary CLI payloads while making spoke cache freshness visible.
pub(crate) struct WorkerClient(BossClient);

impl std::ops::Deref for WorkerClient {
    type Target = BossClient;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for WorkerClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl WorkerClient {
    pub(crate) async fn call<R: rpc::RpcRequest>(&mut self, request: R) -> Result<R::Reply, boss_client::RpcCallError> {
        let reply = self
            .send_request(&request.into())
            .await
            .map_err(boss_client::RpcCallError::Transport)?;
        R::Reply::try_from(reply).map_err(boss_client::RpcCallError::Reply)
    }

    pub(crate) async fn send_request(&mut self, request: &FrontendRequest) -> anyhow::Result<FrontendEvent> {
        match self.0.send_request(request).await? {
            FrontendEvent::WorkerGatewayResult { status, value } if matches!(status.as_str(), "cached" | "hub") => {
                eprintln!(
                    "Spoke {status}: revision {}, observed at {} unix milliseconds.",
                    value["revision"], value["observed_unix_ms"]
                );
                Ok(serde_json::from_value(
                    value[if status == "cached" { "event" } else { "result" }].clone(),
                )?)
            }
            event => Ok(event),
        }
    }
}

pub(crate) async fn connect_for_work(ctx: &RunContext) -> Result<WorkerClient, CliError> {
    BossClient::connect(&ctx.discovery)
        .await
        .map(WorkerClient)
        .map_err(|err| CliError::engine_unavailable(err.to_string()))
}

pub(crate) async fn list_products(client: &mut BossClient) -> Result<Vec<Product>, CliError> {
    Ok(client
        .call(rpc::ListProducts)
        .await
        .map_err(|err| CliError::rpc("products list", err))?
        .products)
}

pub(crate) async fn list_projects(
    client: &mut BossClient,
    product_id: &str,
    dep_filter: Option<DependencyFilter>,
) -> Result<Vec<Project>, CliError> {
    Ok(client
        .call(rpc::ListProjects {
            product_id: product_id.to_owned(),
            dep_filter,
        })
        .await
        .map_err(|err| CliError::rpc("projects list", err))?
        .projects)
}

pub(crate) async fn list_tasks(
    client: &mut BossClient,
    product_id: &str,
    project_id: Option<&str>,
    dep_filter: Option<DependencyFilter>,
    include_deleted: bool,
) -> Result<Vec<Task>, CliError> {
    list_tasks_query(
        client,
        product_id,
        project_id,
        dep_filter,
        include_deleted,
        Default::default(),
    )
    .await
}

pub(crate) async fn list_tasks_query(
    client: &mut BossClient,
    product_id: &str,
    project_id: Option<&str>,
    dep_filter: Option<DependencyFilter>,
    include_deleted: bool,
    query: boss_protocol::TaskListQuery,
) -> Result<Vec<Task>, CliError> {
    Ok(client
        .call(rpc::ListTasks {
            product_id: product_id.to_owned(),
            project_id: project_id.map(str::to_owned),
            dep_filter,
            include_deleted,
            query,
        })
        .await
        .map_err(|err| CliError::rpc("tasks list", err))?
        .tasks)
}

pub(crate) async fn list_chores(
    client: &mut BossClient,
    product_id: &str,
    dep_filter: Option<DependencyFilter>,
    include_deleted: bool,
) -> Result<Vec<Task>, CliError> {
    Ok(client
        .call(rpc::ListChores {
            product_id: product_id.to_owned(),
            dep_filter,
            include_deleted,
        })
        .await
        .map_err(|err| CliError::rpc("chores list", err))?
        .chores)
}

pub(crate) async fn create_product(client: &mut BossClient, input: CreateProductInput) -> Result<Product, CliError> {
    let rpc::replies::WorkItemCreated { item } = client
        .call(rpc::CreateProduct { input })
        .await
        .map_err(|err| CliError::rpc("product create", err))?;
    expect_product(item)
}

pub(crate) async fn set_product_default_model(
    client: &mut BossClient,
    product_id: &str,
    model: Option<String>,
) -> Result<Product, CliError> {
    let rpc::replies::WorkItemUpdated { item } = client
        .call(rpc::SetProductDefaultModel {
            product_id: product_id.to_owned(),
            model,
        })
        .await
        .map_err(|err| CliError::rpc("set-default-model", err))?;
    expect_product(item)
}

pub(crate) async fn set_product_default_driver(
    client: &mut BossClient,
    product_id: &str,
    driver: Option<String>,
) -> Result<Product, CliError> {
    let rpc::replies::WorkItemUpdated { item } = client
        .call(rpc::SetProductDefaultDriver {
            product_id: product_id.to_owned(),
            driver,
        })
        .await
        .map_err(|err| CliError::rpc("set-default-driver", err))?;
    expect_product(item)
}

pub(crate) async fn set_product_merge_mechanism(
    client: &mut BossClient,
    product_id: &str,
    mechanism: Option<String>,
) -> Result<Product, CliError> {
    let rpc::replies::WorkItemUpdated { item } = client
        .call(rpc::SetProductMergeMechanism {
            product_id: product_id.to_owned(),
            mechanism,
        })
        .await
        .map_err(|err| CliError::rpc("set-merge-mechanism", err))?;
    expect_product(item)
}

/// Build the kind-specific JSON config for `set-external-tracker` from CLI args.
pub(crate) fn build_external_tracker_config(
    kind: &str,
    args: &ProductSetExternalTrackerArgs,
) -> Result<serde_json::Value, CliError> {
    match kind {
        "github" => {
            let org = args
                .org
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::usage("--org is required for --kind github"))?;
            let repo = args
                .repo
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::usage("--repo is required for --kind github"))?;
            let project_number = args
                .project
                .ok_or_else(|| CliError::usage("--project is required for --kind github"))?;
            Ok(serde_json::json!({
                "org": org,
                "repo": repo,
                "project_number": project_number,
                "reverse_close": args.reverse_close,
            }))
        }
        other => Err(CliError::usage(format!(
            "unknown tracker kind '{other}'; supported: github"
        ))),
    }
}

pub(crate) async fn create_project(client: &mut BossClient, input: CreateProjectInput) -> Result<Project, CliError> {
    let rpc::replies::WorkItemCreated { item } = client
        .call(rpc::CreateProject { input })
        .await
        .map_err(|err| CliError::rpc("project create", err))?;
    expect_project(item)
}

pub(crate) async fn set_project_design_doc(
    client: &mut BossClient,
    input: SetProjectDesignDocInput,
) -> Result<Project, CliError> {
    let rpc::replies::WorkItemUpdated { item } = client
        .call(rpc::SetProjectDesignDoc { input })
        .await
        .map_err(|err| CliError::rpc("set project design doc", err))?;
    expect_project(item)
}

pub(crate) async fn set_task_doc_pointer(
    client: &mut BossClient,
    input: SetTaskDocPointerInput,
) -> Result<Task, CliError> {
    rpc_call!(
        try client,
        FrontendRequest::SetTaskDocPointer { input },
        "set task doc pointer",
        FrontendEvent::WorkItemUpdated { item } => expect_task(item),
    )
}

pub(crate) async fn resolve_project_design_doc(
    client: &mut BossClient,
    project_id: &str,
) -> Result<ResolveProjectDesignDocOutput, CliError> {
    Ok(client
        .call(rpc::ResolveProjectDesignDoc {
            project_id: project_id.to_owned(),
        })
        .await
        .map_err(|err| CliError::rpc("resolve project design doc", err))?
        .output)
}

/// Response shape for `boss project plan` (both the real run and the
/// `--dry-run` preview) — a thin CLI-side mirror of
/// [`FrontendEvent::PlanProjectResult`], flattened for `print_entity`.
#[derive(Debug, Clone, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct PlanProjectResult {
    pub(crate) project_id: String,
    pub(crate) outcome: String,
    pub(crate) message: String,
    pub(crate) created: usize,
    pub(crate) edges: usize,
    pub(crate) skipped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) proposal: Option<PlannerOutput>,
}

pub(crate) async fn plan_project(
    client: &mut BossClient,
    project_id: &str,
    force: bool,
    dry_run: bool,
    cap: Option<usize>,
) -> Result<PlanProjectResult, CliError> {
    rpc_call!(
        client,
        FrontendRequest::PlanProject {
            project_id: project_id.to_owned(),
            force,
            dry_run,
            cap,
        },
        "plan project",
        FrontendEvent::PlanProjectResult {
            project_id,
            outcome,
            message,
            created,
            edges,
            skipped,
            run_id,
            proposal,
        } => PlanProjectResult::builder()
            .project_id(project_id)
            .outcome(outcome)
            .message(message)
            .created(created)
            .edges(edges)
            .skipped(skipped)
            .maybe_run_id(run_id)
            .maybe_proposal(proposal)
            .build(),
    )
}

pub(crate) async fn start_project_postmortem(
    client: &mut BossClient,
    project_id: &str,
) -> Result<(Task, bool), CliError> {
    rpc_call!(
        client,
        FrontendRequest::StartProjectPostmortem { project_id: project_id.to_owned() },
        "start project postmortem",
        FrontendEvent::ProjectPostmortemResult { task, created } => (task, created),
    )
}

pub(crate) async fn release_project(client: &mut BossClient, project_id: &str) -> Result<(String, usize), CliError> {
    rpc_call!(
        client,
        FrontendRequest::ReleaseProject {
            project_id: project_id.to_owned(),
        },
        "release project",
        FrontendEvent::ReleaseProjectResult { run_id, released, .. } => (run_id, released),
    )
}

pub(crate) async fn unpopulate_project(
    client: &mut BossClient,
    project_id: &str,
    run_id: &str,
) -> Result<(Vec<String>, Vec<UnpopulatePreservedTask>), CliError> {
    rpc_call!(
        client,
        FrontendRequest::UnpopulateProject {
            project_id: project_id.to_owned(),
            run_id: run_id.to_owned(),
        },
        "unpopulate project",
        FrontendEvent::UnpopulateProjectResult { deleted, preserved, .. } => (deleted, preserved),
    )
}

pub(crate) async fn list_planner_runs_with_plan(
    client: &mut BossClient,
    project_id: &str,
) -> Result<(Vec<PlannerRun>, Option<boss_protocol::ProjectPlanRecord>), CliError> {
    let rpc::replies::PlannerRunsList { runs, project_plan, .. } = client
        .call(rpc::ListPlannerRuns {
            project_id: project_id.to_owned(),
        })
        .await
        .map_err(|err| CliError::rpc("list planner runs", err))?;
    Ok((runs, project_plan))
}

pub(crate) async fn create_task(client: &mut BossClient, input: CreateTaskInput) -> Result<Task, CliError> {
    match client
        .send_request(&FrontendRequest::CreateTask { input })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::WorkItemCreated { item } => expect_task(item),
        FrontendEvent::WorkItemDuplicateBlocked {
            existing_id,
            existing_short_id,
            name,
            age_secs,
        } => Err(duplicate_blocked_error(
            "A task named",
            "to create another.",
            &existing_id,
            existing_short_id,
            &name,
            age_secs,
        )),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("task create", &other)),
    }
}

/// Create the single task produced by an automation's triage phase
/// (`boss task create --automation`). The engine resolves provenance, the
/// open-task-cap re-check, the pre-file dedup gate, repo inheritance, and
/// execution dispatch; the CLI is a thin pass-through. A cap-reached or
/// duplicate-suspect rejection surfaces as a `WorkError`.
pub(crate) async fn create_automation_task(
    client: &mut BossClient,
    automation_id: &str,
    name: String,
    description: Option<String>,
    target_files: Vec<String>,
    target_symbols: Vec<String>,
) -> Result<Task, CliError> {
    rpc_call!(
        try client,
        FrontendRequest::CreateAutomationTask {
            automation_id: automation_id.to_owned(),
            name,
            description,
            target_files,
            target_symbols,
        },
        "automation task create",
        FrontendEvent::WorkItemCreated { item } => expect_chore(item),
    )
}

pub(crate) async fn create_chore(client: &mut BossClient, input: CreateChoreInput) -> Result<Task, CliError> {
    match client
        .send_request(&FrontendRequest::CreateChore { input })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::WorkItemCreated { item } => expect_chore(item),
        FrontendEvent::WorkItemDuplicateBlocked {
            existing_id,
            existing_short_id,
            name,
            age_secs,
        } => Err(duplicate_blocked_error(
            "A chore named",
            "to create another.",
            &existing_id,
            existing_short_id,
            &name,
            age_secs,
        )),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("chore create", &other)),
    }
}

pub(crate) async fn create_investigation(
    client: &mut BossClient,
    input: CreateInvestigationInput,
) -> Result<Task, CliError> {
    match client
        .send_request(&FrontendRequest::CreateInvestigation { input })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::WorkItemCreated { item } => expect_task(item),
        FrontendEvent::WorkItemDuplicateBlocked {
            existing_id,
            existing_short_id,
            name,
            age_secs,
        } => Err(duplicate_blocked_error(
            "An investigation named",
            "to create another.",
            &existing_id,
            existing_short_id,
            &name,
            age_secs,
        )),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("investigation create", &other)),
    }
}

pub(crate) async fn run_create_investigation(
    client: &mut BossClient,
    ctx: &RunContext,
    args: InvestigationCreateArgs,
) -> Result<(), CliError> {
    let product = resolve_product_inferable(client, args.product, args.project.as_deref(), ctx).await?;
    let project_id = if let Some(proj) = args.project {
        let project = resolve_project(client, &product.id, Some(proj), ctx).await?;
        Some(project.id)
    } else {
        None
    };
    let name = required_text(args.name, "Investigation name", ctx)?;
    let description = optional_text(args.description, "Description", ctx)?;
    // Non-blocking: warn on stderr when this name overlaps an active
    // product decision. Never fails the create, never touches stdout.
    warn_if_overlapping_decision(client, &product.id, &name).await;
    let model_override = normalize_non_empty(args.model);
    let driver = normalize_non_empty(args.driver);
    validate_driver_model_pair(driver.as_deref(), model_override.as_deref())?;
    let task = create_investigation(
        client,
        CreateInvestigationInput::builder()
            .product_id(product.id)
            .maybe_project_id(project_id)
            .name(name.clone())
            .maybe_description(description)
            .autostart(!ctx.no_autostart && !args.human_driven)
            .deferred(args.deferred)
            .human_driven(args.human_driven)
            .maybe_priority(args.priority.map(|p| p.as_str().to_owned()))
            .created_via("cli")
            .maybe_repo_remote_url(args.repo_remote_url)
            .maybe_effort_level(args.effort.map(boss_protocol::EffortLevel::from))
            .maybe_effort_matched_rule(args.effort_matched_rule)
            .maybe_effort_reasons(args.effort_reasons)
            .maybe_model_override(model_override)
            .maybe_reasoning(args.reasoning.map(boss_protocol::ReasoningMode::from))
            .maybe_driver(driver)
            .force_duplicate(args.force_duplicate)
            .build(),
    )
    .await?;
    print_entity(ctx, &serde_json::json!({ "task": task }), || {
        if !ctx.quiet {
            println!("created investigation T{}: {}", task.short_id.unwrap_or(0), name);
        }
    })?;
    Ok(())
}

pub(crate) async fn create_revision_rpc(client: &mut BossClient, input: CreateRevisionInput) -> Result<Task, CliError> {
    rpc_call!(
        try client,
        FrontendRequest::CreateRevision { input },
        "revision create",
        FrontendEvent::WorkItemCreated { item } => expect_task(item),
    )
}

pub(crate) async fn run_list_revisions(
    client: &mut BossClient,
    ctx: &RunContext,
    args: RevisionListArgs,
) -> Result<(), CliError> {
    let product = resolve_product_inferable(client, args.product, None, ctx).await?;
    let dep_filter = args.dep.resolve(client, &product.id).await?;
    // Resolve --parent to a canonical id if provided.
    let parent_id = if let Some(selector) = args.parent {
        Some(crate::selector_scope::resolve_filter_id(client, &selector, &product.id).await?)
    } else {
        None
    };
    let products = listing_products(client, dep_filter.as_ref(), Some(&product)).await?;
    let mut listed = Vec::new();
    for product in &products {
        let filter = dep_filter.clone();
        listed.push(
            client
                .call(rpc::ListRevisions {
                    product_id: product.id.to_owned(),
                    dep_filter: filter,
                    include_deleted: args.include_deleted,
                    parent_id: parent_id.clone(),
                })
                .await
                .map_err(|err| CliError::rpc("revisions list", err))?
                .revisions,
        );
    }
    let resolved_ids = if args.ids.is_empty() {
        Vec::new()
    } else if dep_filter.is_none() && parent_id.is_none() && args.include_deleted {
        resolve_ids_for_listing(client, ctx, &args.ids, &product.id, &listed[0], |t| {
            (t.id.as_str(), t.short_id)
        })
        .await?
    } else {
        // See the task-list arm in work_cmds.rs: existence must be
        // independent of --include-deleted too, so a tombstoned id
        // narrows to an empty result instead of erroring as unknown.
        let mut unfiltered = Vec::new();
        for product in &products {
            unfiltered.extend(
                client
                    .call(rpc::ListRevisions {
                        product_id: product.id.to_owned(),
                        dep_filter: None,
                        include_deleted: true,
                        parent_id: None,
                    })
                    .await
                    .map_err(|err| CliError::rpc("revisions list", err))?
                    .revisions,
            );
        }
        resolve_ids_for_listing(client, ctx, &args.ids, &product.id, &unfiltered, |t| {
            (t.id.as_str(), t.short_id)
        })
        .await?
    };
    let mut revisions = Vec::new();
    for (product, rows) in products.iter().zip(listed) {
        revisions.extend(apply_task_list_filters(
            rows,
            TaskListCriteria::builder()
                .statuses(&args.status)
                .priorities(&args.priority)
                .maybe_match_term(args.match_term.as_deref())
                .ids(&resolved_ids)
                .include_archived(args.include_archived)
                .parked(args.parked.filter())
                .build(),
            None,
            product.repo_remote_url.as_deref(),
        ));
    }
    revisions.truncate(args.limit.unwrap_or(usize::MAX));
    let revisions: Vec<Task> = revisions.into_iter().map(with_display_status).collect();
    let rows = rows_json(&revisions, &products, |t| &t.product_id)?;
    print_entity(ctx, &serde_json::json!({ "revisions": rows }), || {
        print_tasks_table_with_products(&revisions, args.with_primary_id, product_column(&products).as_ref())
    })
}

/// Resolve a work-item selector to a primary id without a product context,
/// erroring loudly (via `GetWorkItem`) when the selector names no row.
///
/// Routes every form through the engine's shared choke point (`GetWorkItem`
/// → `WorkDb::resolve_work_item_ref`): short ids (`T<n>`, bare `n`, `#n`),
/// cross-product `slug/n`, and primary ids. Ambiguous short ids hard-error
/// with every candidate listed; missing short ids hard-error as not-found.
/// Primary ids are also round-tripped through `GetWorkItem` so a typo
/// surfaces as a `CliError`, never a silent pass-through.
///
/// Used by `create-revision`'s `--parent` and `--depends-on` (neither of
/// which accepts a `--product` flag). List filters use their listing product.
pub(crate) async fn resolve_create_revision_parent(
    client: &mut BossClient,
    selector: &str,
) -> Result<String, CliError> {
    // Always via GetWorkItem (shared engine choke point) so friendly short
    // ids, slug/n, and primary ids all resolve the same way — and so a
    // typo is a hard error rather than a silent pass-through.
    let item = get_work_item(client, selector).await?;
    Ok(item.primary_id().to_owned())
}

pub(crate) async fn run_create_revision(
    client: &mut BossClient,
    ctx: &RunContext,
    args: RevisionCreateArgs,
) -> Result<(), CliError> {
    // Resolve the --parent selector to a full task id before sending to
    // the engine, since the engine's CreateRevision RPC requires a full id.
    // create-revision takes no --product, so the parent selector resolves
    // globally; a short id that exists in more than one product is rejected
    // with the candidate list — pass `slug/n` or the canonical `task_…` id
    // to disambiguate.
    let parent_id = resolve_create_revision_parent(client, &args.parent).await?;
    let description = args.description.trim().to_owned();
    if description.is_empty() {
        return Err(CliError::usage("--description must be non-empty"));
    }
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let model_override = normalize_non_empty(args.model);
    let driver = normalize_non_empty(args.driver);
    validate_driver_model_pair(driver.as_deref(), model_override.as_deref())?;
    let depends_on = resolve_revision_depends_on(client, &args.depends_on).await?;
    let task = create_revision_rpc(
        client,
        CreateRevisionInput::builder()
            .parent_task_id(parent_id.clone())
            .description(description.clone())
            .maybe_name(name)
            .maybe_priority(args.priority.map(|p| p.as_str().to_owned()))
            .maybe_effort_level(args.effort.map(boss_protocol::EffortLevel::from))
            .maybe_effort_matched_rule(args.effort_matched_rule)
            .maybe_effort_reasons(args.effort_reasons)
            .maybe_model_override(model_override)
            .maybe_reasoning(args.reasoning.map(boss_protocol::ReasoningMode::from))
            .maybe_driver(driver)
            .force_duplicate(args.force_duplicate)
            .depends_on(depends_on)
            .created_via(boss_protocol::CREATED_VIA_CLI)
            .autostart(!ctx.no_autostart)
            .ci_fix(args.ci_fix)
            .maybe_ci_fix_target_head_sha(normalize_non_empty(args.ci_fix_head))
            .maybe_ci_fix_target_attempt_id(normalize_non_empty(args.ci_fix_attempt))
            .build(),
    )
    .await?;
    warn_if_chain_has_live_worker(client, &parent_id, &task.id).await;
    print_entity(ctx, &serde_json::json!({ "task": task }), || {
        if !ctx.quiet {
            println!("created revision T{}: {}", task.short_id.unwrap_or(0), description);
        }
    })?;
    Ok(())
}

/// Best-effort advisory printed after `create-revision` succeeds: if any
/// execution *elsewhere* in the parent's revision chain (the chain root
/// itself or a sibling revision) is still `running`/`waiting_human`, a
/// worker may still be actively landing commits on the shared PR branch.
/// The engine already serializes dispatch for back-to-back revisions on the
/// same PR (see coordinator dispatch gating), so this is visibility only —
/// it does not block or delay the new revision.
///
/// `new_revision_id` is excluded from the liveness scan: `create_revision`
/// reconciles the new revision's own execution inside the same transaction
/// that inserts it, so when there is no chain tail to gate on, that
/// execution is born `ready` and can already be `running` by the time this
/// advisory's RPCs land — without the exclusion the advisory would tell the
/// caller to watch out for the very revision they just created.
///
/// Failures here (chain-root resolution or the executions lookup) are
/// swallowed: this is a courtesy notice, not part of the create-revision
/// contract, so a transient RPC hiccup must not fail an otherwise-successful
/// creation.
async fn warn_if_chain_has_live_worker(client: &mut BossClient, parent_id: &str, new_revision_id: &str) {
    let chain_root_id = resolve_chain_root_id(client, parent_id).await;
    let Ok(executions) = list_executions_for_chain(client, &chain_root_id).await else {
        return;
    };
    let live: Vec<String> = executions
        .iter()
        .filter(|e| e.work_item_id != new_revision_id && e.status.is_live())
        .map(|e| format!("{} ({})", e.work_item_id, e.status.as_str()))
        .collect();
    if !live.is_empty() {
        eprintln!(
            "warning: a worker still appears to be active on this PR's revision chain: {}. It may \
             still be landing commits — the new revision is queued to run after it, but check for \
             conflicts once both have landed.",
            live.join(", "),
        );
    }
}

/// Walk `parent_task_id` links up from `task_id` to the chain root — the
/// first ancestor whose `kind` is not `revision`, or one with no
/// `parent_task_id` — capped at 64 hops to mirror the engine's own
/// chain-walk cap (`work/chain_helpers.rs::chain_root`). A lookup failure
/// for the starting id or any hop mid-walk returns the last
/// successfully-resolved id, matching the engine's broken-parent handling —
/// this never fails, so `warn_if_chain_has_live_worker`'s downstream RPC
/// failure is the only thing that can skip the advisory.
///
/// Also used by `task list`'s `--parent` filter to canonicalize to the
/// chain root, matching `list-revisions --parent`'s server-side
/// `chain_root(...)` canonicalization (`WorkDb::list_revisions`) so both
/// surfaces answer "children of a mid-chain revision id" the same way.
pub(crate) async fn resolve_chain_root_id(client: &mut BossClient, task_id: &str) -> String {
    let mut current = task_id.to_owned();
    for _ in 0..64 {
        let Ok(item) = get_work_item(client, &current).await else {
            return current;
        };
        let (kind, parent_task_id) = match &item {
            WorkItem::Task(t) | WorkItem::Chore(t) => (t.kind.clone(), t.parent_task_id.clone()),
            _ => return current,
        };
        if kind != boss_protocol::TaskKind::Revision {
            return current;
        }
        match parent_task_id {
            Some(parent) => current = parent,
            None => return current,
        }
    }
    current
}

pub(crate) async fn update_work_item(
    client: &mut BossClient,
    id: &str,
    patch: WorkItemPatch,
) -> Result<WorkItem, CliError> {
    rpc_call!(
        client,
        FrontendRequest::UpdateWorkItem {
            id: id.to_owned(),
            patch: Box::new(patch),
        },
        "work item update",
        FrontendEvent::WorkItemUpdated { item } => item,
    )
}

pub(crate) async fn park_work_item(
    client: &mut BossClient,
    id: &str,
    parked: bool,
    reason: Option<String>,
    wake: Option<ParkWake>,
) -> Result<WorkItem, CliError> {
    let label = if parked { "work item park" } else { "work item unpark" };
    rpc_call!(
        client,
        FrontendRequest::ParkWorkItem {
            id: id.to_owned(),
            parked,
            reason,
            wake,
        },
        label,
        FrontendEvent::WorkItemUpdated { item } => item,
    )
}

/// Recover a repo's base URL from a PR URL by dropping the
/// `/pull/<n>` segment (and anything after it):
/// `https://github.com/owner/repo/pull/959` →
/// `https://github.com/owner/repo`. Returns the input unchanged when
/// no `/pull/` segment is present, so a non-PR-shaped URL still flows
/// through the repo matcher.
pub(crate) fn repo_url_from_pr_url(pr_url: &str) -> &str {
    pr_url.split_once("/pull/").map_or(pr_url, |(base, _)| base)
}

/// Friendly `T<n>` id, falling back to the canonical id when a row
/// somehow lacks a short_id.
pub(crate) fn friendly_task_id(task: &Task) -> String {
    boss_protocol::short_id_label(task.short_id).unwrap_or_else(|| task.id.clone())
}

/// Apply [`with_display_status`] to the owner and every revision in a
/// PR match so rendered statuses use the board vocabulary.
pub(crate) fn with_display_pr_match(m: PrWorkItemMatch) -> PrWorkItemMatch {
    PrWorkItemMatch {
        owner: with_display_status(m.owner),
        revisions: m.revisions.into_iter().map(with_display_status).collect(),
    }
}

/// Human-readable rendering of a single PR → work-item match: the
/// owning row plus any revisions in the PR's chain.
pub(crate) fn print_pr_match(m: &PrWorkItemMatch) {
    let owner = &m.owner;
    let repo = owner.pr_url.as_deref().map(repo_url_from_pr_url).unwrap_or("");
    println!(
        "{}  {}  [{}]  {}",
        friendly_task_id(owner),
        owner.kind,
        owner.status,
        owner.name,
    );
    if !repo.is_empty() {
        println!("Repo: {repo}");
    }
    if let Some(pr_url) = &owner.pr_url {
        println!("PR URL: {pr_url}");
    }
    if m.revisions.is_empty() {
        return;
    }
    println!("Revisions in this PR's chain:");
    for revision in &m.revisions {
        let seq = revision.revision_seq.map(|n| format!("R{n} ")).unwrap_or_default();
        println!(
            "  {seq}{}  [{}]  {}",
            friendly_task_id(revision),
            revision.status,
            revision.name,
        );
    }
}

/// Handler for `boss task by-pr <pr-number> [--repo <r>]`. Resolves a
/// PR number to the work item that owns it, spanning all kinds. When
/// `--repo` is given, matches are filtered by the repo parsed from
/// each owner's PR URL; ambiguity (the same number in >1 repo) and
/// not-found are surfaced as clear errors.
pub(crate) async fn run_by_pr(client: &mut BossClient, ctx: &RunContext, args: ByPrArgs) -> Result<(), CliError> {
    if args.pr_number <= 0 {
        return Err(CliError::usage("PR number must be a positive integer"));
    }
    let repo_selector = args.repo.as_deref().map(RepoSelector::parse).transpose()?;
    let matches = client
        .call(rpc::FindWorkItemsByPr {
            pr_number: args.pr_number,
        })
        .await
        .map_err(|err| CliError::rpc("work items by pr", err))?
        .matches;

    // Repo filter (when given) matches against the repo parsed from the
    // owner's PR URL — the PR URL, not the work item's repo override, is
    // what authoritatively places the PR in a repo.
    let matches: Vec<PrWorkItemMatch> = match repo_selector.as_ref() {
        Some(selector) => matches
            .into_iter()
            .filter(|m| {
                m.owner
                    .pr_url
                    .as_deref()
                    .is_some_and(|url| selector.matches(Some(repo_url_from_pr_url(url))))
            })
            .collect(),
        None => matches,
    };

    match matches.len() {
        0 => {
            let scope = match args.repo.as_deref() {
                Some(repo) => format!(" in a repo matching {repo:?}"),
                None => String::new(),
            };
            Err(CliError::not_found(format!(
                "no work item bound to PR #{}{scope}",
                args.pr_number,
            )))
        }
        1 => {
            let matched = with_display_pr_match(matches.into_iter().next().expect("len checked == 1"));
            print_entity(
                ctx,
                &serde_json::json!({ "match": &matched, "matches": [&matched] }),
                || {
                    print_pr_match(&matched);
                },
            )
        }
        _ => {
            let matched: Vec<PrWorkItemMatch> = matches.into_iter().map(with_display_pr_match).collect();
            print_entity(ctx, &serde_json::json!({ "matches": &matched }), || {
                for (i, m) in matched.iter().enumerate() {
                    if i > 0 {
                        println!();
                    }
                    print_pr_match(m);
                }
            })
        }
    }
}

/// Handler for `boss task by-exec <execution-id>`. Resolves an execution
/// id back to the task/chore that owns it — the inverse of the
/// execution → PR → work-item chain `by-pr` walks, useful when all you
/// have is an execution id (e.g. parsed out of an authoring branch name
/// `boss/exec_…`).
///
/// `answer_agent` and `automation_triage` executions don't bind a
/// task/chore/project: their `work_item_id` is actually a comment id or
/// automation id respectively (see `WorkDb::create_answer_agent_execution`
/// / `create_automation_triage_execution`). Those are reported directly
/// with a pointer to the right inspection verb rather than attempted
/// against `GetWorkItem`, which would only produce a confusing "unknown
/// work item" error.
pub(crate) async fn run_by_exec(client: &mut BossClient, ctx: &RunContext, args: ByExecArgs) -> Result<(), CliError> {
    let execution = client
        .call(rpc::GetExecution {
            id: args.execution_id.to_owned(),
        })
        .await
        .map_err(|err| CliError::rpc("execution fetch", err))?
        .execution;
    match execution.kind {
        ExecutionKind::AnswerAgent => {
            return Err(CliError::application(format!(
                "execution {} is an answer-agent run bound to comment {} (not a task/chore) — inspect it with \
                 `boss comment show {}`",
                execution.id, execution.work_item_id, execution.work_item_id
            )));
        }
        ExecutionKind::AutomationTriage => {
            return Err(CliError::application(format!(
                "execution {} is an automation-triage run bound to automation {} (not a task/chore) — inspect it \
                 with `boss automation show {}`",
                execution.id, execution.work_item_id, execution.work_item_id
            )));
        }
        ExecutionKind::PrReviewGuide => {
            return Err(CliError::application(format!(
                "execution {} is a review-guide run bound to source comparison {} (not a task/chore) — there is no \
                 CLI inspection verb for it yet",
                execution.id, execution.work_item_id
            )));
        }
        _ => {}
    }
    let item = get_work_item(client, &execution.work_item_id).await?;
    match item {
        WorkItem::Product(product) => print_entity(
            ctx,
            &serde_json::json!({ "product": &product, "execution_id": execution.id }),
            || {
                print_product_details("Product", &product);
            },
        ),
        WorkItem::Project(project) => print_entity(
            ctx,
            &serde_json::json!({ "project": &project, "execution_id": execution.id }),
            || {
                print_project_details("Project", &project, None, false);
            },
        ),
        item => {
            let (task, label) = expect_leaf_work_item(item)?;
            let task = with_display_status(task);
            print_entity(
                ctx,
                &serde_json::json!({ label: &task, "execution_id": execution.id }),
                || {
                    print_task_details(label_titlecase(label), &task, None, false);
                },
            )
        }
    }
}

/// Decide what bind-pr should do given the prior `pr_url` value on
/// the work item. Pure function so it can be unit-tested without an
/// engine round-trip.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindPrAction<'a> {
    /// pr_url already matches `new`: skip the engine round-trip and
    /// report no-op without printing a warning.
    Idempotent,
    /// pr_url is unset (or empty): apply the update silently.
    FirstTime,
    /// pr_url is set to a different value: apply the update and emit
    /// a stderr warning naming the old URL.
    Overwrite { previous: &'a str },
}

pub(crate) fn classify_bind_pr<'a>(prior: Option<&'a str>, new: &str) -> BindPrAction<'a> {
    match prior {
        Some(p) if p == new => BindPrAction::Idempotent,
        Some("") => BindPrAction::FirstTime,
        Some(p) => BindPrAction::Overwrite { previous: p },
        None => BindPrAction::FirstTime,
    }
}

/// Args for `boss task set-doc`. Either `--path` (with optional
/// `--repo` / `--branch`) or `--unset` must be supplied; clap enforces
/// mutual exclusion for the conflict cases and the handler rejects the
/// empty case at runtime. Mirrors [`ProjectSetDesignDocArgs`].
#[derive(Debug, Clone, Args)]
pub(crate) struct TaskSetDocArgs {
    /// Task id. Accepts primary id (`task_…`), friendly short id
    /// (e.g. `42` / `#42`), or cross-product form (`boss/42`).
    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) id: String,

    /// Resolve a friendly short id against this product (slug or id).
    /// Ignored for primary ids and product-qualified selectors.
    #[arg(long)]
    pub(crate) product: Option<String>,

    /// Repo-relative path to the doc (e.g. `docs/investigations/foo.md`).
    /// Must end in `.md` / `.markdown`; absolute paths and `..` segments
    /// are rejected engine-side.
    #[arg(long, conflicts_with = "unset")]
    pub(crate) path: Option<String>,

    /// Override the repo URL the doc lives in. Omit to inherit from
    /// the task's product (the same-repo case).
    #[arg(long, requires = "path", conflicts_with = "unset")]
    pub(crate) repo: Option<String>,

    /// Override the branch the doc lives on. Omit to inherit from
    /// the product's docs branch (or `main`).
    #[arg(long, requires = "path", conflicts_with = "unset")]
    pub(crate) branch: Option<String>,

    /// Clear all three pointer columns. Mutually exclusive with
    /// `--path` / `--repo` / `--branch`.
    #[arg(long)]
    pub(crate) unset: bool,
}

/// Shared handler for `boss task set-doc`. Mirrors
/// `boss project set-design-doc`: validates path-or-unset, resolves
/// short/primary ids, and writes via the dedicated RPC (which reuses
/// the same `set_task_doc_pointer` path the detector uses).
pub(crate) async fn run_task_set_doc(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskSetDocArgs,
) -> Result<(), CliError> {
    if !args.unset && args.path.is_none() {
        return Err(CliError::usage(
            "provide --path <p> (with optional --repo/--branch) or --unset",
        ));
    }
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, args.product).await?;
    let input = if args.unset {
        SetTaskDocPointerInput {
            task_id: resolved_id.clone(),
            unset: true,
            ..SetTaskDocPointerInput::default()
        }
    } else {
        SetTaskDocPointerInput {
            task_id: resolved_id.clone(),
            doc_repo_remote_url: args.repo,
            doc_branch: args.branch,
            doc_path: args.path.clone(),
            unset: false,
        }
    };
    let updated = set_task_doc_pointer(client, input).await?;
    let updated = with_display_status(updated);
    print_entity(
        ctx,
        &serde_json::json!({
            "task": updated,
            "unset": args.unset,
            "doc_path": args.path,
        }),
        || {
            print_task_details("Updated task", &updated, None, false);
            if args.unset {
                println!("Doc pointer: (cleared)");
            } else if let Some(path) = &args.path {
                println!("Doc pointer: {path}");
            }
        },
    )
}

/// Shared handler for `boss task bind-pr` and `boss chore bind-pr`.
/// The kind is read from the actual item, not the noun the user
/// typed, so either invocation works against any leaf work item id.
pub(crate) async fn run_bind_pr(client: &mut BossClient, ctx: &RunContext, args: BindPrArgs) -> Result<(), CliError> {
    let new_url = validate_github_pr_url(&args.pr_url)?;

    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, None).await?;
    let (existing, label) = expect_leaf_work_item(get_work_item(client, &resolved_id).await?)?;
    let prior_url = existing.pr_url.clone();

    match classify_bind_pr(prior_url.as_deref(), new_url) {
        BindPrAction::Idempotent => {
            let id_for_print = existing.id.clone();
            return print_entity(
                ctx,
                &serde_json::json!({
                    label: existing,
                    "rebinding": false,
                    "previous_pr_url": prior_url,
                }),
                || {
                    if !ctx.quiet {
                        println!("{} {} already bound to {}", label, id_for_print, new_url);
                    }
                },
            );
        }
        BindPrAction::Overwrite { previous } => {
            eprintln!(
                "warning: replacing existing PR URL on {} {} (was {}, now {})",
                label, existing.id, previous, new_url,
            );
        }
        BindPrAction::FirstTime => {}
    }

    let patch = WorkItemPatch {
        pr_url: Some(new_url.to_owned()),
        ..WorkItemPatch::default()
    };
    let (updated, _) = expect_leaf_work_item(update_work_item(client, &resolved_id, patch).await?)?;

    let title = format!("Bound PR to {label}");
    print_entity(
        ctx,
        &serde_json::json!({
            label: updated,
            "rebinding": prior_url.is_some(),
            "previous_pr_url": prior_url,
        }),
        || print_task_details(&title, &updated, None, false),
    )
}

/// Shared handler for `boss task link-external` and `boss chore link-external`.
pub(crate) async fn run_link_external(
    client: &mut BossClient,
    ctx: &RunContext,
    args: LinkExternalArgs,
) -> Result<(), CliError> {
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, None).await?;
    let item = match client
        .send_request(&FrontendRequest::LinkWorkItemExternalRef {
            input: LinkExternalRefInput {
                work_item_id: resolved_id,
                kind: args.kind,
                canonical_id: args.upstream_id,
            },
        })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::WorkItemUpdated { item } => item,
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            return Err(CliError::application(message));
        }
        other => return Err(unexpected_event("link-external", &other)),
    };
    let (updated, label) = expect_leaf_work_item(item)?;
    let title = format!("Linked external ref on {label}");
    print_entity(ctx, &serde_json::json!({ label: updated }), || {
        print_task_details(&title, &updated, None, false)
    })
}

/// Shared handler for `boss task unlink-external` and `boss chore unlink-external`.
pub(crate) async fn run_unlink_external(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskIdArg,
) -> Result<(), CliError> {
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, None).await?;
    let item = match client
        .send_request(&FrontendRequest::UnlinkWorkItemExternalRef {
            work_item_id: resolved_id,
        })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::WorkItemUpdated { item } => item,
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            return Err(CliError::application(message));
        }
        other => return Err(unexpected_event("unlink-external", &other)),
    };
    let (updated, label) = expect_leaf_work_item(item)?;
    let title = format!("Unlinked external ref on {label}");
    print_entity(ctx, &serde_json::json!({ label: updated }), || {
        print_task_details(&title, &updated, None, false)
    })
}

/// One entry in a bulk-create input file. Mirrors the documented
/// schema: `name` and `description` are required; `autostart` and
/// `project_id` (tasks only) are optional per-item overrides of the
/// top-level CLI defaults. Unknown fields are rejected so a typo
/// doesn't silently drop data on the floor.
#[derive(Debug, Clone, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub(crate) struct BulkCreateItem {
    pub(crate) name: String,
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) autostart: Option<bool>,
    /// Per-item deferred / future-scope override. Omitted → `false` (not
    /// future scope). When `true`, the created item is parked as future
    /// scope: visible and auto-unblocked, but never auto-dispatched until
    /// explicitly approved. See [`boss_protocol::Task::deferred`].
    #[serde(default)]
    pub(crate) deferred: Option<bool>,
    #[serde(default)]
    pub(crate) project_id: Option<String>,
    /// Per-item priority override. Omitted → engine default
    /// (`medium`). Accepts the same `low` / `medium` / `high`
    /// vocabulary as the `--priority` flag.
    #[serde(default)]
    pub(crate) priority: Option<String>,
    /// Per-item prerequisites, declared atomically with creation (see
    /// `--depends-on`). Each entry is a selector for an *already
    /// existing* work item in the same product; intra-batch references
    /// (one item depending on another created in the same call) are not
    /// supported — create the prerequisites first. Omitted → no gate.
    #[serde(default)]
    pub(crate) depends_on: Vec<String>,
}

pub(crate) fn read_bulk_input(from_file: &str) -> Result<Vec<BulkCreateItem>, CliError> {
    let raw = if from_file == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| CliError::usage(format!("failed to read stdin: {err}")))?;
        buf
    } else {
        std::fs::read_to_string(from_file)
            .map_err(|err| CliError::usage(format!("failed to read {from_file}: {err}")))?
    };
    let items: Vec<BulkCreateItem> = serde_json::from_str(&raw).map_err(|err| {
        CliError::usage(format!(
            "failed to parse {} as a JSON array of items (line {}, column {}): {}",
            display_input_source(from_file),
            err.line(),
            err.column(),
            err,
        ))
    })?;
    if items.is_empty() {
        return Err(CliError::usage(format!(
            "{} contained an empty array; nothing to create",
            display_input_source(from_file),
        )));
    }
    for (index, item) in items.iter().enumerate() {
        if item.name.trim().is_empty() {
            return Err(CliError::usage(format!(
                "item {index}: `name` is required and must not be empty"
            )));
        }
    }
    Ok(items)
}

pub(crate) fn display_input_source(from_file: &str) -> String {
    if from_file == "-" {
        "stdin".to_owned()
    } else {
        from_file.to_owned()
    }
}

pub(crate) async fn run_task_create_many(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskCreateManyArgs,
) -> Result<(), CliError> {
    let items = read_bulk_input(&args.from_file)?;

    // Resolve --product / --project once; per-item project_id (if
    // present) is treated as an already-resolved engine id so we
    // don't pay an extra round-trip per row.
    let product = resolve_product_inferable(client, args.product, args.project.as_deref(), ctx).await?;
    let default_project = match args.project {
        Some(selector) => Some(resolve_project(client, &product.id, Some(selector), ctx).await?),
        None => None,
    };

    let default_autostart = !ctx.no_autostart;

    let mut inputs = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        let project_id = match item.project_id {
            Some(id) => id,
            None => match default_project.as_ref() {
                Some(project) => project.id.clone(),
                None => {
                    return Err(CliError::usage(format!(
                        "item {index}: no project specified — pass --project as a default or set `project_id` on the item"
                    )));
                }
            },
        };
        let depends_on = resolve_depends_on(client, ctx, &item.depends_on, &product.id)
            .await
            .map_err(|err| CliError::usage(format!("item {index}: {err}")))?;
        inputs.push(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project_id)
                .name(item.name)
                .maybe_description(normalize_non_empty(Some(item.description)))
                .autostart(item.autostart.unwrap_or(default_autostart))
                .deferred(item.deferred.unwrap_or(false))
                .depends_on(depends_on)
                .maybe_priority(item.priority)
                .created_via(CREATED_VIA_CLI)
                .build(),
        );
    }

    let count = inputs.len();
    let created = create_many_tasks(client, CreateManyTasksInput { items: inputs }).await?;

    print_entity(
        ctx,
        &serde_json::json!({ "tasks": created, "count": created.len() }),
        || {
            if !ctx.quiet {
                println!("Created {} tasks:", created.len());
                print_tasks_table(&created, false);
            }
        },
    )?;
    debug_assert_eq!(created.len(), count);
    Ok(())
}

pub(crate) async fn run_chore_create_many(
    client: &mut BossClient,
    ctx: &RunContext,
    args: ChoreCreateManyArgs,
) -> Result<(), CliError> {
    let items = read_bulk_input(&args.from_file)?;
    let product = resolve_product(client, args.product, ctx).await?;
    let default_autostart = !ctx.no_autostart;

    let mut inputs = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        if item.project_id.is_some() {
            return Err(CliError::usage(format!(
                "item {index}: chores do not have a project — remove `project_id`"
            )));
        }
        let depends_on = resolve_depends_on(client, ctx, &item.depends_on, &product.id)
            .await
            .map_err(|err| CliError::usage(format!("item {index}: {err}")))?;
        inputs.push(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name(item.name)
                .maybe_description(normalize_non_empty(Some(item.description)))
                .autostart(item.autostart.unwrap_or(default_autostart))
                .deferred(item.deferred.unwrap_or(false))
                .depends_on(depends_on)
                .maybe_priority(item.priority)
                .created_via(CREATED_VIA_CLI)
                .build(),
        );
    }

    let created = create_many_chores(client, CreateManyChoresInput { items: inputs }).await?;
    print_entity(
        ctx,
        &serde_json::json!({ "chores": created, "count": created.len() }),
        || {
            if !ctx.quiet {
                println!("Created {} chores:", created.len());
                print_tasks_table(&created, false);
            }
        },
    )
}

pub(crate) async fn create_many_tasks(
    client: &mut BossClient,
    input: CreateManyTasksInput,
) -> Result<Vec<Task>, CliError> {
    handle_create_many_response(
        client
            .send_request(&FrontendRequest::CreateManyTasks { input })
            .await
            .map_err(CliError::internal)?,
        "tasks create-many",
        |item| match item {
            WorkItem::Task(t) => Ok(t),
            other => Err(CliError::conflict(format!(
                "engine returned non-task item in tasks batch: {:?}",
                std::mem::discriminant(&other),
            ))),
        },
    )
}

pub(crate) async fn create_many_chores(
    client: &mut BossClient,
    input: CreateManyChoresInput,
) -> Result<Vec<Task>, CliError> {
    handle_create_many_response(
        client
            .send_request(&FrontendRequest::CreateManyChores { input })
            .await
            .map_err(CliError::internal)?,
        "chores create-many",
        |item| match item {
            WorkItem::Chore(t) => Ok(t),
            other => Err(CliError::conflict(format!(
                "engine returned non-chore item in chores batch: {:?}",
                std::mem::discriminant(&other),
            ))),
        },
    )
}

/// Build the `CliError::conflict` returned when the engine rejects a create
/// with `WorkItemDuplicateBlocked`. Shared by the single-item create paths and
/// the batch path so their wording stays in sync; `prefix` supplies the leading
/// noun phrase (e.g. `"A task named"`) and `hint` the trailing `--force-duplicate`
/// guidance. Callers keep the emitted messages byte-identical to the inlined
/// versions they replaced.
pub(crate) fn duplicate_blocked_error(
    prefix: &str,
    hint: &str,
    existing_id: &str,
    existing_short_id: i64,
    name: &str,
    age_secs: i64,
) -> CliError {
    CliError::conflict(format!(
        "{prefix} {name:?} was created {age_secs}s ago as T{existing_short_id} \
         ({existing_id}); pass --force-duplicate {hint}"
    ))
}

pub(crate) fn handle_create_many_response<F>(
    event: FrontendEvent,
    context: &str,
    extract: F,
) -> Result<Vec<Task>, CliError>
where
    F: Fn(WorkItem) -> Result<Task, CliError>,
{
    match event {
        FrontendEvent::WorkItemsCreated { items } => items.into_iter().map(extract).collect(),
        FrontendEvent::WorkItemDuplicateBlocked {
            existing_id,
            existing_short_id,
            name,
            age_secs,
        } => Err(duplicate_blocked_error(
            "Batch rejected: an item named",
            "to bypass.",
            &existing_id,
            existing_short_id,
            &name,
            age_secs,
        )),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event(context, &other)),
    }
}

/// Accept only `https://github.com/<org>/<repo>/pull/<n>`. Returns the
/// trimmed canonical form on success.
pub(crate) fn validate_github_pr_url(raw: &str) -> Result<&str, CliError> {
    let trimmed = raw.trim();
    match github_app::pr_url::parse_pr_url_parts(trimmed) {
        Some(_) => Ok(trimmed),
        None => Err(CliError::usage(format!(
            "PR URL must be of the form https://github.com/<org>/<repo>/pull/<n>, got `{trimmed}`"
        ))),
    }
}

pub(crate) async fn delete_work_item(client: &mut BossClient, id: &str) -> Result<(), CliError> {
    rpc_call!(
        client,
        FrontendRequest::DeleteWorkItem { id: id.to_owned() },
        "work item delete",
        FrontendEvent::WorkItemDeleted { .. } => (),
    )
}

pub(crate) async fn restore_work_item(client: &mut BossClient, id: &str) -> Result<WorkItem, CliError> {
    let scoped = crate::selector_scope::scope_environment_selector(client, id).await?;
    let item = rpc_call!(
        client,
        FrontendRequest::RestoreWorkItem { id: scoped.clone() },
        "work item restore",
        FrontendEvent::WorkItemRestored { item } => item,
    )?;
    crate::selector_scope::report_implicit_resolution(client, &scoped, Some(item.product_id())).await;
    Ok(item)
}

/// Format the dependency verbs' prerequisite selector for the RPC without
/// resolving it CLI-side: `depend add`/`depend rm` must be able to name a
/// prerequisite that has since been archived, but the CLI's normal
/// short-id resolution (`resolve_selector_to_primary_id` →
/// `GetWorkItem`/`GetWorkItemByShortId`) filters tombstoned rows before
/// the RPC ever reaches the engine's tombstone-tolerant resolver
/// (`resolve_work_item_id_including_deleted`). A bare short id combined
/// with `--product` is rewritten to the explicit `slug/n` (or `id/n`)
/// form the engine's resolver already understands, preserving the
/// `--product` scoping the CLI-side resolution used to provide; every
/// other selector shape (already product-scoped, typed, or opaque) is
/// sent unchanged for the engine to resolve.
fn dependency_prerequisite_selector(id: &str, product: Option<&str>) -> String {
    let trimmed = id.trim();
    match (boss_protocol::parse_work_item_selector(trimmed), product) {
        (boss_protocol::WorkItemSelector::ShortId(n), Some(product)) => format!("{product}/{n}"),
        _ => trimmed.to_owned(),
    }
}

pub(crate) async fn run_depend_command(
    command: DependCommand,
    client: &mut BossClient,
    ctx: &RunContext,
) -> Result<(), CliError> {
    match command {
        DependCommand::Add(args) => {
            let dependent = resolve_selector_to_primary_id(client, ctx, &args.dependent, args.product.clone()).await?;
            let prerequisite = dependency_prerequisite_selector(&args.prerequisite, args.product.as_deref());
            let prerequisite = crate::selector_scope::scope_environment_selector(client, &prerequisite).await?;
            let edge = client
                .call(rpc::AddDependency {
                    input: AddDependencyInput {
                        dependent,
                        prerequisite: prerequisite.clone(),
                        relation: Some(args.relation),
                    },
                })
                .await
                .map_err(|err| CliError::rpc("dependency add", err))?
                .edge;
            crate::selector_scope::report_implicit_resolution(client, &prerequisite, None).await;
            print_entity(ctx, &serde_json::json!({ "edge": edge }), || {
                if !ctx.quiet {
                    println!(
                        "Declared dependency: {} → {} ({})",
                        edge.dependent_id,
                        edge.prerequisite_id,
                        dependency_relation_label(&edge.relation)
                    );
                }
            })
        }
        DependCommand::Rm(args) => {
            let dependent = resolve_selector_to_primary_id(client, ctx, &args.dependent, args.product.clone()).await?;
            let prerequisite = dependency_prerequisite_selector(&args.prerequisite, args.product.as_deref());
            let prerequisite = crate::selector_scope::scope_environment_selector(client, &prerequisite).await?;
            let (dependent_id, prerequisite_id, removed) = remove_dependency(
                client,
                RemoveDependencyInput {
                    dependent,
                    prerequisite: prerequisite.clone(),
                    relation: Some(args.relation.clone()),
                    reason: args.reason,
                },
            )
            .await?;
            crate::selector_scope::report_implicit_resolution(client, &prerequisite, None).await;
            print_entity(
                ctx,
                &serde_json::json!({
                    "dependent_id": dependent_id,
                    "prerequisite_id": prerequisite_id,
                    "relation": args.relation,
                    "removed": removed,
                }),
                || {
                    if !ctx.quiet {
                        if removed {
                            println!("Removed dependency: {} → {}", dependent_id, prerequisite_id,);
                        } else {
                            println!("No dependency {} → {} (no-op)", dependent_id, prerequisite_id,);
                        }
                    }
                },
            )
        }
        DependCommand::List(args) => {
            let selector = resolve_selector_to_primary_id(client, ctx, &args.selector, args.product).await?;
            let view = client
                .call(rpc::ListDependencies {
                    input: ListDependenciesInput {
                        work_item: selector,
                        direction: Some(args.direction.into()),
                    },
                })
                .await
                .map_err(|err| CliError::rpc("dependency list", err))?
                .view;
            // Raw edges carry only ids; `peers` names each far end, whichever
            // product it lives in.
            let input = ListDependenciesInput {
                work_item: view.work_item_id.clone(),
                direction: Some(args.direction.into()),
            };
            let peers = list_dependencies_detailed(client, input).await?;
            let home_slug = dependency_filter_args::product_slug_of(client, &view.work_item_id).await;
            print_entity(
                ctx,
                &serde_json::json!({ "dependencies": view, "peers": peers }),
                || {
                    print_dependency_view(&peers, home_slug.as_deref());
                },
            )
        }
    }
}

/// Returns `(dependent_id, prerequisite_id, removed)` as the engine
/// resolved them — not necessarily what the caller sent, since the
/// prerequisite may have been an unresolved selector (see
/// [`dependency_prerequisite_selector`]) that only the engine's
/// tombstone-tolerant resolver can turn into a primary id.
pub(crate) async fn remove_dependency(
    client: &mut BossClient,
    input: RemoveDependencyInput,
) -> Result<(String, String, bool), CliError> {
    let rpc::replies::DependencyRemoved {
        dependent_id,
        prerequisite_id,
        removed,
        ..
    } = client
        .call(rpc::RemoveDependency { input })
        .await
        .map_err(|err| CliError::rpc("dependency remove", err))?;
    Ok((dependent_id, prerequisite_id, removed))
}

pub(crate) async fn list_dependencies_detailed(
    client: &mut BossClient,
    input: ListDependenciesInput,
) -> Result<WorkItemDependencyDetail, CliError> {
    Ok(client
        .call(rpc::ListDependenciesDetailed { input })
        .await
        .map_err(|err| CliError::rpc("dependency detail", err))?
        .detail)
}

/// How many executions `boss task show` prints before pointing at
/// `boss task executions` for the rest.
pub(crate) const SHOW_EXECUTIONS_LIMIT: usize = 20;

/// The newest [`SHOW_EXECUTIONS_LIMIT`] executions of a work item, newest
/// first, plus the total the engine holds so a caller can say what it cut.
pub(crate) async fn list_executions_for_item(
    client: &mut BossClient,
    work_item_id: &str,
) -> Result<(Vec<WorkExecution>, usize), CliError> {
    list_executions_for_item_impl(client, work_item_id, false).await
}

/// `boss task executions <id>` — untruncated execution history for a work
/// item (engine-RPC half of `bossctl work executions`). Unlike the
/// `Executions` section on `boss task show`, this does not truncate to
/// [`SHOW_EXECUTIONS_LIMIT`] and sorts oldest-first so the full ledger reads
/// chronologically.
pub(crate) async fn run_task_executions(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskExecutionsArgs,
) -> Result<(), CliError> {
    let work_item_id = resolve_selector_to_primary_id(client, ctx, &args.id, args.product).await?;
    let rpc::replies::ExecutionsList { mut executions, .. } = client
        .call(rpc::ListExecutions {
            work_item_id: Some(work_item_id.clone()),
            include_revision_chain: false,
        })
        .await
        .map_err(|err| CliError::rpc("task executions", err))?;

    // Oldest first — matches bossctl work executions and is what
    // "history" means for a coordinator scrolling for a prior run.
    executions.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let execution_runs = list_execution_runs(client, &executions).await?;
    // The engine's abandonment and flag history outlives the execution
    // rows themselves (retention prunes never-started ones), so it is
    // shown beside them rather than derived from them.
    let field_audit = crate::work_cmds::field_audit_from_reply(
        client
            .call(rpc::ListTaskFieldAudit {
                id: work_item_id.clone(),
            })
            .await
            .map(FrontendEvent::from)
            .or_else(|err| match err {
                boss_client::RpcCallError::Transport(err) => Err(err),
                boss_client::RpcCallError::Reply(event) => Ok(*event),
            }),
    );
    print_entity(
        ctx,
        &serde_json::json!({
            "work_item_id": work_item_id,
            "executions": execution_runs,
            "field_audit": field_audit.iter().filter(|row| row.property != "merge_intent").collect::<Vec<_>>(),
        }),
        || {
            if execution_runs.is_empty() {
                println!("no executions for {work_item_id}");
            }
            for detail in &execution_runs {
                print_execution_history_row(detail);
            }
            crate::work_cmds::print_field_audit_section(&field_audit);
        },
    )
}

fn print_execution_history_row(detail: &ExecutionRuns) {
    for line in boss_client::execution_lines::history_row_lines(&detail.execution, &detail.runs, "-") {
        println!("{line}");
    }
    print_run_history(&detail.runs, detail.runs_unavailable.as_ref(), "  ");
}

/// Like [`list_executions_for_item`] but also pulls in every revision task's
/// executions for `work_item_id`'s revision chain (`work_item_id` must be
/// the chain root — see `ListExecutions.include_revision_chain`).
pub(crate) async fn list_executions_for_chain(
    client: &mut BossClient,
    chain_root_id: &str,
) -> Result<Vec<WorkExecution>, CliError> {
    Ok(list_executions_for_item_impl(client, chain_root_id, true).await?.0)
}

async fn list_executions_for_item_impl(
    client: &mut BossClient,
    work_item_id: &str,
    include_revision_chain: bool,
) -> Result<(Vec<WorkExecution>, usize), CliError> {
    let rpc::replies::ExecutionsList { mut executions, .. } = client
        .call(rpc::ListExecutions {
            work_item_id: Some(work_item_id.to_owned()),
            include_revision_chain,
        })
        .await
        .map_err(|err| CliError::rpc("executions list", err))?;

    executions.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    let total = executions.len();
    executions.truncate(SHOW_EXECUTIONS_LIMIT);
    Ok((executions, total))
}

/// Fetch the open + resolved operational attention items filed against a
/// work item directly (`work_attention_items.work_item_id`) — e.g. the
/// `churn_guard_parked` item an orphan-sweep or pr_review-recovery churn
/// guard trip files when it stops auto-redispatching an `active` item with
/// no live execution. Distinct from the `boss attention` noun, which covers
/// the newer agent-authored question/followup store.
pub(crate) async fn list_attention_items_for_work_item(
    client: &mut BossClient,
    work_item_id: &str,
) -> Result<Vec<WorkAttentionItem>, CliError> {
    let rpc::replies::AttentionItemsForWorkItemList { items, .. } = client
        .call(rpc::ListAttentionItemsForWorkItem {
            work_item_id: work_item_id.to_owned(),
        })
        .await
        .map_err(|err| CliError::rpc("attention items for work item", err))?;
    Ok(items)
}

/// Print the Attention section appended by `boss <kind> show` — the
/// operator-visible surface for engine-raised operational alerts (see
/// `list_attention_items_for_work_item`). Only open items are shown;
/// resolved ones still ride along in the `--json` output but would just be
/// noise here. Prints nothing when there are none, matching
/// `print_dependency_section` / `print_executions_section`.
pub(crate) fn print_attention_items_section(items: &[WorkAttentionItem]) {
    let open: Vec<&WorkAttentionItem> = items.iter().filter(|item| item.status == "open").collect();
    if open.is_empty() {
        return;
    }
    println!();
    println!("Attention ({}):", open.len());
    for item in &open {
        println!("  [{}] {} (since {})", item.kind, item.title, item.created_at);
    }
}

/// Print the newer attention-groups surface (`attention_groups`/`attentions`,
/// the store `boss attention list` reads) for a task's detail view. Keeps
/// `boss task show` a complete picture of what's pending against a task even
/// though writers like `Populator::finish` moved off the legacy
/// `work_attention_items` table onto this store — see
/// `list_attention_items_for_work_item` for the older, still-live surface
/// this section complements. `groups` is pre-filtered to open/partially
/// answered by the caller's query, so nothing here needs re-filtering.
pub(crate) fn print_attention_groups_section(groups: &[AttentionGroup]) {
    if groups.is_empty() {
        return;
    }
    println!();
    println!("Attention groups ({}):", groups.len());
    for g in groups {
        let short = g.short_id.map(|n| format!("A{n}")).unwrap_or_else(|| g.id.clone());
        println!("  [{short}] {} (kind={}, since {})", g.state, g.kind, g.created_at);
    }
}

pub(crate) async fn get_task_runtime(client: &mut BossClient, work_item_id: &str) -> Result<TaskRuntime, CliError> {
    match client
        .call(rpc::GetTaskRuntime {
            work_item_id: work_item_id.to_owned(),
        })
        .await
    {
        Ok(rpc::replies::TaskRuntimeResult { runtime }) => Ok(runtime),
        // Runtime state (panes, dispatch) is off-limits to workers; degrade to
        // an empty runtime so worker-tier `boss task show` still succeeds.
        Err(boss_client::RpcCallError::Reply(event)) if matches!(*event, FrontendEvent::WorkerTierDenied { .. }) => {
            Ok(TaskRuntime::builder().work_item_id(work_item_id).build())
        }
        Err(err) => Err(CliError::rpc("task runtime", err)),
    }
}

/// An execution paired with its durable run history for `task show` / `chore
/// show`. The completion outcome belongs to the run rather than the execution
/// row, so keeping it nested here makes a terminal execution without a PR
/// explainable without overloading user-authored task fields.
#[derive(serde::Serialize)]
pub(crate) struct ExecutionRuns {
    #[serde(flatten)]
    execution: WorkExecution,
    runs: Vec<WorkRun>,
    /// Set when the engine refused to return this execution's runs (worker-tier
    /// isolation of a sibling execution). Empty `runs` without this field
    /// means the execution has no `work_runs` rows — not that they were hidden.
    #[serde(skip_serializing_if = "Option::is_none")]
    runs_unavailable: Option<WorkerTierDenial>,
}

/// Fetch the run history for every execution shown by a work-item detail or
/// `task executions`. The engine is the system of record: every `work_runs`
/// row for the execution is returned, including when the parent execution is
/// still live and when `work_runs.model` is NULL.
///
/// A worker may only read runs for its own execution. Sibling refusals yield
/// an empty nested `runs` list *and* a `runs_unavailable` denial so the
/// caller can tell "no rows" from "hidden by worker-tier isolation" instead
/// of treating an empty list as missing evidence. The rest of the detail
/// view still succeeds.
pub(crate) async fn list_execution_runs(
    client: &mut BossClient,
    executions: &[WorkExecution],
) -> Result<Vec<ExecutionRuns>, CliError> {
    let mut details = Vec::with_capacity(executions.len());
    for execution in executions {
        let event = client
            .call(rpc::ListRuns {
                execution_id: execution.id.clone(),
            })
            .await
            .map(FrontendEvent::from)
            .or_else(|err| match err {
                boss_client::RpcCallError::Transport(err) => Err(CliError::internal(err)),
                boss_client::RpcCallError::Reply(event) => Ok(*event),
            })?;
        let listed = listed_runs_from_event(event)?;
        details.push(ExecutionRuns {
            execution: execution.clone(),
            runs: listed.runs,
            runs_unavailable: listed.unavailable,
        });
    }
    Ok(details)
}

struct ListedRuns {
    runs: Vec<WorkRun>,
    unavailable: Option<WorkerTierDenial>,
}

fn listed_runs_from_event(event: FrontendEvent) -> Result<ListedRuns, CliError> {
    match event {
        FrontendEvent::RunsList { runs, .. } => Ok(ListedRuns {
            runs,
            unavailable: None,
        }),
        // ListExecutions remains visible to workers so they can inspect the
        // work item, but its sibling rows are outside the caller's run scope.
        // Surface the denial instead of a silent empty list so an investigator
        // does not conclude the evidence is missing.
        FrontendEvent::WorkerTierDenied { denial } => Ok(ListedRuns {
            runs: Vec::new(),
            unavailable: Some(denial),
        }),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("execution runs", &other)),
    }
}

/// Print the `Executions` section of `boss task show`. `total` is how many
/// executions the engine holds for the item; when it exceeds what is shown the
/// heading says so and names the verb that lists them all.
pub(crate) fn print_executions_section(executions: &[ExecutionRuns], total: usize, work_item_id: &str) {
    if executions.is_empty() {
        return;
    }
    println!();
    if total > executions.len() {
        println!(
            "Executions (newest {} of {total}; `boss task executions {work_item_id}` lists all):",
            executions.len()
        );
    } else {
        println!("Executions ({}):", executions.len());
    }
    for detail in executions {
        let exec = &detail.execution;
        print!(
            "  {} [{}] started={} finished={}",
            exec.id,
            exec.status,
            display_time(exec.started_at.as_deref()),
            display_time(exec.finished_at.as_deref()),
        );
        if let Some(host) = &exec.host_id {
            print!(" host={host}");
        }
        if let Some(pr) = &exec.pr_url {
            print!(" pr={pr}");
        }
        println!();
        for line in execution_detail_lines(exec, &detail.runs) {
            println!("    {line}");
        }
        print_run_history(&detail.runs, detail.runs_unavailable.as_ref(), "    ");
    }
}

fn print_run_history(runs: &[WorkRun], unavailable: Option<&WorkerTierDenial>, indent: &str) {
    if let Some(denial) = unavailable {
        println!("{indent}runs unavailable: {}", denial.message);
        return;
    }
    for run in runs {
        println!("{indent}run {} [{}]", run.id, run.status);
        if let Some(error) = run.error_text.as_deref().filter(|text| !text.trim().is_empty()) {
            println!("{indent}  error: {}", truncate_one_line(error));
        }
        if let Some(summary) = &run.result_summary {
            let continuation_indent = format!("{indent}  ");
            println!(
                "{continuation_indent}result: {}",
                summary.replace('\n', &format!("\n{continuation_indent}")),
            );
        }
    }
}

pub(crate) fn print_dependency_view(detail: &WorkItemDependencyDetail, home_slug: Option<&str>) {
    println!("Dependencies for {}:", detail.work_item_id);
    let lines = format_dependency_section(detail, home_slug);
    if lines.is_empty() {
        println!("  (none)");
    }
    for line in lines.iter().skip(1) {
        println!("{line}");
    }
}

/// Print the Dependencies section appended by `boss <kind> show`
/// (Q6). Empty input prints nothing — the surrounding `show` already
/// rendered the rest of the row, and a noisy "Dependencies: (none)"
/// every time would drown out the common case. The body is composed
/// via [`format_dependency_section`] so unit tests can assert on the
/// text without capturing stdout.
pub(crate) fn print_dependency_section(detail: &WorkItemDependencyDetail, home_slug: Option<&str>) {
    for line in format_dependency_section(detail, home_slug) {
        println!("{line}");
    }
}

/// Pure-function renderer for the Dependencies section. Returns the
/// human-mode lines that [`print_dependency_section`] would emit.
/// Empty result when both sides are empty so the caller can detect
/// "nothing to show" without parsing strings.
pub(crate) fn format_dependency_section(detail: &WorkItemDependencyDetail, home_slug: Option<&str>) -> Vec<String> {
    if detail.prerequisites.is_empty() && detail.dependents.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    lines.push("Dependencies:".to_owned());
    if !detail.prerequisites.is_empty() {
        lines.push(format!("  Incoming dependencies ({}):", detail.prerequisites.len()));
        for edge in &detail.prerequisites {
            lines.push(format_dependency_edge_line(edge, true, home_slug));
        }
    }
    if !detail.dependents.is_empty() {
        lines.push(format!("  Dependents ({}):", detail.dependents.len()));
        for edge in &detail.dependents {
            lines.push(format_dependency_edge_line(edge, false, home_slug));
        }
    }
    lines
}

pub(crate) fn dependency_relation_label(relation: &str) -> &str {
    match relation {
        "merge_order" => "merge_order: merge-order hint (non-blocking)",
        other => other,
    }
}

/// `home_slug` is the product of the item whose edges are being listed; a peer
/// from any other product is shown as `<slug>/<id>`.
pub(crate) fn format_dependency_edge_line(
    edge: &DependencyEdge,
    mark_incomplete: bool,
    home_slug: Option<&str>,
) -> String {
    let name = if edge.name.is_empty() {
        String::new()
    } else {
        format!(" \"{}\"", edge.name)
    };
    let suffix = if mark_incomplete && edge.relation == "blocks" && !dependency_status_is_satisfied(&edge.status) {
        "  ← INCOMPLETE"
    } else {
        ""
    };
    // Projects carry their own status taxonomy (planned/active/…); only
    // task/chore edges share the board vocabulary, so remap just those.
    let status = if edge.id.starts_with("proj_") {
        edge.status.as_str()
    } else {
        status_vocab::to_ui(&edge.status)
    };
    let mut id = boss_protocol::short_id_label(edge.short_id).unwrap_or_else(|| edge.id.clone());
    if let Some(slug) = edge.product_slug.as_deref().filter(|slug| Some(*slug) != home_slug) {
        id = format!("{slug}/{id}");
    }
    let relation = dependency_relation_label(&edge.relation);
    let mut line = format!("    {id:<32}  {status:<10}{name} [{relation}]{suffix}");
    if edge.status == "archived" {
        let mechanism = edge.archived_by.as_deref().unwrap_or("unknown");
        let timestamp = edge
            .archived_at
            .as_deref()
            .map(format_stored_epoch)
            .unwrap_or_else(|| "unknown time".to_owned());
        let reason = edge.archived_reason.as_deref().unwrap_or("no reason recorded");
        line.push_str(&format!("\n      archived: {mechanism} at {timestamp} — {reason}"));
    }
    line
}

/// Whether `status` counts as "this prereq is no longer gating its
/// dependent." Mirrors the engine-side rule (Q4 / Q10): `done` and
/// `archived` satisfy for every work item.
/// The dependent annotator uses the inverse to print
/// `← INCOMPLETE`.
pub(crate) fn dependency_status_is_satisfied(status: &str) -> bool {
    matches!(status, "done" | "archived")
}

pub(crate) async fn reorder_project_tasks(
    client: &mut BossClient,
    project_id: &str,
    task_ids: &[String],
) -> Result<(), CliError> {
    let rpc::replies::ProjectTasksReordered { .. } = client
        .call(rpc::ReorderProjectTasks {
            project_id: project_id.to_owned(),
            task_ids: task_ids.to_vec(),
            moved_task_id: None,
        })
        .await
        .map_err(|err| CliError::rpc("task reorder", err))?;
    Ok(())
}

pub(crate) async fn resolve_product(
    client: &mut BossClient,
    selector: Option<String>,
    ctx: &RunContext,
) -> Result<Product, CliError> {
    let products = list_products(client).await?;
    if products.is_empty() {
        return Err(CliError::not_found("no products exist"));
    }

    let selector = match selector.or_else(crate::selector_scope::environment_product) {
        Some(selector) => selector,
        None if products.len() == 1 => return Ok(products[0].clone()),
        None if ctx.allow_input => choose_product(&products)?,
        None => {
            return Err(CliError::usage(
                "product is required; pass --product or run interactively",
            ));
        }
    };

    match_products(&products, &selector)
}

/// Like [`resolve_product`] but returns `None` when no `--product` was
/// supplied and resolution is not needed (e.g. when the caller is about
/// to use a canonical `auto_…` id directly). Only resolves the product
/// when a `--product` flag is supplied or when there is exactly one
/// product (auto-selected). Does NOT prompt interactively.
pub(crate) async fn resolve_optional_product(
    client: &mut BossClient,
    selector: Option<String>,
    _ctx: &RunContext,
) -> Result<Option<Product>, CliError> {
    match selector.or_else(crate::selector_scope::environment_product) {
        None => {
            // Try auto-select when exactly one product exists, so A<n>
            // selectors work without --product on single-product setups.
            let products = list_products(client).await?;
            if products.len() == 1 {
                Ok(Some(products.into_iter().next().unwrap()))
            } else {
                Ok(None)
            }
        }
        Some(sel) => {
            let products = list_products(client).await?;
            if products.is_empty() {
                return Err(CliError::not_found("no products exist"));
            }
            Ok(Some(match_products(&products, &sel)?))
        }
    }
}

/// Resolve a short-id selector to its work item.
///
/// Shared choke point for every CLI surface that accepts a friendly
/// short id. `product` is the caller's `--product` flag for a bare
/// `ShortId`, or `Some(product_slug)` for a cross-product
/// `ProductShortId`.
///
/// - **With product scope**: `GetWorkItemByShortId` against that product.
/// - **Without product scope**: `GetWorkItem` with the canonical `T{n}`
///   wire form, using BOSS_PRODUCT when set. Otherwise the engine checks
///   global ambiguity and the app's selected product, with a stderr notice
///   when the selection supplies the scope. Ambiguous short ids list every candidate. Missing short
///   ids hard-error as "could not resolve id" / "no matching work
///   item" — never as "product is required".
pub(crate) async fn resolve_short_id_item(
    client: &mut BossClient,
    ctx: &RunContext,
    product: Option<String>,
    short_id: i64,
) -> Result<WorkItem, CliError> {
    match product {
        Some(selector) => {
            let product = resolve_product(client, Some(selector), ctx).await?;
            client
                .call(rpc::GetWorkItemByShortId {
                    product_id: product.id.to_owned(),
                    short_id,
                })
                .await
                .map_err(|err| CliError::rpc("work item fetch by short id", err))
                .map(|reply| reply.item)
        }
        None => {
            // Engine shared choke point: global short-id resolve with
            // ambiguity as a hard error. Do not require --product up
            // front — that misreports missing ids as a flag error.
            get_work_item(client, &boss_protocol::short_id_wire_form(short_id)).await
        }
    }
}

/// Resolve any selector form (friendly `T-form`, `#42`, plain `42`,
/// cross-product `boss/42`, or primary `task_…` id) to a primary engine
/// id. If the selector is already a primary id or an opaque slug, it is
/// returned unchanged so the engine can reject it with its own error.
/// Resolve a list of `--depends-on` selectors to canonical work-item
/// ids for the create-time dependency channel. Each selector resolves
/// within `product` (so bare `T<n>` short ids work), matching how
/// `depend add` resolves its endpoints. The resolved canonical ids
/// travel in `CreateTaskInput::depends_on` / `CreateChoreInput::depends_on`
/// and become `blocks` edges in the same transaction as the row insert.
pub(crate) async fn resolve_depends_on(
    client: &mut BossClient,
    ctx: &RunContext,
    selectors: &[String],
    product: &str,
) -> Result<Vec<String>, CliError> {
    let mut resolved = Vec::with_capacity(selectors.len());
    for selector in selectors {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            continue;
        }
        resolved.push(resolve_selector_to_primary_id(client, ctx, trimmed, Some(product.to_owned())).await?);
    }
    Ok(resolved)
}

/// Resolve `create-revision`'s `--depends-on` selectors to canonical ids
/// without a product context, mirroring `resolve_depends_on` but reusing
/// [`resolve_create_revision_parent`]'s product-free resolution since
/// `create-revision` takes no `--product` flag.
pub(crate) async fn resolve_revision_depends_on(
    client: &mut BossClient,
    selectors: &[String],
) -> Result<Vec<String>, CliError> {
    let mut resolved = Vec::with_capacity(selectors.len());
    for selector in selectors {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            continue;
        }
        resolved.push(resolve_create_revision_parent(client, trimmed).await?);
    }
    Ok(resolved)
}

pub(crate) async fn resolve_selector_to_primary_id(
    client: &mut BossClient,
    ctx: &RunContext,
    id: &str,
    product: Option<String>,
) -> Result<String, CliError> {
    match parse_work_item_selector(id) {
        WorkItemSelector::ShortId(n) => {
            let item = resolve_short_id_item(client, ctx, product, n).await?;
            Ok(item.primary_id().to_owned())
        }
        WorkItemSelector::ProductShortId { product_slug, n } => {
            let item = resolve_short_id_item(client, ctx, Some(product_slug), n).await?;
            Ok(item.primary_id().to_owned())
        }
        WorkItemSelector::PrimaryId(id) | WorkItemSelector::Other(id) => Ok(id),
    }
}

/// Resolve a `--ids` list-filter argument to canonical primary ids and
/// verify every one names a row present in `known` — the full,
/// unfiltered listing for this product/kind (i.e. fetched with no
/// `--dep` / `--project` / `--parent` narrowing applied), so an id that
/// merely gets excluded by one of those composed filters is never
/// mistaken for one that doesn't exist. Each entry is `(primary_id,
/// short_id)`.
///
/// Short-id selectors (`T<n>` / `<n>` / `#<n>`) resolve locally against
/// `known`'s `short_id` column — no RPC — since `known` is already the
/// full unfiltered listing and therefore a superset of every valid
/// short id in this product. Typed primary ids (`task_…`) and opaque
/// `Other` selectors pass through
/// [`resolve_selector_to_primary_id`](resolve_selector_to_primary_id)
/// unchanged, same as everywhere else that resolves selectors. Only the
/// cross-product `boss/42` form still round-trips to the engine, since
/// it names a different product than `known` covers.
///
/// Checking membership in `known` — rather than trusting
/// `resolve_selector_to_primary_id`'s pass-through for typed/opaque
/// forms — is what catches a typo'd primary id or a valid id from the
/// wrong product/kind.
///
/// Errors naming every selector that didn't resolve to a known row —
/// including a short id that isn't in `known` and a cross-product
/// selector the engine reports not-found — rather than silently
/// returning fewer rows than requested or aborting after the first bad
/// one. That silent-drop is exactly the failure mode `--ids` exists to
/// prevent. An id that resolves but gets excluded by another composed
/// filter (e.g. `--status`) is not this function's concern — that's
/// ordinary AND-filter composition, decided by the caller after this
/// returns. An all-empty/whitespace `selectors` list (e.g. `--ids ""`
/// from an unset shell variable) errors rather than silently degrading
/// to "no id filter".
pub(crate) async fn resolve_ids_filter(
    client: &mut BossClient,
    ctx: &RunContext,
    selectors: &[String],
    product_id: &str,
    known: &[(&str, Option<i64>)],
) -> Result<Vec<String>, CliError> {
    if selectors.is_empty() {
        return Ok(Vec::new());
    }
    let trimmed: Vec<&str> = selectors.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if trimmed.is_empty() {
        return Err(CliError::usage("--ids: no ids given (empty value)"));
    }

    let short_id_index: std::collections::HashMap<i64, &str> = known
        .iter()
        .filter_map(|(id, short_id)| short_id.map(|n| (n, *id)))
        .collect();
    let primary_ids: std::collections::HashSet<&str> = known.iter().map(|(id, _)| *id).collect();

    let mut resolved = Vec::with_capacity(trimmed.len());
    let mut unknown = Vec::new();
    for selector in trimmed {
        match parse_work_item_selector(selector) {
            WorkItemSelector::ShortId(n) => match short_id_index.get(&n) {
                Some(id) => resolved.push((*id).to_owned()),
                None => unknown.push(selector.to_owned()),
            },
            _ => match resolve_selector_to_primary_id(client, ctx, selector, Some(product_id.to_owned())).await {
                Ok(id) if primary_ids.contains(id.as_str()) => resolved.push(id),
                // `Application` is what a genuinely-missing row surfaces
                // as here: `get_work_item_by_short_id_rpc`'s `Ok(None)`
                // case is reported by the engine as a `WorkError`, which
                // the `rpc_call!` macro turns into `CliError::Application`
                // (see `handle_get_work_item_by_short_id`) — there is no
                // dedicated "not found" variant on this RPC path. Fold it
                // into `unknown` like any other missing selector.
                Ok(_) | Err(CliError::Application(_)) => unknown.push(selector.to_owned()),
                Err(err) => {
                    // Everything else — an unresolved/ambiguous product
                    // slug (`CliError::NotFound`/`Conflict` from
                    // `resolve_product`), a socket/transport failure
                    // (`EngineUnavailable`), or an internal error — is not
                    // "this id doesn't exist"; propagate it under its own
                    // error kind so the caller sees the real cause instead
                    // of a misleading "no matching row".
                    let message = format!("--ids: could not resolve {selector}: {err}");
                    return Err(match err {
                        CliError::Usage(_) => CliError::usage(message),
                        CliError::Failed(_) => CliError::failed(message),
                        CliError::NotFound(_) => CliError::not_found(message),
                        CliError::Conflict(_) => CliError::conflict(message),
                        CliError::EngineUnavailable(_) => CliError::engine_unavailable(message),
                        CliError::Application(_) => unreachable!("handled above"),
                        CliError::Internal(_) => CliError::internal(anyhow::anyhow!(message)),
                        CliError::Exit { code, .. } => CliError::Exit { code, message },
                    });
                }
            },
        }
    }
    if !unknown.is_empty() {
        return Err(CliError::not_found(format!(
            "--ids: no matching row for {}",
            unknown.join(", ")
        )));
    }
    Ok(resolved)
}

/// Shared tail end of every `--ids`-aware list verb: build the
/// `(primary_id, short_id)` membership set from `rows` — which the
/// caller must already have fetched as the correct listing, narrowed
/// or not — and resolve `ids` against it via [`resolve_ids_filter`].
/// Each of the four list verbs (task/chore/project/revision) still
/// decides for itself whether `rows` is the already-fetched listing or
/// a freshly refetched unfiltered one, since that decision depends on
/// a different set of server-side filters per verb; this only
/// collapses the identical "build `known` and resolve" step that
/// followed that decision at every call site.
pub(crate) async fn resolve_ids_for_listing<T>(
    client: &mut BossClient,
    ctx: &RunContext,
    ids: &[String],
    product_id: &str,
    rows: &[T],
    key: impl Fn(&T) -> (&str, Option<i64>),
) -> Result<Vec<String>, CliError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let known: Vec<(&str, Option<i64>)> = rows.iter().map(&key).collect();
    resolve_ids_filter(client, ctx, ids, product_id, &known).await
}

/// If `selector` is a typed engine work-item id, look it up and return
/// its product id. Returns `Ok(None)` when the selector isn't shaped
/// like a typed id; callers then fall back to slug / interactive
/// resolution against the existing [`resolve_product`] path.
pub(crate) async fn product_id_from_typed_selector(
    client: &mut BossClient,
    selector: &str,
) -> Result<Option<String>, CliError> {
    let trimmed = selector.trim();
    if !is_typed_work_item_id(trimmed) {
        return Ok(None);
    }
    let item = get_work_item(client, trimmed).await?;
    let product_id = match item {
        WorkItem::Product(p) => p.id,
        WorkItem::Project(p) => p.product_id,
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
    };
    Ok(Some(product_id))
}

/// Pure validator extracted so the mismatch-handling can be unit-tested
/// without an engine. When `explicit` is `Some`, it must resolve to the
/// same product as `inferred_id`; on mismatch we return a usage error
/// that names both sides so the user can drop the redundant flag.
pub(crate) fn ensure_explicit_product_matches(
    products: &[Product],
    explicit: Option<&str>,
    inferred_id: &str,
    id_hint: &str,
) -> Result<(), CliError> {
    let Some(explicit) = explicit else {
        return Ok(());
    };
    let chosen = match_products(products, explicit)?;
    if chosen.id != inferred_id {
        return Err(CliError::usage(format!(
            "--product {explicit} resolves to {chosen} but {id_hint} belongs to {inferred_id} — drop the redundant --product flag",
            chosen = chosen.id,
        )));
    }
    Ok(())
}

/// Variant of [`resolve_product`] that infers the product from a
/// globally-unique typed work-item id (`proj_…` / `task_…` / `prod_…`)
/// already on the command line. When both an explicit `--product` and
/// a typed-id hint are supplied, the resolved products must agree —
/// mismatches surface as a usage error so the caller can drop the
/// redundant flag.
pub(crate) async fn resolve_product_inferable(
    client: &mut BossClient,
    explicit: Option<String>,
    typed_id_hint: Option<&str>,
    ctx: &RunContext,
) -> Result<Product, CliError> {
    let inferred_id = match typed_id_hint {
        Some(id) => product_id_from_typed_selector(client, id).await?,
        None => None,
    };

    let Some(inferred_id) = inferred_id else {
        return resolve_product(client, explicit, ctx).await;
    };

    let products = list_products(client).await?;
    let inferred = products.iter().find(|p| p.id == inferred_id).cloned().ok_or_else(|| {
        CliError::not_found(format!(
            "id {hint} references product {inferred_id}, but no such product exists",
            hint = typed_id_hint.unwrap_or("(typed id)"),
        ))
    })?;

    ensure_explicit_product_matches(
        &products,
        explicit.as_deref(),
        &inferred.id,
        typed_id_hint.unwrap_or("(typed id)"),
    )?;
    Ok(inferred)
}

pub(crate) async fn resolve_project(
    client: &mut BossClient,
    product_id: &str,
    selector: Option<String>,
    ctx: &RunContext,
) -> Result<Project, CliError> {
    let selector = match selector {
        Some(selector)
            if matches!(
                parse_work_item_selector(&selector),
                WorkItemSelector::ProductShortId { .. }
            ) =>
        {
            Some(crate::selector_scope::resolve_filter_id(client, &selector, product_id).await?)
        }
        other => other,
    };
    let projects = list_projects(client, product_id, None).await?;
    if projects.is_empty() {
        return Err(CliError::not_found("no projects exist for the selected product"));
    }

    let selector = match selector {
        Some(selector) => selector,
        None if projects.len() == 1 => return Ok(projects[0].clone()),
        None if ctx.allow_input => choose_project(&projects)?,
        None => {
            return Err(CliError::usage(
                "project is required; pass --project or run interactively",
            ));
        }
    };

    match_projects(&projects, &selector)
}

pub(crate) fn match_products(products: &[Product], selector: &str) -> Result<Product, CliError> {
    if let Some(product) = pick_by_index(products, selector)? {
        return Ok(product);
    }

    let matches = products
        .iter()
        .filter(|product| product.id == selector || product.slug == selector)
        .cloned()
        .collect::<Vec<_>>();
    resolve_single_match(matches, format!("unknown product: {selector}"))
}

pub(crate) fn match_projects(projects: &[Project], selector: &str) -> Result<Project, CliError> {
    // Short id form: "42" or "#42" → match by short_id.
    // This takes priority over the 1-based index so that `boss project show 42`
    // consistently means "the project with short_id 42" everywhere.
    if let WorkItemSelector::ShortId(n) = parse_work_item_selector(selector) {
        let matches = projects
            .iter()
            .filter(|p| p.short_id == Some(n))
            .cloned()
            .collect::<Vec<_>>();
        return resolve_single_match(matches, format!("no project with id #{n}"));
    }

    if let Some(project) = pick_by_index(projects, selector)? {
        return Ok(project);
    }

    let matches = projects
        .iter()
        .filter(|project| project.id == selector || project.slug == selector)
        .cloned()
        .collect::<Vec<_>>();
    resolve_single_match(matches, format!("unknown project: {selector}"))
}

pub(crate) fn resolve_single_match<T>(matches: Vec<T>, not_found_message: String) -> Result<T, CliError> {
    match matches.len() {
        0 => Err(CliError::not_found(not_found_message)),
        1 => Ok(matches.into_iter().next().expect("len checked")),
        _ => Err(CliError::conflict("selector resolved to multiple work items")),
    }
}

pub(crate) fn pick_by_index<T: Clone>(items: &[T], selector: &str) -> Result<Option<T>, CliError> {
    let Ok(index) = selector.parse::<usize>() else {
        return Ok(None);
    };
    if !(1..=items.len()).contains(&index) {
        return Err(CliError::usage(format!(
            "selection {index} is out of range; choose a value between 1 and {}",
            items.len()
        )));
    }
    Ok(Some(items[index - 1].clone()))
}

pub(crate) fn choose_product(products: &[Product]) -> Result<String, CliError> {
    println!("Select a product:");
    for (index, product) in products.iter().enumerate() {
        println!("  {}. {} ({})", index + 1, product.name, product.slug);
    }
    prompt_index_or_selector("Product", products.len()).map_err(CliError::internal)
}

pub(crate) fn choose_project(projects: &[Project]) -> Result<String, CliError> {
    println!("Select a project:");
    for (index, project) in projects.iter().enumerate() {
        println!("  {}. {} ({})", index + 1, project.name, project.slug);
    }
    prompt_index_or_selector("Project", projects.len()).map_err(CliError::internal)
}

pub(crate) fn required_text(value: Option<String>, label: &str, ctx: &RunContext) -> Result<String, CliError> {
    if let Some(value) = normalize_non_empty(value) {
        return Ok(value);
    }
    if !ctx.allow_input {
        return Err(CliError::usage(format!(
            "{label} is required; pass it explicitly or omit --no-input"
        )));
    }
    loop {
        let input = prompt_text(label, None).map_err(CliError::internal)?;
        if let Some(value) = normalize_non_empty(Some(input)) {
            return Ok(value);
        }
        eprintln!("{label} cannot be empty.");
    }
}

pub(crate) fn optional_text(value: Option<String>, label: &str, ctx: &RunContext) -> Result<Option<String>, CliError> {
    if value.is_some() || !ctx.allow_input {
        return Ok(normalize_non_empty(value));
    }
    let input = prompt_text(label, Some("")).map_err(CliError::internal)?;
    Ok(normalize_non_empty(Some(input)))
}

pub(crate) fn prompt_text(label: &str, default: Option<&str>) -> Result<String> {
    let mut stdout = io::stdout();
    match default {
        Some(default) if !default.is_empty() => write!(stdout, "{label} [{default}]: ")?,
        _ => write!(stdout, "{label}: ")?,
    }
    stdout.flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim_end().to_owned();
    if input.is_empty() {
        Ok(default.unwrap_or_default().to_owned())
    } else {
        Ok(input)
    }
}

pub(crate) fn prompt_index_or_selector(label: &str, count: usize) -> Result<String> {
    loop {
        let input = prompt_text(label, None)?;
        let trimmed = input.trim();
        if trimmed.is_empty() {
            eprintln!("{label} cannot be empty.");
            continue;
        }
        if let Ok(index) = trimmed.parse::<usize>() {
            if (1..=count).contains(&index) {
                return Ok(index.to_string());
            }
            eprintln!("{label} must be between 1 and {count}.");
            continue;
        }
        return Ok(trimmed.to_owned());
    }
}

/// Glue together the name and optional description into the
/// "prompt text" fed to the repo parser. Mirrors what the engine
/// will eventually see as the chore's contents; the parser only does
/// case-insensitive substring search, so the simple `name\n\ndesc`
/// shape is exactly enough.
pub(crate) fn compose_prompt_text(name: &str, description: Option<&str>) -> String {
    match description.and_then(|d| {
        let trimmed = d.trim();
        if trimmed.is_empty() { None } else { Some(d) }
    }) {
        Some(desc) => format!("{name}\n\n{desc}"),
        None => name.to_owned(),
    }
}

/// Validate explicit driver/model pairs against the driver's model vocabulary
/// when the driver is known to this CLI binary. Unknown driver slugs pass
/// through so the engine remains authoritative under CLI/engine version skew,
/// matching `--driver` without `--model`. Native ownership only controls
/// driver selection when no driver was specified.
pub(crate) fn validate_driver_model_pair(driver: Option<&str>, model: Option<&str>) -> Result<(), CliError> {
    let Some(d) = driver.map(str::trim).filter(|d| !d.is_empty()) else {
        return Ok(());
    };
    let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(());
    };
    if boss_driver_model_compat::driver_accepts_model(&d.to_ascii_lowercase(), m) == Some(false) {
        return Err(CliError::usage(format!(
            "model slug `{m}` is not valid for `--driver {d}`; pass a model slug valid for `{d}` or omit `--model`"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod driver_model_pair_tests {
    use super::*;

    #[test]
    fn explicit_pairs_use_compatibility_instead_of_native_ownership() {
        for model in ["opus", "sonnet", "claude-opus-5-5-high", "claude-sonnet-5-5-low"] {
            assert!(validate_driver_model_pair(Some("agy-3p"), Some(model)).is_ok());
            assert!(validate_driver_model_pair(Some("codex"), Some(model)).is_err());
            assert!(validate_driver_model_pair(Some("agy"), Some(model)).is_err());
            assert!(validate_driver_model_pair(None, Some(model)).is_ok());
        }
        for model in [
            "fable",
            "haiku",
            "gpt-6-astra",
            "gemini-4-neon",
            "claude-opus-5-5-xhigh",
        ] {
            let error = validate_driver_model_pair(Some("agy-3p"), Some(model)).unwrap_err();
            assert!(error.to_string().contains(model));
            assert!(error.to_string().contains("agy-3p"));
        }
        assert!(validate_driver_model_pair(Some("claude"), Some("gpt-6-astra")).is_err());
        // Guard-only drivers are validated against their compiled model menu.
        assert!(validate_driver_model_pair(Some("kiro"), Some("claude-sonnet-5.5")).is_ok());
        assert!(validate_driver_model_pair(Some("kiro"), Some("gpt-6-astra")).is_err());
        // Unknown / unregistered slugs fall through so the engine decides.
        assert!(validate_driver_model_pair(Some("missing"), Some("opus")).is_ok());
        assert!(validate_driver_model_pair(Some(" AGY-3P "), Some(" OpUs ")).is_ok());
        assert!(validate_driver_model_pair(Some("agy-3p"), Some("opus")).is_ok());
    }
}

pub(crate) fn normalize_non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

pub(crate) fn ensure_patch_present(patch: &WorkItemPatch, message: &str) -> Result<(), CliError> {
    let has_fields = patch.name.is_some()
        || patch.description.is_some()
        || patch.status.is_some()
        || patch.goal.is_some()
        || patch.priority.is_some()
        || patch.repo_remote_url.is_some()
        || patch.target_repo_remote_url.is_some()
        || patch.pr_url.is_some()
        || patch.ordinal.is_some()
        || patch.effort_level.is_some()
        || patch.effort_matched_rule.is_some()
        || patch.effort_reasons.is_some()
        || patch.reasoning.is_some()
        || patch.model_override.is_some()
        || patch.driver.is_some()
        || patch.default_model.is_some()
        || patch.dispatch_preamble.is_some()
        || patch.design_guidance.is_some()
        || patch.worker_branch_prefix.is_some()
        || patch.autostart.is_some()
        || patch.deferred.is_some()
        || patch.human_driven.is_some()
        || patch.design_reasoning_effort_xhigh.is_some()
        || patch.completion_summary.is_some()
        || patch.blocked_reason.is_some()
        || patch.blocked_detail.is_some()
        || patch.archived_reason.is_some()
        || patch.tags.is_some()
        || patch.add_tags.is_some()
        || patch.remove_tags.is_some()
        || patch.project_id.is_some();

    if has_fields {
        Ok(())
    } else {
        Err(CliError::usage(message))
    }
}

pub(crate) fn expect_product(item: WorkItem) -> Result<Product, CliError> {
    match item {
        WorkItem::Product(product) => Ok(product),
        _ => Err(CliError::conflict("work item is not a product")),
    }
}

pub(crate) fn expect_project(item: WorkItem) -> Result<Project, CliError> {
    match item {
        WorkItem::Project(project) => Ok(project),
        _ => Err(CliError::conflict("work item is not a project")),
    }
}

pub(crate) fn expect_task(item: WorkItem) -> Result<Task, CliError> {
    match item {
        WorkItem::Task(task) => Ok(task),
        WorkItem::Chore(_) => Err(CliError::conflict("work item is a chore, not a task")),
        _ => Err(CliError::conflict("work item is not a task")),
    }
}

pub(crate) fn expect_chore(item: WorkItem) -> Result<Task, CliError> {
    match item {
        WorkItem::Chore(task) => Ok(task),
        WorkItem::Task(_) => Err(CliError::conflict("work item is a task, not a chore")),
        _ => Err(CliError::conflict("work item is not a chore")),
    }
}

/// Permissive counterpart of [`expect_task`] / [`expect_chore`]: the
/// kind-agnostic verbs (`show`, `update`, `move`, `delete`, `bind-pr`)
/// accept any leaf work item, so they unwrap the inner [`Task`] and
/// return the kind label (`"task"` or `"chore"`) for user-facing
/// labelling. Products and projects still error — those have their
/// own command surface.
pub(crate) fn expect_leaf_work_item(item: WorkItem) -> Result<(Task, &'static str), CliError> {
    match item {
        WorkItem::Task(task) => Ok((task, "task")),
        WorkItem::Chore(task) => Ok((task, "chore")),
        WorkItem::Product(_) | WorkItem::Project(_) => Err(CliError::conflict(
            "work item is not a task or chore (use `boss product`/`boss project` for those kinds)",
        )),
    }
}

pub(crate) fn unexpected_event(context: &str, event: &FrontendEvent) -> CliError {
    // A worker-tier refusal can arrive in reply to *any* verb — the engine's
    // gate runs ahead of dispatch across the whole surface — so it reaches
    // the hand-rolled `match` sites that don't go through `rpc_call!` as
    // well. Rendering it here rather than adding an arm to each of those
    // means one place knows how, and none of them can forget: a denial is an
    // application error with an actionable message, not an engine bug worth
    // dumping raw JSON for.
    if let FrontendEvent::WorkerTierDenied { denial } = event {
        return CliError::application(denial.message.clone());
    }
    CliError::internal(anyhow::anyhow!(
        "unexpected engine event for {context}: {}",
        serde_json::to_string(event).unwrap_or_else(|_| "<unserializable>".to_owned())
    ))
}

#[cfg(test)]
mod execution_run_tests {
    use super::*;
    use boss_protocol::{WorkerTierDenial, WorkerTierDenialReason};

    #[tokio::test]
    async fn typed_worker_calls_unwrap_cached_and_hub_replies() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for status in ["cached", "hub"] {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                let event = FrontendEvent::IdeasList {
                    product_id: status.into(),
                    ideas: vec![],
                };
                let key = if status == "cached" { "event" } else { "result" };
                let reply = boss_protocol::FrontendEventEnvelope::response(
                    request.request_id,
                    FrontendEvent::WorkerGatewayResult {
                        status: status.into(),
                        value: serde_json::json!({key: event, "revision": 7, "observed_unix_ms": 12}),
                    },
                );
                stream
                    .get_mut()
                    .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut client = WorkerClient(BossClient::connect_socket(path.to_str().unwrap()).await.unwrap());
        for status in ["cached", "hub"] {
            let reply = client
                .call(rpc::ListIdeas {
                    product_id: "product".into(),
                    status: None,
                })
                .await
                .unwrap();
            assert_eq!(reply.product_id, status);
            assert!(reply.ideas.is_empty());
        }
        server.await.unwrap();
    }

    #[test]
    fn worker_scope_elides_a_sibling_execution_without_hiding_own_runs() {
        let own_execution_id = "exec_own";
        let sibling_execution_id = "exec_sibling";
        let own = listed_runs_from_event(FrontendEvent::RunsList {
            execution_id: own_execution_id.to_owned(),
            runs: vec![
                WorkRun::builder()
                    .id("run_own")
                    .agent_id("agent")
                    .execution_id(own_execution_id)
                    .created_at("1000")
                    .status("completed")
                    .result_summary("finished")
                    .build(),
            ],
        })
        .expect("own execution runs should be visible");
        let sibling = listed_runs_from_event(FrontendEvent::WorkerTierDenied {
            denial: WorkerTierDenial::closed("ListRuns", WorkerTierDenialReason::RuntimeIsolation),
        })
        .expect("a sibling execution denial should not fail the detail view");

        assert_eq!(own.runs.len(), 1, "the caller's execution keeps its run history");
        assert!(own.unavailable.is_none(), "own ListRuns is not a denial");
        assert!(
            sibling.runs.is_empty(),
            "a second execution on the same work item has its history elided when worker-scoped",
        );
        let denial = sibling
            .unavailable
            .as_ref()
            .expect("sibling ListRuns denial must be visible, not a silent empty list");
        assert_eq!(denial.verb, "ListRuns");
        assert_eq!(denial.reason, WorkerTierDenialReason::RuntimeIsolation);
        assert_ne!(own_execution_id, sibling_execution_id);
    }
}
