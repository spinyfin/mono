//! product / project / task / chore / comment / github command handlers

use crate::*;

/// Args for `boss project park`.
#[derive(Debug, Clone, Args)]
pub(crate) struct ProjectParkArgs {
    #[arg(long)]
    pub(crate) product: Option<String>,

    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) selector: String,

    /// Optional free-text reason recorded with the park.
    #[arg(long)]
    pub(crate) reason: Option<String>,
}

/// Args for `boss task park`.
#[derive(Debug, Clone, Args)]
pub(crate) struct TaskParkArgs {
    /// Task/chore id. Accepts primary id, friendly short id, or
    /// cross-product form (same as `boss task show`).
    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) id: String,
    /// Resolve a friendly short id against this product (slug or id).
    #[arg(long)]
    pub(crate) product: Option<String>,
    /// Optional free-text reason recorded with the park.
    #[arg(long)]
    pub(crate) reason: Option<String>,
    /// Park until this date and time, then queue the item again. RFC 3339
    /// (`2026-12-30T12:41:00+01:00`) or a local date and time
    /// (`2026-12-30 12:41`). On an item already parked, sets or changes the
    /// date.
    #[arg(long, value_name = "DATE_TIME")]
    pub(crate) until: Option<String>,
    /// Remove a parked item's wake time and leave it parked.
    #[arg(long, conflicts_with_all = ["until", "reason"])]
    pub(crate) clear_until: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct TaskIdArg {
    /// Task/chore id. Accepts: primary id (`task_…`), friendly short id
    /// (`42`, `#42`, or the product-local `T`-prefix form), or cross-product
    /// form (`boss/42` or `boss/#42`). Unscoped ambiguous short ids error
    /// listing every candidate, even when the app has a selected product.
    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) id: String,
    /// Resolve a friendly short id (`42` or `#42`) against this product
    /// (slug or id), overriding BOSS_PRODUCT and the app selection.
    /// Ignored when the selector already embeds a product slug
    /// (`boss/42`) or when the selector is a primary id.
    #[arg(long)]
    pub(crate) product: Option<String>,
    /// Also display the primary id alongside the friendly id.
    #[arg(long = "with-primary-id")]
    pub(crate) with_primary_id: bool,
}

pub(crate) async fn run_product_command(command: ProductCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        ProductCommand::Create(args) => {
            let name = required_text(args.name, "Product name", ctx)?;
            let description = optional_text(args.description, "Description", ctx)?;
            let repo_remote_url = optional_text(args.repo_remote_url, "Repo remote URL", ctx)?;
            let design_repo = args.design_repo;
            let docs_repo = args.docs_repo;

            let product = create_product(
                &mut client,
                CreateProductInput::builder()
                    .name(name)
                    .maybe_description(description)
                    .maybe_repo_remote_url(repo_remote_url)
                    .maybe_design_repo(design_repo)
                    .maybe_docs_repo(docs_repo)
                    .maybe_worker_branch_prefix(args.worker_branch_prefix)
                    .build(),
            )
            .await?;

            print_entity(ctx, &serde_json::json!({ "product": product }), || {
                print_product_details("Created product", &product);
            })
        }
        ProductCommand::List => {
            let products = list_products(&mut client).await?;
            print_entity(ctx, &serde_json::json!({ "products": products }), || {
                print_products_table(&products);
            })
        }
        ProductCommand::Show(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            print_entity(ctx, &serde_json::json!({ "product": product }), || {
                print_product_details("Product", &product);
            })
        }
        ProductCommand::Update(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                name: args.name,
                description: args.description,
                force_shrink: args.force_shrink,
                status: args.status.map(|status| status.as_str().to_owned()),
                repo_remote_url: args.repo_remote_url,
                design_repo: args.design_repo,
                docs_repo: args.docs_repo,
                dispatch_preamble: args.dispatch_preamble,
                design_guidance: args.design_guidance,
                worker_branch_prefix: args.worker_branch_prefix,
                ..WorkItemPatch::default()
            };
            ensure_patch_present(
                &patch,
                "provide at least one field to update, such as --name or --status",
            )?;
            let item = update_work_item(&mut client, &product.id, patch).await?;
            let product = expect_product(item)?;
            print_entity(ctx, &serde_json::json!({ "product": product }), || {
                print_product_details("Updated product", &product);
            })
        }
        ProductCommand::Delete(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                status: Some(ProductStatus::Archived.as_str().to_owned()),
                ..WorkItemPatch::default()
            };
            let archived = expect_product(update_work_item(&mut client, &product.id, patch).await?)?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "product": archived,
                    "deleted": true,
                    "archived": true,
                }),
                || {
                    if !ctx.quiet {
                        println!(
                            "Archived product {} ({}) — products are not hard-deleted.",
                            archived.name, archived.slug,
                        );
                    }
                },
            )
        }
        ProductCommand::Move(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                status: Some(args.target.as_str().to_owned()),
                ..WorkItemPatch::default()
            };
            let moved = expect_product(update_work_item(&mut client, &product.id, patch).await?)?;
            print_entity(ctx, &serde_json::json!({ "product": moved }), || {
                print_product_details("Moved product", &moved);
            })
        }
        ProductCommand::SetDefaultModel(args) => {
            if !args.unset && args.model.is_none() {
                return Err(CliError::usage("provide either --model <slug> or --unset"));
            }
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let model = if args.unset { None } else { args.model };
            let updated = set_product_default_model(&mut client, &product.id, model).await?;
            print_entity(ctx, &serde_json::json!({ "product": updated }), || {
                print_product_details("Updated product", &updated);
            })
        }
        ProductCommand::SetDefaultDriver(args) => {
            if !args.unset && args.driver.is_none() {
                return Err(CliError::usage("provide either --driver <slug> or --unset"));
            }
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let driver = if args.unset { None } else { args.driver };
            let updated = set_product_default_driver(&mut client, &product.id, driver).await?;
            print_entity(ctx, &serde_json::json!({ "product": updated }), || {
                print_product_details("Updated product", &updated);
            })
        }
        ProductCommand::SetMergeMechanism(args) => {
            if !args.unset && args.mechanism.is_none() {
                return Err(CliError::usage(
                    "provide either --mechanism <direct|trunk_queue> or --unset",
                ));
            }
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let mechanism = if args.unset { None } else { args.mechanism };
            let updated = set_product_merge_mechanism(&mut client, &product.id, mechanism).await?;
            print_entity(ctx, &serde_json::json!({ "product": updated }), || {
                print_product_details("Updated product", &updated);
            })
        }
        ProductCommand::AuditEffort(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let response = client
                .send_request(&FrontendRequest::AuditProductEffort {
                    product_id: product.id.clone(),
                    window_days: args.window_days,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::EffortAuditReport { report } => {
                    print_entity(ctx, &serde_json::json!({ "report": report }), || {
                        print_effort_audit_report(&report)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("product audit-effort", &other)),
            }
        }
        ProductCommand::SetEditorialRules(args) => {
            if !args.unset && args.from_file.is_none() {
                return Err(CliError::usage("provide either --from-file <path> or --unset"));
            }
            let selector = args.selector.clone();
            let product = resolve_product(&mut client, Some(selector), ctx).await?;
            let rules: Option<EditorialRules> = if args.unset {
                None
            } else {
                let path = args.from_file.as_ref().unwrap();
                let contents = std::fs::read_to_string(path)
                    .map_err(|e| CliError::usage(format!("could not read {}: {e}", path.display())))?;
                let parsed: EditorialRules = serde_json::from_str(&contents)
                    .map_err(|e| CliError::usage(format!("invalid EditorialRules JSON in {}: {e}", path.display())))?;
                Some(parsed)
            };
            let input = SetProductEditorialRulesInput {
                product_id: product.id.clone(),
                rules,
            };
            let response = client
                .send_request(&FrontendRequest::SetProductEditorialRules { input })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::WorkItemUpdated { item } => {
                    let updated = expect_product(item)?;
                    print_entity(ctx, &serde_json::json!({ "product": updated }), || {
                        if args.unset {
                            if !ctx.quiet {
                                println!("Editorial rules cleared from product {}.", updated.slug);
                            }
                        } else {
                            print_product_details("Updated product", &updated);
                        }
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("product set-editorial-rules", &other)),
            }
        }
        ProductCommand::SetExternalTracker(args) => {
            if !args.unset && args.kind.is_none() {
                return Err(CliError::usage(
                    "provide either --kind (with kind-specific flags) or --unset",
                ));
            }
            let selector = args.selector.clone();
            let product = resolve_product(&mut client, Some(selector), ctx).await?;
            let (kind, config) = if args.unset {
                (None, None)
            } else {
                let kind = args.kind.as_deref().unwrap_or("github").to_owned();
                let config = build_external_tracker_config(&kind, &args)?;
                (Some(kind), Some(config))
            };
            let input = SetProductExternalTrackerInput {
                product_id: product.id.clone(),
                kind,
                config,
                unset: args.unset,
            };
            let response = client
                .send_request(&FrontendRequest::SetProductExternalTracker { input })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::WorkItemUpdated { item } => {
                    let updated = expect_product(item)?;
                    print_entity(ctx, &serde_json::json!({ "product": updated }), || {
                        if args.unset {
                            if !ctx.quiet {
                                println!("External tracker binding removed from product {}.", updated.slug);
                            }
                        } else {
                            print_product_details("Updated product", &updated);
                        }
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("product set-external-tracker", &other)),
            }
        }
        ProductCommand::SyncExternalTracker(args) => {
            let product = resolve_product(&mut client, Some(args.selector), ctx).await?;
            let response = client
                .send_request(&FrontendRequest::SyncProductExternalTracker {
                    product_id: product.id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ExternalTrackerSyncStarted { product_id } => print_entity(
                    ctx,
                    &serde_json::json!({ "product_id": product_id, "synced": true }),
                    || {
                        if !ctx.quiet {
                            println!("External tracker sync complete for product {}.", product.slug);
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("product sync-external-tracker", &other)),
            }
        }
    }
}

pub(crate) async fn run_project_command(command: ProjectCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        ProjectCommand::Create(args) => {
            if args.no_design_task && args.design_reasoning_effort_xhigh {
                return Err(CliError::usage(
                    "--design-reasoning-effort-xhigh cannot be used with --no-design-task",
                ));
            }
            let product = resolve_product(&mut client, args.product, ctx).await?;
            let name = required_text(args.name, "Project name", ctx)?;
            let description = optional_text(args.description, "Description", ctx)?;
            let goal = optional_text(args.goal, "Goal", ctx)?;

            let project = create_project(
                &mut client,
                CreateProjectInput {
                    product_id: product.id.clone(),
                    name,
                    description,
                    goal,
                    // Project creation auto-creates a `kind = 'design'`
                    // task as the project's first row. The global
                    // `--no-autostart` flag, which already gates
                    // chore/task auto-dispatch, now also gates that
                    // design task so a single mental model covers
                    // every work-item kind.
                    autostart: !ctx.no_autostart,
                    no_design_task: args.no_design_task,
                    design_reasoning_effort_xhigh: args.design_reasoning_effort_xhigh,
                },
            )
            .await?;

            // Surface the auto-spawned `kind=design` seed task so
            // callers (notably the coordinator) can write a design
            // brief onto it without a follow-up `task list` call.
            // `create_project` inserts the design task in the same
            // sqlite transaction, so it's always present by the
            // time we get the project back.
            let design_task = list_tasks(&mut client, &product.id, Some(&project.id), None, false)
                .await?
                .into_iter()
                .find(|t| t.kind == boss_protocol::TaskKind::Design)
                .map(with_display_status);

            print_entity(
                ctx,
                &serde_json::json!({
                    "project": project,
                    "design_task": design_task,
                }),
                || {
                    print_project_details("Created project", &project, None, false);
                    if let Some(task) = design_task.as_ref() {
                        println!(
                            "Design task: {} (autostart={}, status={})",
                            task.id, task.autostart, task.status
                        );
                    }
                },
            )
        }
        ProjectCommand::List(args) => {
            let product = resolve_product(&mut client, args.product, ctx).await?;
            let dep_filter = args.dep.resolve(&mut client, &product.id).await?;
            let repo_selector = args.repo.as_deref().map(RepoSelector::parse).transpose()?;
            let products = listing_products(&mut client, dep_filter.as_ref(), Some(&product)).await?;
            let mut listed = Vec::new();
            for product in &products {
                listed.push(list_projects(&mut client, &product.id, dep_filter.clone()).await?);
            }
            let resolved_ids = if args.ids.is_empty() {
                Vec::new()
            } else if dep_filter.is_none() {
                resolve_ids_for_listing(&mut client, ctx, &args.ids, &product.id, &listed[0], |p| {
                    (p.id.as_str(), p.short_id)
                })
                .await?
            } else {
                let mut unfiltered = Vec::new();
                for product in &products {
                    unfiltered.extend(list_projects(&mut client, &product.id, None).await?);
                }
                resolve_ids_for_listing(&mut client, ctx, &args.ids, &product.id, &unfiltered, |p| {
                    (p.id.as_str(), p.short_id)
                })
                .await?
            };
            let mut projects = Vec::new();
            for (product, rows) in products.iter().zip(listed) {
                projects.extend(apply_project_list_filters(
                    rows,
                    ProjectListCriteria::builder()
                        .statuses(&args.status)
                        .maybe_match_term(args.match_term.as_deref())
                        .ids(&resolved_ids)
                        .parked(args.parked.filter())
                        .build(),
                    repo_selector.as_ref(),
                    product.repo_remote_url.as_deref(),
                ));
            }
            projects.truncate(args.limit.unwrap_or(usize::MAX));
            let rows = rows_json(&projects, &products, |p| &p.product_id)?;
            print_entity(
                ctx,
                &serde_json::json!({ "product": product, "projects": rows }),
                || print_projects_table(&projects, args.with_primary_id, product_column(&products).as_ref()),
            )
        }
        ProjectCommand::Deps(args) => crate::project_deps::run(args, &mut client, ctx).await,
        ProjectCommand::Show(args) => {
            let with_primary_id = args.with_primary_id;
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let detail = list_dependencies_detailed(
                &mut client,
                ListDependenciesInput {
                    work_item: project.id.clone(),
                    direction: Some(DependencyDirection::Both),
                },
            )
            .await?;
            let design_doc = resolve_project_design_doc(&mut client, &project.id).await?;
            let (_, project_plan) = list_planner_runs_with_plan(&mut client, &project.id).await?;
            let tasks: Vec<Task> = list_tasks(&mut client, &product.id, Some(&project.id), None, false)
                .await?
                .into_iter()
                .map(with_display_status)
                .collect();
            print_entity(
                ctx,
                &serde_json::json!({
                    "project": project,
                    "dependencies": detail,
                    "design_doc": design_doc,
                    "project_plan": project_plan,
                    "tasks": tasks,
                }),
                || {
                    print_project_details("Project", &project, Some(&product), with_primary_id);
                    if let Some(line) = format_project_design_doc_line(&design_doc.state) {
                        println!("Design doc: {line}");
                    }
                    if let Some(plan) = &project_plan {
                        print_project_plan_review_section(plan);
                    }
                    print_dependency_section(&detail, Some(&product.slug));
                    println!("\nTasks:");
                    print_tasks_table(&tasks, with_primary_id);
                },
            )
        }
        ProjectCommand::Update(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                name: args.name,
                description: args.description,
                force_shrink: args.force_shrink,
                goal: args.goal,
                status: args.status.map(|status| status.as_str().to_owned()),
                priority: args.priority.map(|priority| priority.as_str().to_owned()),
                ..WorkItemPatch::default()
            };
            ensure_patch_present(
                &patch,
                "provide at least one field to update, such as --goal or --priority",
            )?;
            let item = update_work_item(&mut client, &project.id, patch).await?;
            let project = expect_project(item)?;
            print_entity(ctx, &serde_json::json!({ "project": project }), || {
                print_project_details("Updated project", &project, None, false);
            })
        }
        ProjectCommand::Park(args) => {
            run_park_project(&mut client, ctx, args.product, args.selector, true, args.reason).await
        }
        ProjectCommand::Unpark(args) => {
            run_park_project(&mut client, ctx, args.product, args.selector, false, None).await
        }
        ProjectCommand::Delete(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                status: Some(ProjectStatusArg::Archived.as_str().to_owned()),
                ..WorkItemPatch::default()
            };
            let archived = expect_project(update_work_item(&mut client, &project.id, patch).await?)?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "project": archived,
                    "deleted": true,
                    "archived": true,
                }),
                || {
                    if !ctx.quiet {
                        println!(
                            "Archived project {} ({}) — projects are not hard-deleted.",
                            archived.name, archived.slug,
                        );
                    }
                },
            )
        }
        ProjectCommand::Move(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let patch = WorkItemPatch {
                status: Some(args.target.as_str().to_owned()),
                ..WorkItemPatch::default()
            };
            let moved = expect_project(update_work_item(&mut client, &project.id, patch).await?)?;
            print_entity(ctx, &serde_json::json!({ "project": moved }), || {
                print_project_details("Moved project", &moved, None, false);
            })
        }
        ProjectCommand::SetDesignDoc(args) => {
            if !args.unset && args.path.is_none() {
                return Err(CliError::usage(
                    "provide --path <p> (with optional --repo/--branch) or --unset",
                ));
            }
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let input = if args.unset {
                SetProjectDesignDocInput {
                    project_id: project.id.clone(),
                    unset: true,
                    ..SetProjectDesignDocInput::default()
                }
            } else {
                SetProjectDesignDocInput {
                    project_id: project.id.clone(),
                    design_doc_repo_remote_url: args.repo,
                    design_doc_branch: args.branch,
                    design_doc_path: args.path,
                    unset: false,
                }
            };
            let updated = set_project_design_doc(&mut client, input).await?;
            let resolved = resolve_project_design_doc(&mut client, &updated.id).await?;
            print_entity(
                ctx,
                &serde_json::json!({ "project": updated, "design_doc": resolved }),
                || {
                    print_project_details("Updated project", &updated, None, false);
                    if let Some(line) = format_project_design_doc_line(&resolved.state) {
                        println!("Design doc: {line}");
                    }
                },
            )
        }
        ProjectCommand::OpenDesign(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let resolved = resolve_project_design_doc(&mut client, &project.id).await?;
            let action = decide_open_design_action(&resolved.state, args.web)?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "project_id": project.id,
                    "design_doc": resolved,
                    "action": action.as_json(),
                }),
                || {
                    if !ctx.quiet {
                        println!("{}", action.human_summary());
                    }
                },
            )?;
            if !args.print {
                action.launch()?;
            }
            Ok(())
        }
        ProjectCommand::LintDesignDocs(args) => {
            let products = match args.product {
                Some(selector) => vec![resolve_product(&mut client, Some(selector), ctx).await?],
                None => list_products(&mut client).await?,
            };
            let mut entries: Vec<LintDesignDocEntry> = Vec::new();
            for product in &products {
                let projects = list_projects(&mut client, &product.id, None).await?;
                for project in projects {
                    let state = if project.design_doc_path.is_some() {
                        Some(resolve_project_design_doc(&mut client, &project.id).await?.state)
                    } else {
                        None
                    };
                    if let Some(entry) = classify_lint_finding(
                        product,
                        &project,
                        state.as_ref(),
                        check_design_doc_file_exists,
                        args.include_missing,
                        args.include_unverified,
                    ) {
                        entries.push(entry);
                    }
                }
            }
            entries.sort_by(|a, b| {
                a.product_slug
                    .cmp(&b.product_slug)
                    .then_with(|| a.project_slug.cmp(&b.project_slug))
            });
            let broken_count = entries
                .iter()
                .filter(|entry| entry.severity == LintSeverity::Broken)
                .count();
            print_entity(
                ctx,
                &serde_json::json!({
                    "entries": entries,
                    "scanned_products": products.iter().map(|p| &p.id).collect::<Vec<_>>(),
                    "broken_count": broken_count,
                }),
                || print_lint_design_docs_table(&entries),
            )?;
            if broken_count > 0 {
                Err(CliError::application(format!(
                    "{broken_count} project(s) have broken design-doc pointers"
                )))
            } else {
                Ok(())
            }
        }
        ProjectCommand::Plan(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let result = plan_project(&mut client, &project.id, args.force, args.dry_run, args.cap).await?;
            print_entity(ctx, &result, || print_plan_project_result(&result))
        }
        ProjectCommand::Postmortem(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let (task, created) = start_project_postmortem(&mut client, &project.id).await?;
            let message = if created {
                format!("Started project postmortem: {}", task.id)
            } else {
                format!("Project postmortem already exists: {} (no-op)", task.id)
            };
            print_entity(
                ctx,
                &serde_json::json!({ "task": task, "created": created, "message": message }),
                || {
                    if !ctx.quiet {
                        println!("{message}");
                    }
                },
            )
        }
        ProjectCommand::Release(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let (run_id, released) = release_project(&mut client, &project.id).await?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "project_id": project.id,
                    "run_id": run_id,
                    "released": released,
                }),
                || {
                    if !ctx.quiet {
                        println!(
                            "Released {released} staged task(s) from planner run {run_id} — dispatch begins on \
                             the next reconcile pass."
                        );
                    }
                },
            )
        }
        ProjectCommand::Unpopulate(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let (deleted, preserved) = unpopulate_project(&mut client, &project.id, &args.run).await?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "project_id": project.id,
                    "run_id": args.run,
                    "deleted": deleted,
                    "preserved": preserved,
                }),
                || {
                    if !ctx.quiet {
                        println!(
                            "Deleted {} staged task(s) from planner run {}.",
                            deleted.len(),
                            args.run
                        );
                        if !preserved.is_empty() {
                            println!(
                                "Preserved {} task(s) already released and dispatched (not deleted):",
                                preserved.len()
                            );
                            for task in &preserved {
                                println!("  {} ({})", task.name, task.id);
                            }
                        }
                    }
                },
            )
        }
        ProjectCommand::PlanRuns(args) => {
            let product = resolve_product_inferable(&mut client, args.product, Some(&args.selector), ctx).await?;
            let project = resolve_project(&mut client, &product.id, Some(args.selector), ctx).await?;
            let (runs, project_plan) = list_planner_runs_with_plan(&mut client, &project.id).await?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "project_id": project.id,
                    "runs": runs,
                    "project_plan": project_plan,
                }),
                || {
                    if let Some(plan) = &project_plan {
                        print_project_plan_review_section(plan);
                        println!();
                    }
                    print_planner_runs_table(&runs);
                },
            )
        }
        ProjectCommand::Depend { command } => run_depend_command(command, &mut client, ctx).await,
    }
}

pub(crate) async fn run_task_command(command: TaskCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        TaskCommand::RequestCritical { ids, ask } => request_critical(&mut client, ctx, ids, ask).await,
        TaskCommand::Create(args) => {
            // `--automation`: the triage agent's create path. The produced
            // task is product-level (no project) and routed to the automations
            // pool; the engine owns provenance stamping + the cap re-check.
            if let Some(selector) = args.automation.clone() {
                let product = resolve_optional_product(&mut client, args.product.clone(), ctx).await?;
                let automation = resolve_automation(&mut client, &selector, product.as_ref()).await?;
                let name = required_text(args.name, "Task name", ctx)?;
                let description = optional_text(args.description, "Description", ctx)?;
                // Non-blocking decision-overlap warning (same as the main create path).
                warn_if_overlapping_decision(&mut client, &automation.product_id, &name).await;
                let task = create_automation_task(
                    &mut client,
                    &automation.id,
                    name,
                    description,
                    args.target_file,
                    args.target_symbol,
                )
                .await?;
                let task = with_display_status(task);
                return print_entity(ctx, &serde_json::json!({ "task": task }), || {
                    print_task_details("Created automation task", &task, None, false);
                });
            }
            if !args.target_file.is_empty() || !args.target_symbol.is_empty() {
                return Err(CliError::application(
                    "--target-file/--target-symbol are only valid with --automation",
                ));
            }
            let product = resolve_product_inferable(&mut client, args.product, args.project.as_deref(), ctx).await?;
            let project = resolve_project(&mut client, &product.id, args.project, ctx).await?;
            let name = required_text(args.name, "Task name", ctx)?;
            let description = optional_text(args.description, "Description", ctx)?;
            let prompt_text = compose_prompt_text(&name, description.as_deref());
            let resolved_repo = create_time_repo(
                &mut client,
                &product,
                args.repo_remote_url.as_deref(),
                args.target_repo.as_deref(),
                &prompt_text,
                ctx.allow_input,
            )
            .await?;
            // Only error on unresolved repo for multi-repo products (no product default).
            // Single-repo products return None intentionally; the engine inherits from the product.
            if args.target_repo.is_none()
                && product.repo_remote_url.is_none()
                && resolved_repo.is_none()
                && !ctx.allow_input
            {
                return Err(repo_resolution::unresolved_repo_error(&product.slug));
            }
            // Non-blocking: warn on stderr when this name overlaps an active
            // product decision. Never fails the create, never touches stdout.
            warn_if_overlapping_decision(&mut client, &product.id, &name).await;
            let model_override = normalize_non_empty(args.model);
            let driver = normalize_non_empty(args.driver);
            validate_driver_model_pair(driver.as_deref(), model_override.as_deref())?;
            let depends_on = resolve_depends_on(&mut client, ctx, &args.depends_on, &product.id).await?;
            let task = create_task(
                &mut client,
                CreateTaskInput::builder()
                    .product_id(product.id)
                    .project_id(project.id)
                    .name(name)
                    .maybe_description(description)
                    .autostart(!ctx.no_autostart && !args.human_driven)
                    .deferred(args.deferred)
                    .human_driven(args.human_driven)
                    .depends_on(depends_on)
                    .maybe_priority(args.priority.map(|priority| priority.as_str().to_owned()))
                    .created_via(CREATED_VIA_CLI)
                    .maybe_repo_remote_url(resolved_repo)
                    .maybe_effort_level(args.effort.map(EffortLevel::from))
                    .maybe_effort_matched_rule(args.effort_matched_rule)
                    .maybe_effort_reasons(args.effort_reasons)
                    .maybe_model_override(model_override)
                    .maybe_reasoning(args.reasoning.map(ReasoningMode::from))
                    .maybe_driver(driver)
                    .force_duplicate(args.force_duplicate)
                    .build(),
            )
            .await?;
            let task = with_display_status(task);
            print_entity(ctx, &serde_json::json!({ "task": task }), || {
                print_task_details("Created task", &task, None, false);
            })
        }
        TaskCommand::List(args) => task_list::run(&mut client, ctx, args).await,
        TaskCommand::ByPr(args) => run_by_pr(&mut client, ctx, args).await,
        TaskCommand::ByExec(args) => run_by_exec(&mut client, ctx, args).await,
        TaskCommand::Executions(args) => run_task_executions(&mut client, ctx, args).await,
        TaskCommand::DismissQuestion(TaskDismissQuestionArgs {
            id,
            product,
            question,
            note,
        }) => {
            let id = if id.trim().starts_with("oq_") {
                id
            } else {
                resolve_selector_to_primary_id(&mut client, ctx, &id, product).await?
            };
            let response = client
                .send_request(&FrontendRequest::DismissOperatorQuestion {
                    id,
                    question_id: question,
                    note,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::WorkItemUpdated { item } => print_entity(ctx, &item, || println!("Question dismissed.")),
                FrontendEvent::OperatorQuestionError { error } => Err(CliError::application(error.to_string())),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("task dismiss-question", &other)),
            }
        }
        TaskCommand::Answer(mut args) => {
            if !args.id.trim().starts_with("oq_") {
                args.id = resolve_selector_to_primary_id(&mut client, ctx, &args.id, args.product.clone()).await?;
            }
            let questions = if args.choice.is_some() {
                match client.call(rpc::ListOperatorQuestions { id: args.id.clone() }).await {
                    Ok(rpc::replies::OperatorQuestionsList { questions }) => questions,
                    Err(boss_client::RpcCallError::Transport(err)) => return Err(CliError::internal(err)),
                    Err(boss_client::RpcCallError::Reply(event)) => match *event {
                        FrontendEvent::OperatorQuestionError { .. }
                        | FrontendEvent::WorkError { .. }
                        | FrontendEvent::Error { .. } => Vec::new(),
                        other => return Err(unexpected_event("task answer questions", &other)),
                    },
                }
            } else {
                Vec::new()
            };
            let request = answer_for_questions(args, &questions, ctx.no_autostart);
            let response = client.send_request(&request).await.map_err(CliError::internal)?;
            let item = answer_outcome(response)?;
            print_entity(ctx, &item, || println!("Answer recorded."))
        }
        TaskCommand::Show(args) => run_show_leaf(&mut client, ctx, args, false).await,
        TaskCommand::Update(args) => run_update_leaf(&mut client, ctx, *args).await,
        TaskCommand::Complete(args) => run_complete_human_driven(&mut client, ctx, args).await,
        TaskCommand::Move(args) => run_move_leaf(&mut client, ctx, args).await,
        TaskCommand::Delete(args) => run_delete_leaf(&mut client, ctx, args).await,
        TaskCommand::Restore(args) => run_restore_leaf(&mut client, ctx, args).await,
        TaskCommand::Park(args) => run_park_leaf(&mut client, ctx, args, true).await,
        TaskCommand::Unpark(args) => {
            run_park_leaf(
                &mut client,
                ctx,
                TaskParkArgs {
                    id: args.id,
                    product: args.product,
                    reason: None,
                    until: None,
                    clear_until: false,
                },
                false,
            )
            .await
        }
        TaskCommand::Reorder(args) => {
            let product = resolve_product_inferable(&mut client, args.product, args.project.as_deref(), ctx).await?;
            let project = resolve_project(&mut client, &product.id, args.project, ctx).await?;
            if args.ids.is_empty() {
                return Err(CliError::usage("provide at least one task id via --ids"));
            }
            reorder_project_tasks(&mut client, &project.id, &args.ids).await?;
            print_entity(
                ctx,
                &serde_json::json!({ "project_id": project.id, "task_ids": args.ids }),
                || {
                    if !ctx.quiet {
                        println!("Reordered {} tasks for project {}", args.ids.len(), project.name);
                    }
                },
            )
        }
        TaskCommand::Depend { command } => run_depend_command(command, &mut client, ctx).await,
        TaskCommand::BindPr(args) => run_bind_pr(&mut client, ctx, args).await,
        TaskCommand::SetDoc(args) => run_task_set_doc(&mut client, ctx, args).await,
        TaskCommand::LinkExternal(args) => run_link_external(&mut client, ctx, args).await,
        TaskCommand::UnlinkExternal(args) => run_unlink_external(&mut client, ctx, args).await,
        TaskCommand::CreateMany(args) => run_task_create_many(&mut client, ctx, args).await,
        TaskCommand::CreateInvestigation(args) => run_create_investigation(&mut client, ctx, args).await,
        TaskCommand::CreateRevision(args) => run_create_revision(&mut client, ctx, args).await,
        TaskCommand::ListRevisions(args) => run_list_revisions(&mut client, ctx, args).await,
        TaskCommand::Comment(args) => run_kind_comment(&mut client, ctx, args).await,
    }
}

pub(crate) async fn run_chore_command(command: ChoreCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        ChoreCommand::RequestCritical { ids, ask } => request_critical(&mut client, ctx, ids, ask).await,
        ChoreCommand::Create(args) => {
            let product = resolve_product(&mut client, args.product, ctx).await?;
            let name = required_text(args.name, "Chore name", ctx)?;
            let description = optional_text(args.description, "Description", ctx)?;
            let prompt_text = compose_prompt_text(&name, description.as_deref());
            let resolved_repo = create_time_repo(
                &mut client,
                &product,
                args.repo_remote_url.as_deref(),
                args.target_repo.as_deref(),
                &prompt_text,
                ctx.allow_input,
            )
            .await?;
            // Only error on unresolved repo for multi-repo products (no product default).
            // Single-repo products return None intentionally; the engine inherits from the product.
            if args.target_repo.is_none()
                && product.repo_remote_url.is_none()
                && resolved_repo.is_none()
                && !ctx.allow_input
            {
                return Err(repo_resolution::unresolved_repo_error(&product.slug));
            }
            // Non-blocking: warn on stderr when this name overlaps an active
            // product decision. Never fails the create, never touches stdout.
            warn_if_overlapping_decision(&mut client, &product.id, &name).await;
            let model_override = normalize_non_empty(args.model);
            let driver = normalize_non_empty(args.driver);
            validate_driver_model_pair(driver.as_deref(), model_override.as_deref())?;
            let depends_on = resolve_depends_on(&mut client, ctx, &args.depends_on, &product.id).await?;
            let chore = create_chore(
                &mut client,
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name(name)
                    .maybe_description(description)
                    .autostart(!ctx.no_autostart && !args.human_driven)
                    .deferred(args.deferred)
                    .human_driven(args.human_driven)
                    .depends_on(depends_on)
                    .maybe_priority(args.priority.map(|priority| priority.as_str().to_owned()))
                    .created_via(CREATED_VIA_CLI)
                    .maybe_repo_remote_url(resolved_repo)
                    .maybe_effort_level(args.effort.map(EffortLevel::from))
                    .maybe_effort_matched_rule(args.effort_matched_rule)
                    .maybe_effort_reasons(args.effort_reasons)
                    .maybe_model_override(model_override)
                    .maybe_reasoning(args.reasoning.map(ReasoningMode::from))
                    .maybe_driver(driver)
                    .force_duplicate(args.force_duplicate)
                    .build(),
            )
            .await?;
            let chore = with_display_status(chore);
            print_entity(ctx, &serde_json::json!({ "chore": chore }), || {
                print_task_details("Created chore", &chore, None, false);
            })
        }
        ChoreCommand::List(args) => {
            let updated_since = args
                .updated_since
                .as_deref()
                .map(|raw| cost_cmds::parse_epoch_bound(raw, boss_engine_utils::epoch_time::now_epoch_secs()))
                .transpose()?;
            let product = resolve_product(&mut client, args.product, ctx).await?;
            let dep_filter = args.dep.resolve(&mut client, &product.id).await?;
            let repo_selector = args.repo.as_deref().map(RepoSelector::parse).transpose()?;
            let products = listing_products(&mut client, dep_filter.as_ref(), Some(&product)).await?;
            let mut listed = Vec::new();
            for product in &products {
                listed.push(list_chores(&mut client, &product.id, dep_filter.clone(), args.include_deleted).await?);
            }
            let resolved_ids = if args.ids.is_empty() {
                Vec::new()
            } else if dep_filter.is_none() && args.include_deleted {
                resolve_ids_for_listing(&mut client, ctx, &args.ids, &product.id, &listed[0], |t| {
                    (t.id.as_str(), t.short_id)
                })
                .await?
            } else {
                // See the task-list arm: existence must be independent
                // of --include-deleted too, so a tombstoned id narrows
                // to an empty result instead of erroring as unknown.
                let mut unfiltered = Vec::new();
                for product in &products {
                    unfiltered.extend(list_chores(&mut client, &product.id, None, true).await?);
                }
                resolve_ids_for_listing(&mut client, ctx, &args.ids, &product.id, &unfiltered, |t| {
                    (t.id.as_str(), t.short_id)
                })
                .await?
            };
            let mut chores = Vec::new();
            for (product, rows) in products.iter().zip(listed) {
                chores.extend(apply_task_list_filters(
                    rows,
                    TaskListCriteria::builder()
                        .statuses(&args.status)
                        .priorities(&args.priority)
                        .maybe_updated_since(updated_since)
                        .maybe_match_term(args.match_term.as_deref())
                        .ids(&resolved_ids)
                        .include_archived(args.include_archived)
                        .parked(args.parked.filter())
                        .build(),
                    repo_selector.as_ref(),
                    product.repo_remote_url.as_deref(),
                ));
            }
            chores.truncate(args.limit.unwrap_or(usize::MAX));
            // Status filtering above runs against the stored vocabulary;
            // remap to the board names only for output.
            let chores: Vec<Task> = chores.into_iter().map(with_display_status).collect();
            let rows = rows_json(&chores, &products, |t| &t.product_id)?;
            print_entity(ctx, &serde_json::json!({ "chores": rows }), || {
                print_tasks_table_with_products(&chores, args.with_primary_id, product_column(&products).as_ref())
            })
        }
        ChoreCommand::Show(args) => run_show_leaf(&mut client, ctx, args, true).await,
        ChoreCommand::Update(args) => run_update_leaf(&mut client, ctx, *args).await,
        ChoreCommand::Move(args) => run_move_leaf(&mut client, ctx, args).await,
        ChoreCommand::Delete(args) => run_delete_leaf(&mut client, ctx, args).await,
        ChoreCommand::Restore(args) => run_restore_leaf(&mut client, ctx, args).await,
        ChoreCommand::Park(args) => run_park_leaf(&mut client, ctx, args, true).await,
        ChoreCommand::Unpark(args) => {
            run_park_leaf(
                &mut client,
                ctx,
                TaskParkArgs {
                    id: args.id,
                    product: args.product,
                    reason: None,
                    until: None,
                    clear_until: false,
                },
                false,
            )
            .await
        }
        ChoreCommand::Depend { command } => run_depend_command(command, &mut client, ctx).await,
        ChoreCommand::BindPr(args) => run_bind_pr(&mut client, ctx, args).await,
        ChoreCommand::LinkExternal(args) => run_link_external(&mut client, ctx, args).await,
        ChoreCommand::UnlinkExternal(args) => run_unlink_external(&mut client, ctx, args).await,
        ChoreCommand::CreateMany(args) => run_chore_create_many(&mut client, ctx, args).await,
        ChoreCommand::Comment(args) => run_kind_comment(&mut client, ctx, args).await,
    }
}

pub(crate) async fn run_comment_command(command: CommentCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        CommentCommand::List(args) => run_comment_list(ctx, args).await,
        CommentCommand::Show(args) => run_comment_show(ctx, args).await,
        CommentCommand::Runs(args) => run_comment_runs(ctx, args).await,
        CommentCommand::Create(args) => {
            let mut client = connect_for_work(ctx).await?;
            run_comment_create(&mut client, ctx, args).await
        }
        CommentCommand::Reply(args) => run_comment_reply(ctx, args).await,
        CommentCommand::GuideOutcome(args) => run_comment_guide_outcome(ctx, args).await,
    }
}

/// Default author stamp for CLI-authored comments — mirrors the app's
/// `user:<name>` convention (`user:cli` when `$USER` is unset).
pub(crate) fn default_comment_author() -> String {
    let name = std::env::var("USER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "cli".to_owned());
    format!("user:{name}")
}

/// `boss task comment` / `boss chore comment` — post a top-level comment on
/// a leaf work item via `CommentsCreate`. Resolves friendly short ids and
/// defaults the text-quote anchor to the item's name when `--exact` is
/// omitted (CLI free-form notes are not text selections).
pub(crate) async fn run_kind_comment(
    client: &mut BossClient,
    ctx: &RunContext,
    args: KindCommentArgs,
) -> Result<(), CliError> {
    if args.body.trim().is_empty() {
        return Err(CliError::usage("--body may not be empty"));
    }
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, args.product.clone()).await?;
    let (item, _label) = expect_leaf_work_item(get_work_item(client, &resolved_id).await?)?;
    let exact = args
        .exact
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| item.name.clone());
    if exact.trim().is_empty() {
        return Err(CliError::usage(
            "--exact may not be empty (work item has no name to default to)",
        ));
    }
    let author = args
        .author
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_comment_author);
    create_and_print_comment(
        client,
        ctx,
        CreateCommentInput {
            artifact_kind: "work_item".to_owned(),
            artifact_id: item.id,
            anchor: CommentAnchor {
                exact,
                prefix: args.prefix,
                suffix: args.suffix,
            },
            body: args.body,
            author,
            doc_version: "cli".to_owned(),
            plain_text_projection_version: 0,
        },
    )
    .await
}

/// `boss comment create` — kind-agnostic create over `CommentsCreate`.
/// `--task` is shorthand for a work-item thread (and enables name-default
/// for `--exact`); `--artifact` + `--artifact-kind` covers `pr_doc` keys.
pub(crate) async fn run_comment_create(
    client: &mut BossClient,
    ctx: &RunContext,
    args: CommentCreateArgs,
) -> Result<(), CliError> {
    if args.body.trim().is_empty() {
        return Err(CliError::usage("--body may not be empty"));
    }
    let (artifact_kind, artifact_id, default_exact) = match (args.task, args.artifact) {
        (Some(_), Some(_)) => return Err(CliError::usage("pass only one of --task or --artifact")),
        (None, None) => {
            return Err(CliError::usage(
                "pass --task <id> or --artifact <id> (with --artifact-kind)",
            ));
        }
        (Some(task_sel), None) => {
            let resolved_id = resolve_selector_to_primary_id(client, ctx, &task_sel, args.product.clone()).await?;
            let (item, _) = expect_leaf_work_item(get_work_item(client, &resolved_id).await?)?;
            ("work_item".to_owned(), item.id, Some(item.name))
        }
        (None, Some(artifact_id)) => (args.artifact_kind, artifact_id, None),
    };
    let exact = match args.exact.filter(|s| !s.trim().is_empty()).or(default_exact) {
        Some(exact) if !exact.trim().is_empty() => exact,
        _ => {
            return Err(CliError::usage(
                "--exact is required for non-work-item artifacts (and when the work item has no name)",
            ));
        }
    };
    // Free-form work-item notes have no document digest — stamp `cli`.
    // For `pr_doc` (and any other non-work_item kind) the caller must supply
    // the document version/digest the text-quote anchor refers to.
    let doc_version = match args.doc_version.filter(|s| !s.trim().is_empty()) {
        Some(v) => v,
        None if artifact_kind == "work_item" => "cli".to_owned(),
        None => {
            return Err(CliError::usage(
                "--doc-version is required when --artifact-kind is not work_item \
                 (pass the document digest/version the anchor refers to)",
            ));
        }
    };
    let author = args
        .author
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_comment_author);
    create_and_print_comment(
        client,
        ctx,
        CreateCommentInput {
            artifact_kind,
            artifact_id,
            anchor: CommentAnchor {
                exact,
                prefix: args.prefix,
                suffix: args.suffix,
            },
            body: args.body,
            author,
            doc_version,
            plain_text_projection_version: 0,
        },
    )
    .await
}

async fn create_and_print_comment(
    client: &mut BossClient,
    ctx: &RunContext,
    input: CreateCommentInput,
) -> Result<(), CliError> {
    match client
        .send_request(&FrontendRequest::CommentsCreate {
            input,
            guide_version_id: None,
        })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::CommentResult { comment } => {
            print_entity(ctx, &serde_json::json!({ "comment": comment }), || {
                if !ctx.quiet {
                    println!(
                        "Created comment {} on {}:{}",
                        comment.id, comment.artifact_kind, comment.artifact_id
                    );
                }
            })
        }
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("comment create", &other)),
    }
}

/// Resolve `boss comment list`'s `--task`/`--artifact`/`--artifact-kind`
/// flags to a single `(artifact_kind, artifact_id)` pair. Mirrors the
/// bossctl helper of the same shape so the two CLIs stay interchangeable.
pub(crate) fn resolve_comments_artifact(
    task: Option<String>,
    artifact: Option<String>,
    artifact_kind: String,
) -> Result<(String, String), CliError> {
    match (task, artifact) {
        (Some(_), Some(_)) => Err(CliError::usage("pass only one of --task or --artifact")),
        (Some(task_id), None) => Ok(("work_item".to_owned(), task_id)),
        (None, Some(artifact_id)) => Ok((artifact_kind, artifact_id)),
        (None, None) => Err(CliError::usage(
            "pass --task <id> or --artifact <id> (with --artifact-kind)",
        )),
    }
}

/// `boss comment list` — every comment on an artifact, each paired with
/// its thread-entry count and answer-agent running/failed flags. Engine
/// RPC over `CommentsList` (folds the bossctl direct-DB verb onto the
/// engine surface).
pub(crate) async fn run_comment_list(ctx: &RunContext, args: CommentListArgs) -> Result<(), CliError> {
    let (artifact_kind, artifact_id) = resolve_comments_artifact(args.task, args.artifact, args.artifact_kind)?;
    let mut client = connect_for_work(ctx).await?;
    let rpc::replies::CommentsList {
        artifact_kind,
        artifact_id,
        comments,
    } = client
        .call(rpc::CommentsList {
            artifact_kind: artifact_kind.clone(),
            artifact_id: artifact_id.clone(),
            include_resolved: args.include_resolved,
        })
        .await
        .map_err(|err| CliError::rpc("comment list", err))?;
    print_entity(
        ctx,
        &serde_json::json!({
            "artifact_kind": artifact_kind,
            "artifact_id": artifact_id,
            "comments": comments,
        }),
        || {
            if comments.is_empty() {
                println!("no comments on {artifact_kind}:{artifact_id}");
                return;
            }
            for entry in &comments {
                let c = &entry.comment;
                let intent = c.intent.as_deref().unwrap_or("(unclassified)");
                let answering = if entry.answer_agent_running {
                    "  [answer-agent running]"
                } else if entry.answer_agent_failed {
                    "  [answer-agent failed]"
                } else {
                    ""
                };
                println!(
                    "{}  [{}]  intent={}  thread={}{}",
                    c.id,
                    c.status,
                    intent,
                    entry.thread_entries.len(),
                    answering,
                );
                let preview: String = c.body.chars().take(80).collect();
                println!("  {preview}");
            }
        },
    )
}

/// `boss comment show <id>` — one comment's full detail + thread +
/// answer-agent-run history. Engine RPC over `CommentsGet`.
pub(crate) async fn run_comment_show(ctx: &RunContext, args: CommentShowArgs) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let rpc::replies::CommentsGetResult {
        comment,
        thread_entries,
        answer_agent_runs,
    } = client
        .call(rpc::CommentsGet {
            comment_id: args.comment_id,
        })
        .await
        .map_err(|err| CliError::rpc("comment show", err))?;
    print_entity(
        ctx,
        &serde_json::json!({
            "comment": comment,
            "thread_entries": thread_entries,
            "answer_agent_runs": answer_agent_runs,
        }),
        || {
            print_comment_detail(&comment);
            if thread_entries.is_empty() {
                println!("thread: (empty)");
            } else {
                println!("thread ({}):", thread_entries.len());
                for entry in &thread_entries {
                    println!(
                        "  {}  [{}]  {}  {}",
                        entry.created_at, entry.entry_kind, entry.author, entry.body,
                    );
                }
            }
            print_answer_agent_runs(&answer_agent_runs);
        },
    )
}

/// `boss comment runs <id>` — every `answer_agent_runs` row for a comment.
/// Engine RPC over `ListAnswerAgentRuns`.
pub(crate) async fn run_comment_runs(ctx: &RunContext, args: CommentRunsArgs) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let rpc::replies::AnswerAgentRunsList {
        comment_id,
        answer_agent_runs,
    } = client
        .call(rpc::ListAnswerAgentRuns {
            comment_id: args.comment_id.clone(),
        })
        .await
        .map_err(|err| CliError::rpc("comment runs", err))?;
    print_entity(
        ctx,
        &serde_json::json!({
            "comment_id": comment_id,
            "answer_agent_runs": answer_agent_runs,
        }),
        || print_answer_agent_runs(&answer_agent_runs),
    )
}

fn print_comment_detail(c: &WorkComment) {
    println!("{}", c.id);
    println!("  artifact:        {}:{}", c.artifact_kind, c.artifact_id);
    println!("  doc_version:     {}", c.doc_version);
    println!("  status:          {}", c.status);
    println!(
        "  anchor:          exact={:?} prefix={:?} suffix={:?}",
        c.anchor.exact, c.anchor.prefix, c.anchor.suffix,
    );
    println!("  author:          {}", c.author);
    println!("  body:            {}", c.body);
    let confidence = c
        .intent_confidence
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_owned());
    println!(
        "  intent:          {}  (confidence={confidence})",
        c.intent.as_deref().unwrap_or("(unclassified)"),
    );
    if let Some(classified_at) = &c.intent_classified_at {
        println!("  classified_at:   {classified_at}");
    }
    if let Some(actor) = &c.intent_overridden_by {
        println!("  intent_override: {actor}");
    }
    println!("  created_at:      {}", c.created_at);
    println!("  updated_at:      {}", c.updated_at);
    if let Some(dismissed) = &c.dismissed_at {
        println!("  dismissed_at:    {dismissed}");
    }
    if let Some(revise_task_id) = &c.revise_task_id {
        println!("  revise_task_id:  {revise_task_id}");
    }
    if c.revise_needs_attention {
        println!("  needs_attention: true");
    }
    if let Some(revise_error) = &c.revise_error {
        println!("  revise_error:    {revise_error}");
    }
}

fn print_answer_agent_runs(runs: &[AnswerAgentRun]) {
    if runs.is_empty() {
        println!("answer_agent_runs: (none)");
        return;
    }
    println!("answer_agent_runs ({}):", runs.len());
    for run in runs {
        let err = run.error_kind.as_deref().unwrap_or("-");
        println!(
            "  {}  [{}]  turn={}  created={}  error={}",
            run.id, run.status, run.thread_turn, run.created_at, err,
        );
        if let Some(reply) = &run.reply_body {
            let preview: String = reply.chars().take(120).collect();
            println!("    reply: {preview}");
        }
    }
}

/// `boss comment reply --body <TEXT>` — the answer agent's sole write
/// action (P3b of `comment-triggered-document-revisions.md`). Reads the
/// target run from the process's own `BOSS_RUN_ID` env var (set by the
/// engine for the whole worker session, inherited by every Bash child,
/// including this one) rather than any CLI-supplied id — see
/// `CommentCommand::Reply`'s doc comment for why.
pub(crate) async fn run_comment_reply(ctx: &RunContext, args: CommentReplyArgs) -> Result<(), CliError> {
    let run_id = std::env::var("BOSS_RUN_ID").map_err(|_| {
        CliError::usage(
            "BOSS_RUN_ID is not set — `boss comment reply` only works inside a Boss \
             answer-agent worker session.",
        )
    })?;
    if args.body.trim().is_empty() {
        return Err(CliError::usage("--body may not be empty"));
    }
    let proposed_edit = load_proposed_edit_arg(args.proposed_edit.as_deref())?;
    let mut client = connect_for_work(ctx).await?;
    match client
        .send_request(&FrontendRequest::CommentsPostAnswer {
            run_id,
            body: args.body,
            proposed_edit,
        })
        .await
        .map_err(CliError::internal)?
    {
        FrontendEvent::CommentResult { comment } => {
            print_entity(ctx, &serde_json::json!({ "comment": comment }), || {
                if !ctx.quiet {
                    println!("Reply posted; comment {} is now '{}'.", comment.id, comment.status);
                }
            })
        }
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        FrontendEvent::WorkerGatewayResult { status, value } => {
            crate::propose::print_gateway_result(ctx, &status, &value)
        }
        FrontendEvent::ProposalRejected { error } => Err(CliError::application(error.message)),
        other => Err(unexpected_event("comment reply", &other)),
    }
}

/// `boss comment guide-outcome` — revision worker records a grounded
/// per-comment disposition for guide feedback. Reads `BOSS_RUN_ID`.
pub(crate) async fn run_comment_guide_outcome(ctx: &RunContext, args: CommentGuideOutcomeArgs) -> Result<(), CliError> {
    let run_id = std::env::var("BOSS_RUN_ID").map_err(|_| {
        CliError::usage(
            "BOSS_RUN_ID is not set — `boss comment guide-outcome` only works inside a Boss \
             revision worker session.",
        )
    })?;
    let disposition = boss_protocol::GuideCommentDisposition::parse(&args.disposition)
        .ok_or_else(|| CliError::usage("--disposition must be source_changed, answered, or no_change"))?;
    if args.body.trim().is_empty() {
        return Err(CliError::usage("--body may not be empty"));
    }
    let mut client = connect_for_work(ctx).await?;
    match client
        .send_request(&FrontendRequest::CommentsRecordGuideOutcome {
            run_id,
            comment_id: args.comment_id,
            disposition,
            body: args.body,
            request_regeneration: args.regenerate,
        })
        .await
        .map_err(CliError::internal)?
    {
        // A spoke-hosted worker's outcome is queued for the hub, not applied yet.
        FrontendEvent::WorkerGatewayResult { status, value } => {
            crate::propose::print_gateway_result(ctx, &status, &value)
        }
        FrontendEvent::CommentResult { comment } => {
            print_entity(ctx, &serde_json::json!({ "comment": comment }), || {
                if !ctx.quiet {
                    println!("Recorded guide outcome for comment {}.", comment.id);
                }
            })
        }
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        FrontendEvent::ProposalRejected { error } => Err(CliError::application(error.message)),
        other => Err(unexpected_event("comment guide-outcome", &other)),
    }
}

/// Shared handler for `boss task show <id>` and `boss chore show <id>`.
/// Routes any leaf work item id through the same path. The JSON row
/// is *not* wrapped under a dynamic `task`/`chore` key — its fields
/// (including `kind`, from the `Task` struct itself) sit at the top
/// level alongside `dependencies`/`executions`/`attention_items`/
/// `attention_groups`, so `.status` resolves the same way regardless
/// of which kind the resolved item turned out to be.
///
/// `chore_only`: when `true` (called from `boss chore show`), resolving
/// a friendly short id to a non-chore task-table row produces a
/// "wrong kind" error naming the correct verb.
pub(crate) async fn run_show_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskIdArg,
    chore_only: bool,
) -> Result<(), CliError> {
    let with_primary_id = args.with_primary_id;
    let work_item = match parse_work_item_selector(&args.id) {
        WorkItemSelector::ShortId(n) => {
            let item = resolve_short_id_item(client, ctx, args.product, n).await?;
            check_task_kind_for_verb(&item, n, chore_only)?;
            item
        }
        WorkItemSelector::ProductShortId { product_slug, n } => {
            let item = resolve_short_id_item(client, ctx, Some(product_slug), n).await?;
            check_task_kind_for_verb(&item, n, chore_only)?;
            item
        }
        WorkItemSelector::PrimaryId(id) | WorkItemSelector::Other(id) => get_work_item(client, &id).await?,
    };
    let (item, label) = expect_leaf_work_item(work_item)?;
    let item = with_display_status(item);
    let product = expect_product(get_work_item(client, &item.product_id).await?)?;
    let detail = list_dependencies_detailed(
        client,
        ListDependenciesInput {
            work_item: item.id.clone(),
            direction: Some(DependencyDirection::Both),
        },
    )
    .await?;
    let (executions, executions_total) = list_executions_for_item(client, &item.id).await?;
    let execution_runs = list_execution_runs(client, &executions).await?;
    let runtime = get_task_runtime(client, &item.id).await?;
    let attention_items = list_attention_items_for_work_item(client, &item.id).await?;
    let rpc::replies::OperatorQuestionsList { questions } = client
        .call(rpc::ListOperatorQuestions { id: item.id.clone() })
        .await
        .map_err(|err| CliError::rpc("operator question history", err))?;
    let attention_groups = list_attention_groups(client, &product.id, None, Some(item.id.clone()), None, None).await?;
    let field_audit = field_audit_from_reply(
        client
            .call(rpc::ListTaskFieldAudit { id: item.id.clone() })
            .await
            .map(FrontendEvent::from)
            .or_else(|err| match err {
                boss_client::RpcCallError::Transport(err) => Err(err),
                boss_client::RpcCallError::Reply(event) => Ok(*event),
            }),
    );
    // Review findings the worker rejected with evidence, and how the owner ruled.
    // Additive like `field_audit`: degrade to empty + stderr warning on error
    // (for example, talking to an older engine).
    let finding_dispositions = finding_dispositions_from_reply(
        boss_client::finding_disposition_report::fetch(
            client,
            boss_protocol::FindingDispositionFilter {
                work_item_id: Some(item.id.clone()),
                include_chain_revisions: true,
                rows_only: true,
                ..Default::default()
            },
        )
        .await,
    );
    // Background coordinator activity (`gatekeeper_actions` targeting this item
    // plus `bg_coordinator.notes`). Additive and silently omitted for workers.
    let background_activity = gatekeeper_activity_from_reply(
        client
            .call(rpc::GetGatekeeperDigest {
                product_id: None,
                work_item_id: Some(item.id.clone()),
                limit: Some(10),
            })
            .await
            .map(FrontendEvent::from)
            .or_else(|err| match err {
                boss_client::RpcCallError::Transport(err) => Err(err),
                boss_client::RpcCallError::Reply(event) => Ok(*event),
            }),
    );
    let project_plan = if item.kind == boss_protocol::TaskKind::Design
        && let Some(project_id) = item.project_id.as_deref()
    {
        let (_, plan) = list_planner_runs_with_plan(client, project_id).await?;
        plan.filter(|plan| plan.design_task_id == item.id)
    } else {
        None
    };
    let merge_history = crate::merge_intent_history::history(&field_audit);
    let mut task_json = task_json_with_runtime(&item, &runtime)?;
    // These keys share a namespace with `Task`'s own serialized fields, so a
    // future `Task` field named `dependencies`/`executions`/`attention_items`/
    // `attention_groups` would be silently overwritten by the insert below.
    if let serde_json::Value::Object(map) = &mut task_json {
        map.insert(
            "merge_intent_state".into(),
            crate::merge_intent_history::state(&item, &merge_history),
        );
        map.insert("merge_intent_history".into(), serde_json::json!(merge_history));
        map.insert(
            "operator_questions".into(),
            serde_json::to_value(&questions).map_err(CliError::internal)?,
        );
        map.insert(
            "dependencies".to_owned(),
            serde_json::to_value(&detail).map_err(CliError::internal)?,
        );
        map.insert(
            "executions".to_owned(),
            serde_json::to_value(&execution_runs).map_err(CliError::internal)?,
        );
        // `executions` holds only the newest few; the total tells a reader
        // whether anything was cut (`boss task executions` lists them all).
        map.insert("executions_total".to_owned(), serde_json::json!(executions_total));
        map.insert(
            "finding_dispositions".to_owned(),
            serde_json::to_value(&finding_dispositions).map_err(CliError::internal)?,
        );
        map.insert(
            "attention_items".to_owned(),
            serde_json::to_value(&attention_items).map_err(CliError::internal)?,
        );
        map.insert(
            "attention_groups".to_owned(),
            serde_json::to_value(&attention_groups).map_err(CliError::internal)?,
        );
        // Every recorded change to `deferred` / `autostart` and every
        // execution abandonment, oldest first, each with the actor, stable
        // reason code and code path (and calling process) behind it.
        map.insert(
            "field_audit".to_owned(),
            serde_json::to_value(
                field_audit
                    .iter()
                    .filter(|row| row.property != "merge_intent")
                    .collect::<Vec<_>>(),
            )
            .map_err(CliError::internal)?,
        );
        if let Some(digest) = &background_activity {
            map.insert("background_activity".to_owned(), background_activity_json(digest));
        }
        if let Some(plan) = &project_plan {
            map.insert(
                "project_plan".to_owned(),
                serde_json::to_value(plan).map_err(CliError::internal)?,
            );
        }
    } else {
        return Err(CliError::internal(anyhow::anyhow!("task JSON was not an object")));
    }
    print_entity(ctx, &task_json, || {
        print_task_details(label_titlecase(label), &item, Some(&product), with_primary_id);
        for record in &questions {
            for line in crate::operator_question_text::operator_question_lines(record) {
                println!("{line}");
            }
        }
        if !finding_dispositions.is_empty() {
            let has_resolution = finding_dispositions
                .iter()
                .any(|row| row.disposition == boss_protocol::SCOPE_DISPOSITION);
            let has_rejection = finding_dispositions
                .iter()
                .any(|row| row.disposition != boss_protocol::SCOPE_DISPOSITION);
            let heading = match (has_rejection, has_resolution) {
                (true, true) => "Recorded review findings:",
                (false, true) => "Findings resolved by a recorded scope disposition:",
                _ => "Rejected review findings:",
            };
            println!("{heading}");
            print!(
                "{}",
                boss_client::finding_disposition_report::render_rows(&finding_dispositions)
            );
        }
        print_attention_items_section(&attention_items);
        print_attention_groups_section(&attention_groups);
        if let Some(digest) = &background_activity {
            print_background_activity_section(digest);
        }
        if let Some(plan) = &project_plan {
            print_project_plan_review_section(plan);
        }
        print_runtime_section(&runtime);
        print_dependency_section(&detail, Some(&product.slug));
        print_executions_section(&execution_runs, executions_total, &item.id);
        crate::merge_intent_history::print(&merge_history);
        print_field_audit_section(&field_audit);
    })
}

fn print_project_plan_review_section(plan: &boss_protocol::ProjectPlanRecord) {
    println!(
        "Project plan ({} entries, {} edges): review={} (round {}, verdict={}, by={})",
        plan.plan.entries.len(),
        plan.plan.edges.len(),
        plan.review.status,
        plan.review.round,
        plan.review
            .verdict
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_owned()),
        plan.review.reviewed_by.as_deref().unwrap_or("-"),
    );
    if let Some(summary) = &plan.review.summary {
        println!("  Review summary: {summary}");
    }
    if let Some(question_id) = &plan.review.escalation_question_id {
        println!("  Escalation decision card: {question_id}");
    }
    if !plan.review.findings.is_empty() {
        println!("  Editorial findings:");
        for finding in &plan.review.findings {
            println!("    - {finding}");
        }
    }
}

/// Flag history is additive: an older engine, or a failed history read, must
/// not fail `boss task show`. Treat those replies as no history and warn.
pub(crate) fn field_audit_from_reply(
    reply: anyhow::Result<boss_protocol::FrontendEvent>,
) -> Vec<boss_protocol::TaskFieldAuditRow> {
    match reply {
        Ok(boss_protocol::FrontendEvent::TaskFieldAuditList { rows, .. }) => rows,
        Ok(
            boss_protocol::FrontendEvent::WorkError { message } | boss_protocol::FrontendEvent::Error { message, .. },
        ) => {
            eprintln!("warning: task flag history unavailable ({message})");
            Vec::new()
        }
        Ok(_) => {
            eprintln!("warning: task flag history unavailable (unexpected engine reply)");
            Vec::new()
        }
        Err(err) => {
            eprintln!("warning: task flag history unavailable ({err})");
            Vec::new()
        }
    }
}

/// Recorded review findings are additive: an older engine or a failed read
/// must not fail `boss task show`. Treat errors as no dispositions and warn.
pub(crate) fn finding_dispositions_from_reply(
    reply: anyhow::Result<boss_protocol::FindingDispositionReport>,
) -> Vec<boss_protocol::FindingDispositionRow> {
    match reply {
        Ok(report) => report.rows,
        Err(err) => {
            eprintln!("warning: recorded review findings unavailable ({err})");
            Vec::new()
        }
    }
}

/// A task's flag and abandonment history, oldest first: what changed, who the
/// engine attributes it to, the stable reason code and the code path that
/// wrote it, and the operation id that ties together writes made atomically.
pub(crate) fn print_field_audit_section(rows: &[boss_protocol::TaskFieldAuditRow]) {
    let rows: Vec<_> = rows.iter().filter(|row| row.property != "merge_intent").collect();
    if rows.is_empty() {
        return;
    }
    println!();
    println!("Flag, abandonment and reconciliation history ({}):", rows.len());
    for row in rows {
        let old = row.old_value.as_deref().unwrap_or("-");
        let new = row.new_value.as_deref().unwrap_or("-");
        let lower_bound = if row.age_is_lower_bound { " (or earlier)" } else { "" };
        let subject = row
            .execution_id
            .as_deref()
            .map_or_else(|| row.property.clone(), |id| format!("{} {id}", row.property));
        println!(
            "  {subject} {old} -> {new} by {} at {}{lower_bound} via {}",
            row.actor, row.changed_at, row.basis
        );
        if let Some(code) = &row.reason_code {
            println!("    reason: {code}");
        }
        if let Some(detail) = &row.detail {
            println!("    detail: {detail}");
        }
        if let Some(operation) = &row.operation_id {
            println!("    operation: {operation}");
        }
        if row.failure_stamp.is_some() || row.failure_error.is_some() {
            println!(
                "    failure: {} at {}",
                row.failure_error.as_deref().unwrap_or("-"),
                row.failure_stamp.as_deref().unwrap_or("-")
            );
        }
        if row.execution_ever_ran.is_some() || row.item_ever_ran.is_some() {
            println!(
                "    ever ran: execution={} item={}",
                ran_label(row.execution_ever_ran),
                ran_label(row.item_ever_ran)
            );
        }
    }
}

fn ran_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// Serialise `item` and splice the runtime's `current_execution_id`
/// / `current_run_id` onto the resulting JSON object so a downstream
/// `jq .current_execution_id` resolves to the engine's view of
/// the dispatched execution. Both fields land as `null` when no
/// execution / run exists yet — the coordinator wants the keys
/// present so it can distinguish "engine returned null" from "this
/// client predates the field." Cloning into a `serde_json::Value`
/// keeps the wire shape of [`Task`] unchanged everywhere else.
pub(crate) fn task_json_with_runtime(item: &Task, runtime: &TaskRuntime) -> Result<serde_json::Value, CliError> {
    let mut value = serde_json::to_value(item).map_err(CliError::internal)?;
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "current_execution_id".to_owned(),
            runtime
                .execution_id
                .clone()
                .map_or(serde_json::Value::Null, serde_json::Value::String),
        );
        map.insert(
            "current_run_id".to_owned(),
            runtime
                .current_run_id
                .clone()
                .map_or(serde_json::Value::Null, serde_json::Value::String),
        );
    }
    Ok(value)
}

pub(crate) fn print_runtime_section(runtime: &TaskRuntime) {
    if runtime.execution_id.is_none() && runtime.current_run_id.is_none() {
        return;
    }
    println!();
    println!("Runtime:");
    println!(
        "  current_execution_id: {}",
        runtime.execution_id.as_deref().unwrap_or("-")
    );
    println!(
        "  current_run_id:       {}",
        runtime.current_run_id.as_deref().unwrap_or("-")
    );
    if let Some(status) = &runtime.execution_status {
        println!("  execution_status:     {status}");
    }
    if let Some(status) = &runtime.run_status {
        println!("  run_status:           {status}");
    }
}

/// Check whether a work item resolved from a short id matches the verb
/// context. When `chore_only` is true and the item is a non-chore task,
/// return a user-friendly error naming the right verb.
pub(crate) fn check_task_kind_for_verb(item: &WorkItem, short_id: i64, chore_only: bool) -> Result<(), CliError> {
    if !chore_only {
        return Ok(());
    }
    match item {
        WorkItem::Task(t) => Err(CliError::application(format!(
            "T{short_id} is a {} (kind={}), not a chore — use `boss task show {short_id}`",
            t.kind, t.kind
        ))),
        WorkItem::Project(_) => Err(CliError::application(format!(
            "P{short_id} is a project, not a chore — use `boss project show {short_id}`"
        ))),
        WorkItem::Chore(_) | WorkItem::Product(_) => Ok(()),
    }
}

/// Shared handler for `boss task update` and `boss chore update`.
pub(crate) async fn run_update_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskUpdateArgs,
) -> Result<(), CliError> {
    let effort_level = if args.unset_effort {
        Some(String::new())
    } else {
        args.effort.map(|e| e.as_str().to_owned())
    };
    let model_override = if args.unset_model {
        Some(String::new())
    } else {
        args.model
    };
    let reasoning = if args.unset_reasoning {
        Some(String::new())
    } else {
        args.reasoning.map(|r| r.as_str().to_owned())
    };
    let driver = if args.unset_driver {
        Some(String::new())
    } else {
        args.driver.clone()
    };
    validate_driver_model_pair(
        args.driver.as_deref().filter(|_| !args.unset_driver),
        model_override.as_deref().filter(|s| !s.is_empty()),
    )?;
    let tags = if args.clear_tags {
        Some(Vec::new())
    } else {
        args.tags.map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
    };
    let add_tags = if args.add_tags.is_empty() {
        None
    } else {
        Some(args.add_tags)
    };
    let remove_tags = if args.remove_tags.is_empty() {
        None
    } else {
        Some(args.remove_tags)
    };
    let patch = WorkItemPatch {
        name: args.name,
        description: args.description,
        force_shrink: args.force_shrink,
        status: args.status.map(|status| status.as_str().to_owned()),
        priority: args.priority.map(|priority| priority.as_str().to_owned()),
        ordinal: args.ordinal,
        pr_url: args.pr_url,
        // Preserve the empty-string "clear" wire form: `--repo ""`
        // means the engine should clear the override (inherit from
        // the product). Don't `normalize_non_empty` here.
        repo_remote_url: args.repo_remote_url,
        target_repo_remote_url: args.target_repo,
        effort_level,
        model_override,
        reasoning,
        driver,
        autostart: args.autostart,
        // `--deferred false` approves a future-scope item; `--deferred true`
        // re-parks it. `None` (flag omitted) leaves the classification
        // unchanged.
        deferred: args.deferred,
        human_driven: args.human_driven,
        design_reasoning_effort_xhigh: args.design_reasoning_effort_xhigh,
        // Preserve the empty-string "clear" wire form: `--blocked-reason ""`
        // maps to NULL in the engine (clears the field).
        blocked_reason: args.blocked_reason,
        // Preserve the empty-string "clear" wire form: `--blocked-detail ""`
        // maps to NULL in the engine (clears the field). The engine rejects
        // a non-empty detail with no accompanying blocked_reason.
        blocked_detail: args.blocked_detail,
        archived_reason: args.archived_reason,
        // Preserve empty-string "clear" for effort provenance, same contract.
        effort_matched_rule: args.effort_matched_rule,
        effort_reasons: args.effort_reasons,
        tags,
        add_tags,
        remove_tags,
        ..WorkItemPatch::default()
    };
    // Resolve the product from --product or --project (typed project id infers its product).
    let product_hint = match (args.product, args.project) {
        (Some(prod), _) => Some(prod),
        (None, Some(proj)) => product_id_from_typed_selector(client, &proj).await?,
        (None, None) => None,
    };
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, product_hint).await?;
    // `--set-project`/`--unset-project` need the item's own product to
    // resolve a bare short id, which is only known once `resolved_id` is
    // in hand — unlike every other patch field, this one can't be built
    // up front alongside `patch` above.
    let mut patch = patch;
    patch.project_id = if args.unset_project {
        Some(String::new())
    } else if let Some(selector) = args.set_project {
        let item_product_id = get_work_item(client, &resolved_id).await?.product_id().to_owned();
        Some(resolve_selector_to_primary_id(client, ctx, &selector, Some(item_product_id)).await?)
    } else {
        None
    };
    ensure_patch_present(
        &patch,
        "provide at least one field to update, such as --status, --priority, --pr-url, --repo, --target-repo, --effort, --effort-matched-rule, --effort-reasons, --reasoning, --model, --driver, --autostart, --deferred, --human-driven, --design-reasoning-effort-xhigh, --blocked-reason, --blocked-detail, --archived-reason, --tags, --add-tag, --remove-tag, --clear-tags, --set-project, or --unset-project",
    )?;
    let (item, label) = expect_leaf_work_item(update_work_item(client, &resolved_id, patch).await?)?;
    let item = with_display_status(item);
    print_entity(ctx, &serde_json::json!({ label: item }), || {
        print_task_details(&format!("Updated {label}"), &item, None, false);
    })
}

/// Close a human-driven work item with a required outcome summary.
///
/// Engine enforces: row must be `human_driven`, summary must be non-empty,
/// and the status flips to `done` with `completion_summary` stored.
pub(crate) async fn run_complete_human_driven(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskCompleteArgs,
) -> Result<(), CliError> {
    let summary = args.summary.trim();
    if summary.is_empty() {
        return Err(CliError::usage(
            "--summary is required and must be non-empty: the human judgement \
             that closes a human-driven work item cannot be blank",
        ));
    }
    let product_hint = match (args.product, args.project) {
        (Some(prod), _) => Some(prod),
        (None, Some(proj)) => product_id_from_typed_selector(client, &proj).await?,
        (None, None) => None,
    };
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, product_hint).await?;
    // Refuse early with a clear message when the row is not human-driven,
    // so operators don't discover the engine error after the fact.
    let current = get_work_item(client, &resolved_id).await?;
    let (current_task, _) = expect_leaf_work_item(current)?;
    if !current_task.human_driven {
        return Err(CliError::usage(format!(
            "{resolved_id} is not human-driven; `boss task complete` is only for rows \
             filed with `--human-driven` (or marked via `boss task update --human-driven true`). \
             For ordinary agent work, use `boss task move --to done` after the PR merges."
        )));
    }
    let patch = WorkItemPatch {
        status: Some("done".to_owned()),
        completion_summary: Some(summary.to_owned()),
        // Ensure the flag stays set if a race cleared it; complete is
        // meaningless without it and the engine also checks the row flag.
        human_driven: Some(true),
        ..WorkItemPatch::default()
    };
    let (item, label) = expect_leaf_work_item(update_work_item(client, &resolved_id, patch).await?)?;
    let item = with_display_status(item);
    print_entity(ctx, &serde_json::json!({ label: item }), || {
        print_task_details(&format!("Completed human-driven {label}"), &item, None, false);
    })
}

/// Shared handler for `boss task move` and `boss chore move`.
pub(crate) async fn run_move_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskMoveArgs,
) -> Result<(), CliError> {
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, None).await?;
    let patch = WorkItemPatch {
        status: Some(args.target.as_status().to_owned()),
        archived_reason: args.archived_reason,
        ..WorkItemPatch::default()
    };
    let (item, label) = expect_leaf_work_item(update_work_item(client, &resolved_id, patch).await?)?;
    let item = with_display_status(item);
    print_entity(ctx, &serde_json::json!({ label: item }), || {
        print_task_details(&format!("Moved {label}"), &item, None, false);
    })
}

/// Shared handler for `boss task delete` and `boss chore delete`. The
/// engine doesn't need the kind to delete; we read it back from the
/// pre-delete fetch only so the human-mode message names the right
/// noun.
pub(crate) async fn run_delete_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskDeleteArgs,
) -> Result<(), CliError> {
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, None).await?;
    let label = match get_work_item(client, &resolved_id).await {
        Ok(item) => expect_leaf_work_item(item).map(|(_, l)| l).unwrap_or("item"),
        Err(_) => "item",
    };
    delete_work_item(client, &resolved_id).await?;
    print_entity(ctx, &serde_json::json!({ "id": resolved_id, "deleted": true }), || {
        if !ctx.quiet {
            println!("Deleted {label} {resolved_id}");
        }
    })
}

pub(crate) async fn run_restore_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskRestoreArgs,
) -> Result<(), CliError> {
    // Restore goes directly to the engine's including-deleted resolver:
    // normal work-item lookup hides tombstones. Qualify environment scope
    // before that lookup, preserving canonical and explicit slug/<n> selectors.
    let item = work_item_with_display_status(restore_work_item(client, args.id.trim()).await?);
    let (label, friendly) = match &item {
        WorkItem::Task(t) => ("Task", boss_protocol::short_id_label(t.short_id)),
        WorkItem::Chore(t) => ("Chore", boss_protocol::short_id_label(t.short_id)),
        _ => ("Item", None),
    };
    let friendly = friendly.unwrap_or_else(|| item.primary_id().to_owned());
    print_entity(ctx, &serde_json::json!({ "item": item }), || {
        if !ctx.quiet {
            println!("Restored {label} {friendly}");
        }
    })
}

/// Read `--until`: an RFC 3339 instant, or a date and time on this host's
/// clock. Returns the instant as RFC 3339 UTC and refuses past times.
pub(crate) fn parse_wake_time(value: &str, now: i64) -> Result<String, CliError> {
    let at = boss_engine_utils::iso8601::parse_iso8601_lenient(value.trim())
        .or_else(|| boss_engine_utils::format_local::parse_local_datetime(value))
        .ok_or_else(|| {
            CliError::usage(format!(
                "`{value}` is not a date and time: use RFC 3339 or a local `YYYY-MM-DD HH:MM`"
            ))
        })?;
    if at <= now {
        return Err(CliError::usage(format!(
            "cannot park until {}: that time has passed",
            boss_engine_utils::format_local::format_local_epoch(at)
        )));
    }
    boss_engine_utils::iso8601::try_format_epoch_iso8601(at)
        .ok_or_else(|| CliError::usage(format!("`{value}` is out of range")))
}

pub(crate) async fn run_park_leaf(
    client: &mut BossClient,
    ctx: &RunContext,
    args: TaskParkArgs,
    parked: bool,
) -> Result<(), CliError> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wake = match &args.until {
        Some(until) => Some(ParkWake::At(parse_wake_time(until, now)?)),
        None => args.clear_until.then_some(ParkWake::Clear),
    };
    let verb = match (parked, &wake) {
        (false, _) => "Unparked",
        (true, Some(ParkWake::Clear)) => "Removed the wake time from",
        (true, _) => "Parked",
    };
    let resolved_id = resolve_selector_to_primary_id(client, ctx, &args.id, args.product).await?;
    let item = park_work_item(client, &resolved_id, parked, args.reason, wake).await?;
    let (task, label) = expect_leaf_work_item(item)?;
    let task = with_display_status(task);
    print_entity(ctx, &serde_json::json!({ "item": task }), || {
        print_task_details(&format!("{verb} {}", label_titlecase(label)), &task, None, false);
    })
}

pub(crate) async fn run_park_project(
    client: &mut BossClient,
    ctx: &RunContext,
    product: Option<String>,
    selector: String,
    parked: bool,
    reason: Option<String>,
) -> Result<(), CliError> {
    let product = resolve_product_inferable(client, product, Some(&selector), ctx).await?;
    let project = resolve_project(client, &product.id, Some(selector), ctx).await?;
    let item = park_work_item(client, &project.id, parked, reason, None).await?;
    let project = expect_project(item)?;
    let verb = if parked { "Parked" } else { "Unparked" };
    print_entity(ctx, &serde_json::json!({ "project": project }), || {
        print_project_details(&format!("{verb} project"), &project, None, false);
    })
}

/// Repo for a new chore/task. `--target-repo` is the coordinator routing
/// destination and skips the ordinary per-task `--repo` override check so a
/// single-repository product can still name another product's repository.
async fn create_time_repo(
    client: &mut BossClient,
    product: &Product,
    repo_override: Option<&str>,
    target_repo: Option<&str>,
    prompt_text: &str,
    interactive: bool,
) -> Result<Option<String>, CliError> {
    if let Some(target) = target_repo.map(str::trim).filter(|repo| !repo.is_empty()) {
        return Ok(Some(target.to_owned()));
    }
    repo_resolution::resolve_repo_at_create_time(client, product, repo_override, prompt_text, interactive).await
}

/// "task" -> "Task". The label set comes from
/// [`expect_leaf_work_item`], so `&'static str` in / out is enough.
pub(crate) fn label_titlecase(label: &str) -> &'static str {
    match label {
        "task" => "Task",
        "chore" => "Chore",
        _ => "Item",
    }
}

pub(crate) async fn run_github_command(command: GithubCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        GithubCommand::Auth { command } => run_github_auth_command(command, ctx).await,
    }
}

pub(crate) async fn run_github_auth_command(command: GithubAuthCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        GithubAuthCommand::Login => run_github_auth_login(ctx).await,
        GithubAuthCommand::Status => run_github_auth_status(ctx).await,
        GithubAuthCommand::Logout => run_github_auth_logout(ctx).await,
    }
}

pub(crate) async fn run_github_auth_login(ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;

    let response = client
        .send_request(&FrontendRequest::GitHubAuthStart)
        .await
        .map_err(CliError::internal)?;

    let mut state = match response {
        FrontendEvent::GitHubAuthState { state } => state,
        other => {
            return Err(CliError::internal(anyhow::anyhow!(
                "unexpected response to GitHubAuthStart: {other:?}"
            )));
        }
    };

    let mut code_shown = false;

    loop {
        let poll_secs: u64 = match &state {
            GitHubAuthStateDto::Authorized {
                login,
                granted_scopes,
                org_state,
            } => {
                let json = serde_json::json!({
                    "status": "authorized",
                    "login": login,
                    "granted_scopes": granted_scopes,
                    "org_state": org_state,
                });
                let (login, granted_scopes, org_state) = (login.clone(), granted_scopes.clone(), org_state.clone());
                return print_entity(ctx, &json, move || {
                    println!("Authorized as @{login}");
                    println!("Scopes: {}", granted_scopes.join(", "));
                    print_org_state_human(&org_state);
                });
            }
            GitHubAuthStateDto::Expired => {
                return Err(CliError::application(
                    "Device code expired. Run `boss github auth login` again to start over.",
                ));
            }
            GitHubAuthStateDto::Denied => {
                return Err(CliError::application(
                    "Authorization denied. Run `boss github auth login` again to start over.",
                ));
            }
            GitHubAuthStateDto::Error { message } => {
                return Err(CliError::application(format!("Auth error: {message}")));
            }
            GitHubAuthStateDto::PendingUserAuth {
                user_code,
                verification_uri,
                verification_uri_complete,
                interval_seconds,
                ..
            } => {
                if !code_shown && matches!(ctx.output_mode, OutputMode::Human) {
                    println!("Open this URL in a browser to authorize Boss:");
                    if let Some(complete) = verification_uri_complete {
                        println!("  {complete}");
                        println!("Or visit {} and enter code: {user_code}", verification_uri);
                    } else {
                        println!("  {verification_uri}");
                        println!("Enter code: {user_code}");
                    }
                    println!("Waiting for authorization...");
                }
                code_shown = true;
                *interval_seconds as u64
            }
            GitHubAuthStateDto::RequestingCode | GitHubAuthStateDto::Disconnected => 2,
        };

        tokio::time::sleep(std::time::Duration::from_secs(poll_secs)).await;

        let rpc::replies::GitHubAuthState { state: next_state } = client
            .call(rpc::GitHubAuthStatus)
            .await
            .map_err(|err| CliError::rpc("github auth status", err))?;
        state = next_state;
    }
}

pub(crate) async fn run_github_auth_status(ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let rpc::replies::GitHubAuthState { state } = client
        .call(rpc::GitHubAuthStatus)
        .await
        .map_err(|err| CliError::rpc("github auth status", err))?;
    let json = serde_json::to_value(&state).unwrap_or(serde_json::Value::Null);
    print_entity(ctx, &json, || print_auth_state_human(&state))
}

pub(crate) async fn run_github_auth_logout(ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::GitHubAuthDisconnect)
        .await
        .map_err(CliError::internal)?;
    match response {
        FrontendEvent::GitHubAuthState { .. } => {
            print_entity(ctx, &serde_json::json!({ "status": "disconnected" }), || {
                if !ctx.quiet {
                    println!(
                        "Disconnected. Token removed from keychain. Issue sync will fall back \
                         to ambient `gh auth` credentials."
                    );
                }
            })
        }
        other => Err(CliError::internal(anyhow::anyhow!(
            "unexpected response to GitHubAuthDisconnect: {other:?}"
        ))),
    }
}

pub(crate) fn print_auth_state_human(state: &GitHubAuthStateDto) {
    match state {
        GitHubAuthStateDto::Disconnected => {
            println!("Not connected. Run `boss github auth login` to authenticate.");
        }
        GitHubAuthStateDto::RequestingCode => {
            println!("Requesting device code from GitHub...");
        }
        GitHubAuthStateDto::PendingUserAuth {
            user_code,
            verification_uri,
            verification_uri_complete,
            ..
        } => {
            println!("Pending authorization. Open this URL in a browser:");
            if let Some(complete) = verification_uri_complete {
                println!("  {complete}");
                println!("Or visit {} and enter code: {user_code}", verification_uri);
            } else {
                println!("  {verification_uri}");
                println!("Enter code: {user_code}");
            }
        }
        GitHubAuthStateDto::Authorized {
            login,
            granted_scopes,
            org_state,
        } => {
            println!("Authorized as @{login}");
            println!("Scopes: {}", granted_scopes.join(", "));
            print_org_state_human(org_state);
        }
        GitHubAuthStateDto::Expired => {
            println!("Device code expired. Run `boss github auth login` to start over.");
        }
        GitHubAuthStateDto::Denied => {
            println!("Authorization denied. Run `boss github auth login` to start over.");
        }
        GitHubAuthStateDto::Error { message } => {
            println!("Auth error: {message}");
        }
    }
}

pub(crate) fn print_org_state_human(org_state: &OrgAuthState) {
    match org_state {
        OrgAuthState::Ok => println!("Org access: OK"),
        OrgAuthState::NeedsOrgApproval { request_url } => {
            println!("Org access: needs org-owner approval");
            println!("  Approval page: {request_url}");
        }
        OrgAuthState::NeedsSso { sso_url } => {
            println!("Org access: needs SAML SSO authorization");
            println!("  Authorize: {sso_url}");
        }
        OrgAuthState::Unknown => println!("Org access: unknown (probe failed)"),
    }
}

async fn request_critical(
    client: &mut BossClient,
    ctx: &RunContext,
    ids: Vec<String>,
    ask: String,
) -> Result<(), CliError> {
    let id = rpc_call!(
        client,
        FrontendRequest::RequestCriticalPriority { ids, ask },
        "critical priority request",
        FrontendEvent::CriticalPriorityRequested { id } => id,
    )?;
    print_entity(
        ctx,
        &serde_json::json!({"id": id, "status": "pending_confirmation", "expires_in_seconds": 300}),
        || {
            println!("Pending app confirmation: {id} (expires in five minutes)");
        },
    )
}

/// For a per-item question, parse `--choice` into either a per-item choice map (`{"C1":"..."}` or
/// `C1=<option>;C2=<option>`) or a single multiple-choice string.
fn parse_choice_answer(value: String) -> boss_protocol::OperatorAnswer {
    let trimmed = value.trim();
    if trimmed.starts_with('{')
        && let Ok(choices) = serde_json::from_str::<std::collections::BTreeMap<String, String>>(trimmed)
        && !choices.is_empty()
    {
        return boss_protocol::OperatorAnswer::PerItemChoice { choices };
    }
    if trimmed.contains('=') {
        let mut choices = std::collections::BTreeMap::new();
        let mut all_valid = true;
        for segment in trimmed.split(';') {
            let segment = segment.trim();
            if segment.is_empty() {
                all_valid = false;
                break;
            }
            let Some((key, choice)) = segment.split_once('=') else {
                all_valid = false;
                break;
            };
            let key = key.trim();
            let choice = choice.trim();
            if key.is_empty() || key.chars().any(char::is_whitespace) || choice.is_empty() {
                all_valid = false;
                break;
            }
            choices.insert(key.to_owned(), choice.to_owned());
        }
        if all_valid && !choices.is_empty() {
            return boss_protocol::OperatorAnswer::PerItemChoice { choices };
        }
    }
    boss_protocol::OperatorAnswer::MultipleChoice { value }
}

/// Select a unique open worker question, then an open candidate Raise, else
/// the latest question by `(asked_at, id)`. Multiple open worker questions
/// defer to the engine's ambiguity error. A question id selects that exact card.
fn select_target_question<'a>(
    selector: &str,
    questions: &'a [boss_protocol::OperatorQuestionRecord],
) -> Option<&'a boss_protocol::OperatorQuestionRecord> {
    let matching: Vec<&boss_protocol::OperatorQuestionRecord> = if selector.starts_with("oq_") {
        questions
            .iter()
            .filter(|record| record.question.id == selector)
            .collect()
    } else {
        let exact: Vec<_> = questions
            .iter()
            .filter(|record| record.work_item_id == selector)
            .collect();
        let mut scoped: Vec<_> = if exact.is_empty() {
            questions.iter().collect()
        } else {
            exact
        };
        if scoped
            .iter()
            .any(|r| r.status == boss_protocol::OperatorQuestionStatus::Open && !r.question.execution_id.is_empty())
        {
            scoped.retain(|r| {
                r.status != boss_protocol::OperatorQuestionStatus::Open || !r.question.execution_id.is_empty()
            });
        }
        let open_count = scoped
            .iter()
            .filter(|record| record.status == boss_protocol::OperatorQuestionStatus::Open)
            .count();
        if open_count > 1 {
            return None;
        }
        scoped
    };
    matching.into_iter().max_by(|a, b| {
        let a_open = a.status == boss_protocol::OperatorQuestionStatus::Open;
        let b_open = b.status == boss_protocol::OperatorQuestionStatus::Open;
        // Rank a non-empty execution_id as a worker card. Candidate Raises and
        // gatekeeper RaiseCard inserts both store a NULL execution_id, so they
        // rank as non-worker even when the RaiseCard is worker-kind. Harmless
        // here: this selector only decides per-item `--choice` parsing, and
        // those execution-less cards cannot be PerItemChoice.
        let a_worker = !a.question.execution_id.is_empty();
        let b_worker = !b.question.execution_id.is_empty();
        (a_open, a_worker, a.question.asked_at.as_str(), a.question.id.as_str()).cmp(&(
            b_open,
            b_worker,
            b.question.asked_at.as_str(),
            b.question.id.as_str(),
        ))
    })
}

/// Build the `AnswerOperatorQuestion` wire request using the resolved question
/// list so `--choice` is parsed as a per-item map only when the target question
/// is a `PerItemChoice` (whether open or already answered for idempotent retry).
pub(crate) fn answer_for_questions(
    args: TaskAnswerArgs,
    questions: &[boss_protocol::OperatorQuestionRecord],
    no_autostart: bool,
) -> FrontendRequest {
    let per_item = select_target_question(&args.id, questions).is_some_and(|record| {
        matches!(
            record.question.answer_type,
            boss_protocol::OperatorAnswerType::PerItemChoice { .. }
        )
    });
    let mut request = answer_request(args, no_autostart);
    if per_item
        && let FrontendRequest::AnswerOperatorQuestion { answer, .. } = &mut request
        && let boss_protocol::OperatorAnswer::MultipleChoice { value } = answer
    {
        *answer = parse_choice_answer(value.clone());
    }
    request
}

/// The wire request for `boss task answer`. `--no-autostart` records the answer
/// but asks the engine not to request an explicit start for the task.
pub(crate) fn answer_request(args: TaskAnswerArgs, no_autostart: bool) -> FrontendRequest {
    FrontendRequest::AnswerOperatorQuestion {
        id: args.id,
        answer: match args.choice {
            Some(value) => boss_protocol::OperatorAnswer::MultipleChoice { value },
            None => boss_protocol::OperatorAnswer::YesNo { value: args.yes },
        },
        suppress_start: no_autostart,
    }
}

/// Map the engine's reply to `boss task answer`: the updated item on success,
/// a typed error (and so a non-zero exit) otherwise.
pub(crate) fn answer_outcome(response: FrontendEvent) -> Result<boss_protocol::WorkItem, CliError> {
    match response {
        FrontendEvent::WorkItemUpdated { item } => Ok(item),
        FrontendEvent::OperatorQuestionError {
            error: error @ boss_protocol::OperatorQuestionError::ValidationFailed { .. },
        } => Err(CliError::usage(error.to_string())),
        FrontendEvent::OperatorQuestionError { error } => Err(CliError::application(error.to_string())),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("task answer", &other)),
    }
}

#[cfg(test)]
mod field_audit_show_tests {
    use super::*;
    use boss_protocol::FrontendEvent;

    #[test]
    fn a_history_reply_is_kept() {
        let rows = vec![boss_protocol::TaskFieldAuditRow {
            property: "deferred".into(),
            old_value: None,
            new_value: Some("0".into()),
            actor: "human".into(),
            basis: "insert_task_in_tx_as_actor".into(),
            changed_at: "1".into(),
            age_is_lower_bound: false,
            reason_code: Some("insert_task_in_tx_as_actor".into()),
            detail: None,
            operation_id: Some("auditop_1".into()),
            execution_id: None,
            failure_stamp: None,
            failure_error: None,
            execution_ever_ran: None,
            item_ever_ran: Some(false),
        }];
        let got = field_audit_from_reply(Ok(FrontendEvent::TaskFieldAuditList {
            work_item_id: "task_1".into(),
            rows: rows.clone(),
        }));
        assert_eq!(got, rows);
    }

    #[test]
    fn an_unknown_verb_or_failed_read_is_absent_history() {
        assert!(
            field_audit_from_reply(Ok(FrontendEvent::WorkError {
                message: "unknown request type".into()
            }))
            .is_empty()
        );
        assert!(field_audit_from_reply(Err(anyhow::anyhow!("engine closed"))).is_empty());
        assert!(finding_dispositions_from_reply(Err(anyhow::anyhow!("engine closed"))).is_empty());
    }
}

#[cfg(test)]
mod scope_choice_tests {
    use super::*;
    use boss_protocol::{
        OperatorAnswer, OperatorAnswerType, OperatorChoiceItem, OperatorQuestionRecord, OperatorQuestionStatus,
        OperatorQuestionView,
    };
    use std::collections::BTreeMap;

    fn question_record(
        id: &str,
        work_item_id: &str,
        status: OperatorQuestionStatus,
        asked_at: &str,
        answer_type: OperatorAnswerType,
    ) -> OperatorQuestionRecord {
        OperatorQuestionRecord::builder()
            .question(
                OperatorQuestionView::builder()
                    .id(id)
                    .text("Choose how to handle each finding")
                    .answer_type(answer_type)
                    .explanation("explanation")
                    .asked_at(asked_at)
                    .execution_id("exec_1")
                    .build(),
            )
            .work_item_id(work_item_id)
            .status(status)
            .build()
    }

    fn per_item_type() -> OperatorAnswerType {
        OperatorAnswerType::PerItemChoice {
            items: vec![
                OperatorChoiceItem::plain("C1", "C1 finding"),
                OperatorChoiceItem::plain("C2", "C2 finding"),
            ],
            choices: vec!["In scope".into(), "Out of scope".into()],
            bulk_labels: Vec::new(),
            subject: None,
        }
    }

    fn multiple_choice_type() -> OperatorAnswerType {
        OperatorAnswerType::MultipleChoice {
            choices: vec!["mode=fast".into(), "mode=safe".into()],
            options: Vec::new(),
            scope_deferral: None,
        }
    }

    fn choice_args(id: &str, choice: &str) -> TaskAnswerArgs {
        TaskAnswerArgs {
            id: id.into(),
            product: None,
            yes: false,
            no: false,
            choice: Some(choice.into()),
        }
    }

    #[test]
    fn literal_multiple_choice_labels_and_per_item_maps_are_distinct() {
        for value in ["mode=fast", r#"{"mode":"fast"}"#] {
            let FrontendRequest::AnswerOperatorQuestion { answer, .. } =
                answer_request(choice_args("task_example", value), false)
            else {
                panic!("expected answer");
            };
            assert_eq!(answer, OperatorAnswer::MultipleChoice { value: value.into() });
        }
        assert_eq!(
            parse_choice_answer(r#"{"finding":"Separate work"}"#.into()),
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("finding".into(), "Separate work".into())])
            }
        );
    }

    #[test]
    fn answer_for_questions_handles_open_answered_multiple_choice_question_id_and_empty() {
        // 1. Open PerItemChoice with C1=...;C2=...
        let open_per_item = question_record(
            "oq_open",
            "chore_1",
            OperatorQuestionStatus::Open,
            "100",
            per_item_type(),
        );
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } = answer_for_questions(
            choice_args("chore_1", "C1=In scope;C2=Out of scope"),
            std::slice::from_ref(&open_per_item),
            false,
        ) else {
            panic!("expected answer");
        };
        assert_eq!(
            answer,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C1".into(), "In scope".into()), ("C2".into(), "Out of scope".into()),])
            }
        );

        // 2. Answered PerItemChoice being repeated (idempotent retry)
        let answered_per_item = question_record(
            "oq_answered",
            "chore_1",
            OperatorQuestionStatus::Answered,
            "200",
            per_item_type(),
        );
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } = answer_for_questions(
            choice_args("chore_1", "C1=In scope;C2=Out of scope"),
            std::slice::from_ref(&answered_per_item),
            false,
        ) else {
            panic!("expected answer");
        };
        assert_eq!(
            answer,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C1".into(), "In scope".into()), ("C2".into(), "Out of scope".into()),])
            }
        );

        // 3. MultipleChoice question with mode=fast stays literal
        let open_mc = question_record(
            "oq_mc",
            "task_2",
            OperatorQuestionStatus::Open,
            "100",
            multiple_choice_type(),
        );
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } = answer_for_questions(
            choice_args("task_2", "mode=fast"),
            std::slice::from_ref(&open_mc),
            false,
        ) else {
            panic!("expected answer");
        };
        assert_eq!(
            answer,
            OperatorAnswer::MultipleChoice {
                value: "mode=fast".into()
            }
        );

        // 4. Addressing by oq_ question id selects the matching question even alongside another
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } = answer_for_questions(
            choice_args("oq_answered", "C1=In scope;C2=Out of scope"),
            &[open_mc.clone(), answered_per_item],
            false,
        ) else {
            panic!("expected answer");
        };
        assert_eq!(
            answer,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C1".into(), "In scope".into()), ("C2".into(), "Out of scope".into()),])
            }
        );

        // 5. No open/matching question keeps --choice literal
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } =
            answer_for_questions(choice_args("chore_missing", "C1=In scope;C2=Out of scope"), &[], false)
        else {
            panic!("expected answer");
        };
        assert_eq!(
            answer,
            OperatorAnswer::MultipleChoice {
                value: "C1=In scope;C2=Out of scope".into()
            }
        );

        // 6. Scope-disposition PerItemChoice accepts both per-finding maps and bulk convenience labels
        let scope_record = question_record(
            "oq_scope",
            "rev_1",
            OperatorQuestionStatus::Open,
            "300",
            OperatorAnswerType::PerItemChoice {
                items: vec![
                    OperatorChoiceItem::plain("C2", "Full-stack gaps"),
                    OperatorChoiceItem::plain("C3", "Production calibration"),
                ],
                choices: vec!["Accept: leave out of this PR".into(), "Fix in this PR".into()],
                bulk_labels: vec!["Accept all".into(), "Fix all".into()],
                subject: None,
            },
        );
        let FrontendRequest::AnswerOperatorQuestion { answer: mixed, .. } = answer_for_questions(
            choice_args("rev_1", "C2=Fix in this PR;C3=Accept: leave out of this PR"),
            std::slice::from_ref(&scope_record),
            false,
        ) else {
            panic!("expected per-finding answer");
        };
        assert_eq!(
            mixed,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([
                    ("C2".into(), "Fix in this PR".into()),
                    ("C3".into(), "Accept: leave out of this PR".into()),
                ])
            }
        );
        let FrontendRequest::AnswerOperatorQuestion { answer: bulk, .. } = answer_for_questions(
            choice_args("rev_1", "Accept all"),
            std::slice::from_ref(&scope_record),
            false,
        ) else {
            panic!("expected bulk answer");
        };
        assert_eq!(
            bulk,
            OperatorAnswer::MultipleChoice {
                value: "Accept all".into()
            }
        );

        // 7. Answering by work-item id prefers the open worker card over a newer Raise.
        let worker = question_record(
            "oq_worker_card",
            "chore_1",
            OperatorQuestionStatus::Open,
            "100",
            per_item_type(),
        );
        let mut raise = question_record(
            "oq_raise_card",
            "chore_1",
            OperatorQuestionStatus::Open,
            "200",
            OperatorAnswerType::YesNo,
        );
        raise.question.execution_id.clear();
        let FrontendRequest::AnswerOperatorQuestion { answer, .. } = answer_for_questions(
            choice_args("chore_1", "C1=In scope;C2=Out of scope"),
            &[worker, raise],
            false,
        ) else {
            panic!("expected worker card");
        };
        assert_eq!(
            answer,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C1".into(), "In scope".into()), ("C2".into(), "Out of scope".into()),])
            }
        );
    }
}
