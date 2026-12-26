//! engine (trunk / ci / attempts / conflicts) command handlers

use crate::*;

/// Resolve an optional `--work-item` list filter through the shared
/// choke point so a short id never filters the ledger as a literal
/// (confident empty result) and a missing/ambiguous id hard-errors.
async fn resolve_optional_work_item_filter(
    client: &mut BossClient,
    work_item: Option<String>,
    product_id: Option<&str>,
) -> Result<Option<String>, CliError> {
    match work_item {
        Some(sel) if !sel.trim().is_empty() => {
            let id = match product_id {
                Some(product) => crate::selector_scope::resolve_filter_id(client, sel.trim(), product).await?,
                None => get_work_item(client, sel.trim()).await?.primary_id().to_owned(),
            };
            Ok(Some(id))
        }
        _ => Ok(None),
    }
}

/// Opt-in health request. This waits for the accept loop; ordinary status
/// only performs process discovery so a bound but wedged engine is diagnosable.
async fn fetch_post_bind_startup(socket_path: &str) -> Option<boss_protocol::EngineHealthReport> {
    let mut client = BossClient::connect_socket(socket_path).await.ok()?;
    match client.send_request(&FrontendRequest::GetEngineHealth).await {
        Ok(FrontendEvent::EngineHealthResult { report }) => Some(report),
        _ => None,
    }
}

pub(crate) async fn run_engine_command(command: EngineCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        EngineCommand::Status { startup_timing } => {
            let discovered = discover_running_engine(&ctx.discovery).await;
            let running = discovered.is_some();
            let socket_path = discovered
                .as_ref()
                .map(|engine| engine.socket_path.as_str())
                .unwrap_or(&ctx.discovery.socket_path)
                .to_owned();
            let pid_file_path = discovered
                .as_ref()
                .map(|engine| engine.pid_file_path.as_str())
                .unwrap_or(&ctx.discovery.pid_file_path)
                .to_owned();
            let pid = discovered.as_ref().and_then(|engine| engine.pid);
            let health = if running && startup_timing {
                fetch_post_bind_startup(&socket_path).await
            } else {
                None
            };
            let mut json = serde_json::json!({
                "running": running,
                "pid": pid,
                "socket_path": socket_path,
                "pid_file_path": pid_file_path,
            });
            let ledgers = health
                .as_ref()
                .into_iter()
                .flat_map(|report| [report.post_bind_startup.as_ref(), report.background_startup.as_ref()])
                .flatten();
            for ledger in ledgers.clone() {
                json[if ledger.phase == "post_bind" {
                    "post_bind_startup"
                } else {
                    "background_startup"
                }] = serde_json::to_value(ledger).map_err(CliError::internal)?;
            }
            print_entity(ctx, &json, || {
                if running {
                    println!("Boss engine is running.");
                } else {
                    println!("Boss engine is stopped.");
                }
                println!("Socket: {socket_path}");
                println!("PID file: {pid_file_path}");
                if let Some(pid) = pid {
                    println!("PID: {pid}");
                }
                for ledger in ledgers {
                    println!(
                        "{}: {} ms ({} steps)",
                        ledger.phase,
                        ledger.total_ms,
                        ledger.steps.len()
                    );
                    for step in &ledger.steps {
                        println!("  {}: {} ms", step.name, step.step_ms);
                    }
                }
            })
        }
        EngineCommand::Start => {
            ensure_engine_running(&ctx.discovery)
                .await
                .map_err(|err| CliError::engine_unavailable(err.to_string()))?;
            print_entity(
                ctx,
                &serde_json::json!({ "running": true, "socket_path": ctx.discovery.socket_path }),
                || {
                    if !ctx.quiet {
                        println!("Boss engine is running.");
                    }
                },
            )
        }
        EngineCommand::Stop => {
            let outcome = stop_engine(&ctx.discovery)
                .await
                .map_err(|err| CliError::engine_unavailable(err.to_string()))?;
            let stopped = outcome == EngineStopOutcome::Stopped;
            print_entity(
                ctx,
                &serde_json::json!({
                    "running": false,
                    "stopped": stopped,
                    "socket_path": ctx.discovery.socket_path,
                }),
                || {
                    if !ctx.quiet {
                        if stopped {
                            println!("Stopped Boss engine.");
                        } else {
                            println!("Boss engine was already stopped.");
                        }
                    }
                },
            )
        }
        EngineCommand::Conflicts { command } => run_engine_conflicts_command(command, ctx).await,
        EngineCommand::Ci { command } => run_engine_ci_command(command, ctx).await,
        EngineCommand::Attempts { command } => run_engine_attempts_command(command, ctx).await,
        EngineCommand::Trunk { command } => run_engine_trunk_command(command, ctx).await,
    }
}

pub(crate) async fn run_engine_trunk_command(command: EngineTrunkCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        EngineTrunkCommand::SetToken => run_engine_trunk_set_token(ctx).await,
        EngineTrunkCommand::Status => run_engine_trunk_status(ctx).await,
    }
}

/// Reads the Trunk API token from stdin (piped input) or an interactive,
/// non-echoing prompt. Never from argv — see `EngineTrunkCommand::SetToken`.
pub(crate) fn read_trunk_token_from_stdin_or_prompt() -> Result<String, CliError> {
    if io::stdin().is_terminal() {
        rpassword::prompt_password("Trunk API token: ").map_err(CliError::internal)
    } else {
        let mut input = String::new();
        io::stdin()
            .read_to_string(&mut input)
            .map_err(|err| CliError::usage(format!("failed to read Trunk API token from stdin: {err}")))?;
        Ok(input.trim().to_owned())
    }
    .and_then(|token| {
        if token.is_empty() {
            Err(CliError::usage("no Trunk API token provided"))
        } else {
            Ok(token)
        }
    })
}

pub(crate) async fn run_engine_trunk_set_token(ctx: &RunContext) -> Result<(), CliError> {
    let token = read_trunk_token_from_stdin_or_prompt()?;
    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::TrunkSetToken { token })
        .await
        .map_err(CliError::internal)?;
    print_trunk_status_response(ctx, response)
}

pub(crate) async fn run_engine_trunk_status(ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::TrunkStatus)
        .await
        .map_err(CliError::internal)?;
    print_trunk_status_response(ctx, response)
}

pub(crate) fn print_trunk_status_response(ctx: &RunContext, response: FrontendEvent) -> Result<(), CliError> {
    match response {
        FrontendEvent::TrunkStatus {
            configured,
            source,
            queue_check,
            note,
        } => {
            let json = serde_json::json!({
                "configured": configured,
                "source": source,
                "queue_check": queue_check,
                "note": note,
            });
            print_entity(ctx, &json, || {
                if configured {
                    let source = source.as_deref().unwrap_or("unknown");
                    println!("Trunk API token configured ({source}).");
                } else {
                    println!("No Trunk API token configured.");
                }
                if let Some(check) = &queue_check {
                    println!("Queue smoke check: {}", if check.ok { "ok" } else { "failed" });
                    println!("  {}", check.detail);
                }
                if let Some(note) = &note {
                    println!("{note}");
                }
            })
        }
        other => Err(CliError::internal(anyhow::anyhow!(
            "unexpected response to Trunk request: {other:?}"
        ))),
    }
}

pub(crate) async fn run_engine_ci_command(command: EngineCiCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        EngineCiCommand::Classify(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::ClassifyCiRemediation {
                    queue_ci_evidence: crate::propose::read_queue_ci_evidence(args.queue_ci_evidence_file.clone())?,
                    attempt_id: args.attempt_id.clone(),
                    triage_class: args.class.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationClassified { attempt } => print_entity(
                    ctx,
                    &serde_json::to_value(&attempt).unwrap_or(serde_json::Value::Null),
                    || {
                        if !ctx.quiet {
                            println!(
                                "ci_remediation {} triage_class set to {}.",
                                attempt.id,
                                attempt.triage_class.as_deref().unwrap_or("<unset>"),
                            );
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci classify", &other)),
            }
        }
        EngineCiCommand::MarkFailed(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::MarkCiRemediationFailed {
                    queue_ci_evidence: crate::propose::read_queue_ci_evidence(args.queue_ci_evidence_file.clone())?,
                    attempt_id: args.attempt_id.clone(),
                    reason: args.reason.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationMarkedFailed { attempt } => print_entity(
                    ctx,
                    &serde_json::to_value(&attempt).unwrap_or(serde_json::Value::Null),
                    || {
                        if !ctx.quiet {
                            println!(
                                "ci_remediation {} marked failed (reason: {}).",
                                attempt.id,
                                attempt.failure_reason.as_deref().unwrap_or("<unset>"),
                            );
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                // A spoke-hosted worker's outcome is queued for the hub, not applied yet.
                FrontendEvent::WorkerGatewayResult { status, value } => {
                    crate::propose::print_gateway_result(ctx, &status, &value)
                }
                FrontendEvent::ProposalRejected { error } => Err(CliError::application(error.message)),
                other => Err(unexpected_event("ci mark-failed", &other)),
            }
        }
        EngineCiCommand::MarkRetriggered(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::MarkCiRemediationRetriggered {
                    attempt_id: args.attempt_id.clone(),
                    new_id: args.new_id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationRetriggered { attempt, new_id } => print_entity(
                    ctx,
                    &serde_json::json!({ "attempt": attempt, "new_id": new_id }),
                    || {
                        if !ctx.quiet {
                            println!("ci_remediation {} retrigger recorded (new id: {}).", attempt.id, new_id,);
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci mark-retriggered", &other)),
            }
        }
        EngineCiCommand::MarkSucceededViaRebase(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::MarkCiRemediationSucceededViaRebase {
                    attempt_id: args.attempt_id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationSucceededViaRebase {
                    attempt,
                    budget_refunded,
                } => print_entity(
                    ctx,
                    &serde_json::json!({
                        "attempt": attempt,
                        "budget_refunded": budget_refunded,
                    }),
                    || {
                        if !ctx.quiet {
                            let refund = if budget_refunded {
                                "budget refunded"
                            } else {
                                "no budget change"
                            };
                            let sha = attempt.head_sha_after.as_deref().unwrap_or("<unknown>");
                            println!(
                                "ci_remediation {} verified green on {} — marked succeeded_via_rebase ({}).",
                                attempt.id, sha, refund,
                            );
                        }
                    },
                ),
                // A rejection is a real pass/fail receipt: the engine
                // re-probed live CI and did not find the current head
                // green, so the claim was NOT honored. Exit non-zero with
                // the live status so the worker knows to keep working
                // rather than believing a false success.
                FrontendEvent::CiRemediationSucceededViaRebaseRejected { status, live_sha, .. } => {
                    let sha = live_sha.as_deref().unwrap_or("current head");
                    Err(CliError::application(format!("CI not green on {sha}: {status}")))
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci mark-succeeded-via-rebase", &other)),
            }
        }
        EngineCiCommand::MarkNoop(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::MarkCiRemediationNoop {
                    attempt_id: args.attempt_id.clone(),
                    observed_sha: args.observed_sha.clone(),
                    reason: args.reason.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationNoopValidated {
                    attempt,
                    validated_sha,
                    observed_sha,
                } => print_entity(
                    ctx,
                    &serde_json::json!({
                        "attempt": attempt,
                        "validated_sha": validated_sha,
                        "observed_sha": observed_sha,
                    }),
                    || {
                        if !ctx.quiet {
                            let sha = validated_sha.as_deref().unwrap_or("<unknown>");
                            println!(
                                "ci_remediation {} validated green on {} — attempt retired, parent unblocked.",
                                attempt.id, sha,
                            );
                            if let (Some(obs), Some(live)) = (observed_sha.as_deref(), validated_sha.as_deref())
                                && obs != live
                            {
                                println!(
                                    "(head advanced since you observed {obs}; re-validated against current head {live}.)"
                                );
                            }
                        }
                    },
                ),
                // A rejection is a real pass/fail receipt: the claim was
                // NOT honored, so exit non-zero with the live status so
                // the worker knows it must keep working.
                FrontendEvent::CiRemediationNoopRejected { status, live_sha, .. } => {
                    let sha = live_sha.as_deref().unwrap_or("current head");
                    Err(CliError::application(format!("CI not green on {sha}: {status}")))
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci mark-noop", &other)),
            }
        }
        EngineCiCommand::List(args) => {
            let mut client = connect_for_work(ctx).await?;
            let product_id = match args.product.clone() {
                Some(selector) => Some(resolve_product(&mut client, Some(selector), ctx).await?.id),
                None => None,
            };
            // Mirror conflicts: `--limit 0` → no cap, default 50.
            let limit = match args.limit {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(50),
            };
            let work_item_id =
                resolve_optional_work_item_filter(&mut client, args.work_item, product_id.as_deref()).await?;
            let response = client
                .send_request(&FrontendRequest::ListCiRemediations {
                    product_id,
                    status: args.status.clone(),
                    work_item_id,
                    limit,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationsList { attempts } => {
                    print_entity(ctx, &serde_json::json!({ "attempts": attempts }), || {
                        print_ci_remediations_table(&attempts)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci list", &other)),
            }
        }
        EngineCiCommand::Show(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::GetCiRemediation {
                    attempt_id: args.attempt_id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediation { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        print_ci_remediation_detail(&attempt)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci show", &other)),
            }
        }
        EngineCiCommand::Retry(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::RetryCiRemediation {
                    selector: args.selector.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationRetryDone {
                    work_item_id,
                    budget,
                    was_exhausted,
                } => print_entity(
                    ctx,
                    &serde_json::json!({
                        "work_item_id": work_item_id,
                        "budget": budget,
                        "was_exhausted": was_exhausted,
                    }),
                    || {
                        if !ctx.quiet {
                            print_ci_budget_after_retry(&work_item_id, &budget, was_exhausted);
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci retry", &other)),
            }
        }
        EngineCiCommand::Abandon(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::AbandonCiRemediation {
                    attempt_id: args.attempt_id.clone(),
                    reason: args.reason.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::CiRemediationMarkedAbandoned { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        if !ctx.quiet {
                            println!(
                                "ci_remediation {} marked abandoned (reason: {}).",
                                attempt.id,
                                attempt.failure_reason.as_deref().unwrap_or("<unset>"),
                            );
                        }
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("ci abandon", &other)),
            }
        }
        EngineCiCommand::Budget { command } => match command {
            EngineCiBudgetCommand::Show(args) => {
                let mut client = connect_for_work(ctx).await?;
                let response = client
                    .send_request(&FrontendRequest::GetCiBudget {
                        work_item_id: args.work_item_id.clone(),
                    })
                    .await
                    .map_err(CliError::internal)?;
                match response {
                    FrontendEvent::CiBudget { budget } => {
                        print_entity(ctx, &serde_json::json!({ "budget": budget }), || {
                            if !ctx.quiet {
                                print_ci_budget_snapshot(&budget);
                            }
                        })
                    }
                    FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                        Err(CliError::application(message))
                    }
                    other => Err(unexpected_event("ci budget show", &other)),
                }
            }
            EngineCiBudgetCommand::Set(args) => {
                if args.budget.is_none() && !args.clear {
                    return Err(CliError::usage(
                        "specify --budget <n> to set a per-PR override or --clear to remove it",
                    ));
                }
                let mut client = connect_for_work(ctx).await?;
                let response = client
                    .send_request(&FrontendRequest::SetCiBudget {
                        work_item_id: args.work_item_id.clone(),
                        budget: if args.clear { None } else { args.budget },
                    })
                    .await
                    .map_err(CliError::internal)?;
                match response {
                    FrontendEvent::CiBudgetUpdated { budget } => {
                        print_entity(ctx, &serde_json::json!({ "budget": budget }), || {
                            if !ctx.quiet {
                                print_ci_budget_snapshot(&budget);
                            }
                        })
                    }
                    FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                        Err(CliError::application(message))
                    }
                    other => Err(unexpected_event("ci budget set", &other)),
                }
            }
        },
    }
}

pub(crate) async fn run_engine_attempts_command(
    command: EngineAttemptsCommand,
    ctx: &RunContext,
) -> Result<(), CliError> {
    match command {
        EngineAttemptsCommand::List(args) => {
            let mut client = connect_for_work(ctx).await?;
            let product_id = match args.product.clone() {
                Some(selector) => Some(resolve_product(&mut client, Some(selector), ctx).await?.id),
                None => None,
            };
            let limit = match args.limit {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(50),
            };
            let work_item_id =
                resolve_optional_work_item_filter(&mut client, args.work_item, product_id.as_deref()).await?;
            let include_background_work = args.background;
            let response = client
                .send_request(&FrontendRequest::ListEngineAttempts {
                    open_prs_only: false,
                    kinds: args.kind.clone(),
                    product_id,
                    status: args.status.clone(),
                    work_item_id,
                    limit,
                    include_background_work,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::EngineAttemptsList {
                    attempts,
                    background_work,
                } => {
                    // Omit `background_work` unless `--background` opted in.
                    // The engine still returns an empty array when the flag
                    // is off; echoing that as JSON would look like a live
                    // empty snapshot. Human history stays the attempts
                    // table only unless the flag also renders the snapshot.
                    let json_value = if include_background_work {
                        serde_json::json!({
                            "attempts": attempts,
                            "background_work": background_work,
                        })
                    } else {
                        serde_json::json!({
                            "attempts": attempts,
                        })
                    };
                    print_entity(ctx, &json_value, || {
                        if include_background_work {
                            print_background_work(&background_work);
                            println!();
                        }
                        print_engine_attempts_table(&attempts)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("attempts list", &other)),
            }
        }
    }
}

pub(crate) async fn run_engine_conflicts_command(
    command: EngineConflictsCommand,
    ctx: &RunContext,
) -> Result<(), CliError> {
    match command {
        EngineConflictsCommand::List(args) => {
            let mut client = connect_for_work(ctx).await?;
            let product_id = match args.product.clone() {
                Some(selector) => Some(resolve_product(&mut client, Some(selector), ctx).await?.id),
                None => None,
            };
            // CLI-side default cap so human output stays readable; an
            // explicit `--limit 0` is treated as "no cap" so JSON
            // callers can stream everything.
            let limit = match args.limit {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(50),
            };
            let work_item_id =
                resolve_optional_work_item_filter(&mut client, args.work_item, product_id.as_deref()).await?;
            let response = client
                .send_request(&FrontendRequest::ListConflictResolutions {
                    product_id,
                    status: args.status.clone(),
                    work_item_id,
                    limit,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolutionsList { attempts } => {
                    print_entity(ctx, &serde_json::json!({ "attempts": attempts }), || {
                        print_conflict_resolutions_table(&attempts)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts list", &other)),
            }
        }
        EngineConflictsCommand::Show(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::GetConflictResolution {
                    attempt_id: args.attempt_id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolution { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        print_conflict_resolution_detail(&attempt)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts show", &other)),
            }
        }
        EngineConflictsCommand::Retry(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::RetryConflictResolution {
                    attempt_id: args.attempt_id.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolutionRetried { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        if !ctx.quiet && attempt.deferral_end_reason.is_some() {
                            println!(
                                "Deferred conflict {} released; engine will resolve it on its next look at the PR.",
                                attempt.id,
                            );
                        } else if !ctx.quiet {
                            println!(
                                "Conflict resolution {} reset to pending; engine will re-dispatch a worker.",
                                attempt.id,
                            );
                        }
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts retry", &other)),
            }
        }
        EngineConflictsCommand::Abandon(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::AbandonConflictResolution {
                    attempt_id: args.attempt_id.clone(),
                    reason: args.reason.clone(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolutionMarkedAbandoned { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        if !ctx.quiet {
                            println!(
                                "Conflict resolution {} marked abandoned (reason: {}).",
                                attempt.id,
                                attempt.failure_reason.as_deref().unwrap_or("<unset>"),
                            );
                        }
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts abandon", &other)),
            }
        }
        EngineConflictsCommand::MarkFailed(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::MarkConflictResolutionFailed {
                    attempt_id: args.attempt_id.clone(),
                    reason: args.reason.clone(),
                    evidence: args.evidence(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolution { attempt } => print_entity(
                    ctx,
                    &serde_json::to_value(&attempt).unwrap_or(serde_json::Value::Null),
                    || {
                        if !ctx.quiet {
                            println!(
                                "Architectural mismatch recorded for conflict resolution {}. The attempt stays open. \
                                 Do not push. Declare `propose done --outcome blocked`: the engine will then ask the \
                                 repo owner whether to rewrite onto the new base or force a merge.",
                                attempt.id,
                            );
                        }
                    },
                ),
                FrontendEvent::ConflictResolutionMarkedFailed { attempt } => print_entity(
                    ctx,
                    &serde_json::to_value(&attempt).unwrap_or(serde_json::Value::Null),
                    || {
                        if !ctx.quiet {
                            println!(
                                "Conflict resolution {} marked failed (reason: {}).",
                                attempt.id,
                                attempt.failure_reason.as_deref().unwrap_or("<unset>"),
                            );
                        }
                    },
                ),
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                FrontendEvent::WorkerGatewayResult { status, value } => {
                    crate::propose::print_gateway_result(ctx, &status, &value)
                }
                FrontendEvent::ProposalRejected { error } => Err(CliError::application(error.message)),
                other => Err(unexpected_event("conflicts mark-failed", &other)),
            }
        }
        EngineConflictsCommand::RecordProducer(args) => {
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::RecordProducerSideConflict {
                    execution_id: args.execution_id.clone(),
                    head_branch: args.head_branch.clone(),
                    base_branch: args.base_branch.clone(),
                    conflicted_files: args.files.clone(),
                    deterministic_resolvers: Default::default(),
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictResolution { attempt } => {
                    print_entity(ctx, &serde_json::json!({ "attempt": attempt }), || {
                        if !ctx.quiet {
                            println!(
                                "Producer-side conflict recorded ({}) for telemetry — {} file(s), class={}.",
                                attempt.id,
                                args.files.len(),
                                attempt.conflict_class.as_deref().unwrap_or("unknown"),
                            );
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
                other => Err(unexpected_event("conflicts record-producer", &other)),
            }
        }
        EngineConflictsCommand::Rules => {
            let run_id = crate::pr::require_run_id()?;
            let mut client = connect_for_work(ctx).await?;
            let response = client
                .send_request(&FrontendRequest::GetConflictRules { run_id, refresh: false })
                .await
                .map_err(|err| {
                    CliError::engine_unavailable(format!(
                        "boss engine conflicts rules lost the engine connection mid-request: {err}"
                    ))
                })?;
            match response {
                FrontendEvent::ConflictRulesResult { rules, .. } => print_entity(ctx, &rules, || {
                    println!(
                        "{} recipe(s), {} keep-both rule(s)",
                        rules.recipes.len(),
                        rules.keep_both.len()
                    );
                    for recipe in &rules.recipes {
                        println!(
                            "recipe {}: {} -> {}",
                            recipe.name,
                            recipe.glob,
                            recipe.resolve_command.join(" ")
                        );
                    }
                    for rule in &rules.keep_both {
                        println!("keep-both {}: {}", rule.name, rule.glob);
                    }
                }),
                FrontendEvent::ProposalRejected { error } => {
                    Err(crate::propose::render_proposal_rejection(None, error))
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts rules", &other)),
            }
        }
        EngineConflictsCommand::ResolveRebase(args) => {
            crate::conflict_rebase::run_resolve_rebase_command(&args, ctx).await
        }
        EngineConflictsCommand::RegenerateLockfiles(args) => {
            let listed = std::process::Command::new("jj")
                .args(["resolve", "--list"])
                .output()
                .map_err(|err| CliError::application(format!("failed to run `jj resolve --list`: {err}")))?;
            let conflicted = boss_deterministic_resolvers::conflict_lockfiles::checked_jj_resolve_list(
                listed.status.code(),
                &String::from_utf8_lossy(&listed.stdout),
                &String::from_utf8_lossy(&listed.stderr),
            )
            .map_err(CliError::application)?;
            let base_ref = args
                .base_ref
                .clone()
                .unwrap_or_else(|| format!("{}@origin", args.base_branch));
            let cwd = std::env::current_dir().map_err(CliError::internal)?;
            let outcome = boss_deterministic_resolvers::conflict_lockfiles::regenerate_conflicted_lockfiles(
                &cwd,
                &base_ref,
                &conflicted,
            )
            .await
            .map_err(|reason| {
                CliError::application(format!(
                    "lockfile regeneration failed: {reason}. This is a tooling blocker: do not hand-edit the lockfile."
                ))
            })?;
            print_entity(
                ctx,
                &serde_json::json!({
                    "regenerated": outcome.regenerated,
                    "left_for_worker": outcome.left_for_worker,
                }),
                || {
                    if !ctx.quiet {
                        for line in &outcome.regenerated {
                            println!("Regenerated {line}");
                        }
                        for path in &outcome.left_for_worker {
                            println!("Left for you to resolve: {path}");
                        }
                        if outcome.regenerated.is_empty() {
                            println!("No conflicted generated lockfiles found.");
                        }
                    }
                },
            )
        }
        EngineConflictsCommand::Hotspots(args) => {
            let mut client = connect_for_work(ctx).await?;
            let product = resolve_product(&mut client, args.product.clone(), ctx).await?;
            let response = client
                .send_request(&FrontendRequest::GetConflictHotspots {
                    product_id: product.id.clone(),
                    top: args.top,
                })
                .await
                .map_err(CliError::internal)?;
            match response {
                FrontendEvent::ConflictHotspots { report } => {
                    print_entity(ctx, &serde_json::json!({ "report": report }), || {
                        print_conflict_hotspot_report(&report)
                    })
                }
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Err(CliError::application(message))
                }
                other => Err(unexpected_event("conflicts hotspots", &other)),
            }
        }
    }
}

pub(crate) fn print_conflict_hotspot_report(report: &ConflictHotspotReport) {
    println!(
        "Conflict hotspots for product {} ({} fetched-base event(s); historical and failed diagnoses excluded)",
        report.product_id, report.total_events,
    );

    println!("\nBy class:");
    let mut class_table = new_dynamic_table(vec!["CLASS", "COUNT"]);
    for entry in &report.class_counts {
        class_table.add_row(vec![entry.class.as_str(), entry.count.to_string().as_str()]);
    }
    print_table(class_table);

    println!("\nTop conflicted files:");
    let mut file_table = new_dynamic_table(vec!["FILE", "COUNT"]);
    for entry in &report.file_frequency {
        file_table.add_row(vec![entry.path.as_str(), entry.count.to_string().as_str()]);
    }
    print_table(file_table);

    println!("\nTop co-conflicting file pairs:");
    let mut pair_table = new_dynamic_table(vec!["FILE A", "FILE B", "COUNT"]);
    for entry in &report.file_pair_frequency {
        pair_table.add_row(vec![
            entry.path_a.as_str(),
            entry.path_b.as_str(),
            entry.count.to_string().as_str(),
        ]);
    }
    print_table(pair_table);
}

/// The trailing cells shared by the attempt list tables: pr_url, work_item_id
/// (falling back to `""` when absent), failure_reason (likewise), created_at.
/// Callers supply their own differing leading columns.
pub(crate) fn attempt_trailing_cells<'a>(
    pr_url: &'a str,
    work_item_id: Option<&'a str>,
    failure_reason: Option<&'a str>,
    created_at: &'a str,
) -> [&'a str; 4] {
    [
        pr_url,
        work_item_id.unwrap_or(""),
        failure_reason.unwrap_or(""),
        created_at,
    ]
}

pub(crate) fn print_conflict_resolutions_table(attempts: &[ConflictResolution]) {
    let mut table = new_dynamic_table(vec![
        "ID",
        "STATUS",
        "MECH RUNG",
        "PR",
        "WORK ITEM",
        "REASON",
        "CREATED",
    ]);
    for attempt in attempts {
        let rung = attempt
            .mechanical_rung_in_flight
            .map(|rung| rung.to_string())
            .unwrap_or_default();
        let mut cells = vec![attempt.id.as_str(), attempt.status.as_str(), rung.as_str()];
        cells.extend(attempt_trailing_cells(
            attempt.pr_url.as_str(),
            Some(attempt.work_item_id.as_str()),
            attempt.failure_reason.as_deref(),
            attempt.created_at.as_str(),
        ));
        table.add_row(cells);
    }
    print_table(table);
}

pub(crate) fn print_conflict_resolution_detail(attempt: &ConflictResolution) {
    DetailTable::new()
        .row("id", &attempt.id)
        .row("status", &attempt.status)
        .opt_row(
            "mechanical_rung_in_flight",
            attempt.mechanical_rung_in_flight.map(|rung| rung.to_string()),
        )
        .row("product_id", &attempt.product_id)
        .row("work_item_id", &attempt.work_item_id)
        .row("pr_url", &attempt.pr_url)
        .row("pr_number", attempt.pr_number.to_string())
        .row("head_branch", &attempt.head_branch)
        .row("base_branch", &attempt.base_branch)
        .opt_row("base_sha_at_trigger", attempt.base_sha_at_trigger.clone())
        .opt_row("head_sha_before", attempt.head_sha_before.clone())
        .opt_row("head_sha_after", attempt.head_sha_after.clone())
        .opt_row("failure_reason", attempt.failure_reason.clone())
        .lifecycle_rows(
            attempt.cube_lease_id.clone(),
            attempt.cube_workspace_id.clone(),
            attempt.worker_id.clone(),
            &attempt.created_at,
            attempt.started_at.clone(),
            attempt.finished_at.clone(),
        )
        .print();
    if let Some(diag) = &attempt.conflict_diagnosis {
        println!();
        println!("conflict_diagnosis (raw):");
        println!("{diag}");
    }
}

pub(crate) fn print_ci_remediations_table(attempts: &[CiRemediation]) {
    let mut table = new_dynamic_table(vec!["ID", "KIND", "STATUS", "PR", "WORK ITEM", "REASON", "CREATED"]);
    for attempt in attempts {
        let mut cells = vec![
            attempt.id.as_str(),
            attempt.attempt_kind.as_str(),
            attempt.status.as_str(),
        ];
        cells.extend(attempt_trailing_cells(
            attempt.pr_url.as_str(),
            Some(attempt.work_item_id.as_str()),
            attempt.failure_reason.as_deref(),
            attempt.created_at.as_str(),
        ));
        table.add_row(cells);
    }
    print_table(table);
}

pub(crate) fn print_ci_remediation_detail(attempt: &CiRemediation) {
    DetailTable::new()
        .row("id", &attempt.id)
        .row("status", &attempt.status)
        .row("attempt_kind", &attempt.attempt_kind)
        .row("consumes_budget", attempt.consumes_budget.to_string())
        .row("product_id", &attempt.product_id)
        .row("work_item_id", &attempt.work_item_id)
        .row("pr_url", &attempt.pr_url)
        .row("pr_number", attempt.pr_number.to_string())
        .row("head_branch", &attempt.head_branch)
        .row(
            "head_sha_at_trigger",
            attempt
                .head_sha_at_trigger
                .strip_prefix("mq:")
                .unwrap_or(&attempt.head_sha_at_trigger),
        )
        .opt_row("head_sha_after", attempt.head_sha_after.clone())
        .opt_row("triage_class", attempt.triage_class.clone())
        .opt_row("failure_reason", attempt.failure_reason.clone())
        .lifecycle_rows(
            attempt.cube_lease_id.clone(),
            attempt.cube_workspace_id.clone(),
            attempt.worker_id.clone(),
            &attempt.created_at,
            attempt.started_at.clone(),
            attempt.finished_at.clone(),
        )
        .print();
    if !attempt.failed_checks.is_empty() {
        println!();
        println!("failed_checks (raw):");
        println!("{}", attempt.failed_checks);
    }
    if let Some(log) = &attempt.log_excerpt {
        println!();
        println!("log_excerpt:");
        println!("{log}");
    }
}

pub(crate) fn print_ci_budget_snapshot(snapshot: &CiBudgetSnapshot) {
    let override_text = match snapshot.per_pr_override {
        Some(n) => n.to_string(),
        None => "<inherit>".to_owned(),
    };
    let blocked = snapshot.blocked_reason.clone().unwrap_or_else(|| "—".to_owned());
    DetailTable::new()
        .row("work_item_id", &snapshot.work_item_id)
        .row("per_pr_override", override_text)
        .row("product_default", snapshot.product_default.to_string())
        .row("effective", snapshot.effective.to_string())
        .row("used", snapshot.used.to_string())
        .row("blocked_reason", blocked)
        .print();
    if !snapshot.recent_classifications.is_empty() {
        println!();
        println!("Recent CI failure classifications:");
        for entry in &snapshot.recent_classifications {
            let mut meta = vec![format!("check={}", entry.check_name), format!("job={}", entry.job_id)];
            if let Some(ref b) = entry.build_id {
                meta.push(format!("build={b}"));
            }
            if let Some(ref h) = entry.host {
                meta.push(format!("host={h}"));
            }
            if let Some(ref rh) = entry.retry_host {
                meta.push(format!("retry_host={rh}"));
            }
            meta.push(format!("verdict={}", entry.verdict));
            meta.push(format!("decision={}", entry.decision));
            if let Some(ref sig) = entry.matched_signature {
                meta.push(format!("signature={sig}"));
            }
            if entry.same_host_retry {
                meta.push("same_host_retry=true".to_owned());
            }
            if let Some(ref refunded) = entry.refunded_attempt_id {
                meta.push(format!("refunded={refunded}"));
            }
            println!("  - {}", entry.summary_line());
            println!("    {}", meta.join("  "));
            if let Some(ref excerpt) = entry.log_excerpt
                && let Some(first_line) = excerpt.lines().next()
            {
                println!("    excerpt: {first_line}");
            }
        }
    }
}

pub(crate) fn print_ci_budget_after_retry(work_item_id: &str, budget: &CiBudgetSnapshot, was_exhausted: bool) {
    if was_exhausted {
        println!(
            "Reset ci_attempts_used for {} (used: {}/{} effective).",
            work_item_id, budget.used, budget.effective,
        );
        println!("Cleared blocked_reason='ci_failure_exhausted'.");
        println!("Parent will re-enter in_review on next probe; engine will auto-fix on detection of failure.",);
    } else {
        println!(
            "Reset ci_attempts_used for {} (used: {}/{} effective).",
            work_item_id, budget.used, budget.effective,
        );
        println!("Parent was not exhausted; no status change.");
    }
}

pub(crate) fn print_background_work(items: &[BackgroundWorkItem]) {
    println!("Background work ({})", items.len());
    if items.is_empty() {
        println!("No live background work.");
        return;
    }
    let mut table = new_dynamic_table(vec!["KIND", "SOURCE ID", "TITLE", "PHASE", "STARTED", "CONTEXT"]);
    for item in items {
        let kind = match item.kind {
            BackgroundWorkKind::ProjectPlanner => "project_planner",
            BackgroundWorkKind::ConflictRemediation => "conflict_remediation",
        };
        let started = item.started_at.as_deref().unwrap_or("");
        let context = item
            .work_item_id
            .as_deref()
            .or(item.project_id.as_deref())
            .unwrap_or("");
        table.add_row(vec![
            kind,
            item.source_id.as_str(),
            item.title.as_str(),
            item.phase.as_str(),
            started,
            context,
        ]);
    }
    print_table(table);
}

pub(crate) fn print_engine_attempts_table(attempts: &[EngineAttemptListEntry]) {
    let mut table = new_dynamic_table(vec!["KIND", "ID", "STATUS", "PR", "WORK ITEM", "REASON", "CREATED"]);
    for row in attempts {
        let mut cells = vec![row.kind.as_str(), row.id.as_str(), row.status.as_str()];
        cells.extend(attempt_trailing_cells(
            row.pr_url.as_str(),
            row.work_item_id.as_deref(),
            row.failure_reason.as_deref(),
            row.created_at.as_str(),
        ));
        table.add_row(cells);
    }
    print_table(table);
}

/// Human-readable rendering for `boss product audit-effort`. The
/// JSON shape (under `--json`) is the `EffortAuditReport` directly;
/// this is the table the report-shape example in design §Q4
/// follow-up shows.
pub(crate) fn print_effort_audit_report(report: &EffortAuditReport) {
    let window = match report.window_days {
        Some(n) => format!("last {n} days"),
        None => "all recorded escalations".to_owned(),
    };
    println!(
        "Marker analysis ({window}, {n_esc} escalations across {n_chores} chores):",
        n_esc = report.total_escalations,
        n_chores = report.total_chores,
    );
    if report.rows.is_empty() {
        println!();
        println!(
            "  No marker matches recorded yet. Either no chores have been filed against this \
             product or no escalation events are recorded.",
        );
        return;
    }
    let mut table = new_dynamic_table(vec![
        "MARKER",
        "ORIG LEVEL",
        "MATCHES",
        "ESCALATIONS",
        "UNDER-CLASS RATE",
        "NOTE",
    ]);
    for row in &report.rows {
        let rate = match row.under_class_rate {
            Some(r) => format!("{:.1}%", r * 100.0),
            None => "—".to_owned(),
        };
        let annotation = row.annotation.clone().unwrap_or_default();
        table.add_row(vec![
            row.marker.as_str(),
            row.original_level.as_str(),
            &row.matches.to_string(),
            &row.escalations.to_string(),
            rate.as_str(),
            annotation.as_str(),
        ]);
    }
    print_table(table);
    println!();
    println!(
        "Threshold for the \"consider promoting\" callout: under-class rate > {:.0}%. \
         Edit the §Q4 marker lists in code based on this report; v1 keeps the \
         heuristic code-defined.",
        report.under_class_threshold * 100.0,
    );
}

// ── `engine conflicts mark-failed` arguments ───────────────────────────────
// Kept here, rather than in `commands.rs`, to hold that file under the
// repo's file-size limit.

#[derive(Debug, Clone, Args)]
pub(crate) struct EngineConflictsMarkFailedArgs {
    /// Attempt id from the `conflict_resolutions` table (e.g.
    /// `crz_…`). The current attempt id is part of the worker's
    /// spawn prompt.
    pub(crate) attempt_id: String,

    /// Failure reason. Closed set: `obsolescence_suspected`,
    /// `product_decision_required`, `architectural_mismatch`.
    /// `architectural_mismatch` is only for a real behavioural conflict
    /// after a genuine attempt to port the change onto main's new
    /// layout, and requires the evidence flags below; it asks the repo
    /// owner instead of failing the attempt.
    #[arg(long, value_parser = ["obsolescence_suspected", "product_decision_required", "architectural_mismatch"])]
    pub(crate) reason: String,

    /// Why main has no faithful place for the PR's behaviour:
    /// `subsystem_deleted`, `concept_redesigned` or
    /// `behaviour_contradiction`. A subsystem that was moved, split or
    /// renamed is not a basis. Required for `architectural_mismatch`.
    #[arg(long, value_parser = ["subsystem_deleted", "concept_redesigned", "behaviour_contradiction"], required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) basis: Option<String>,

    /// The commits of the PR that conflict. Required for
    /// `architectural_mismatch`.
    #[arg(long, required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) conflicting_commits: Option<String>,

    /// The files or symbols that moved or were deleted on main, and the
    /// PRs that changed them. Required for `architectural_mismatch`.
    #[arg(long, required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) main_changes: Option<String>,

    /// What you did to port the change onto main's new layout before
    /// concluding it cannot be done faithfully. Required for
    /// `architectural_mismatch`.
    #[arg(long, required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) attempted_port: Option<String>,

    /// The specific behavioural contradiction, in one sentence. "Too many
    /// conflicts", "files moved" or "large rewrite" are rejected. Required
    /// for `architectural_mismatch`.
    #[arg(long, required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) contradiction: Option<String>,

    /// One-line recommendation between rewriting onto the new base and
    /// forcing a merge. Required for `architectural_mismatch`.
    #[arg(long, required_if_eq("reason", "architectural_mismatch"))]
    pub(crate) recommendation: Option<String>,
}

impl EngineConflictsMarkFailedArgs {
    /// The evidence flags as the wire type, when all are present.
    pub(crate) fn evidence(&self) -> Option<boss_protocol::ArchitecturalMismatchEvidence> {
        Some(boss_protocol::ArchitecturalMismatchEvidence {
            basis: boss_protocol::MismatchBasis::parse(self.basis.as_deref()?)?,
            conflicting_commits: self.conflicting_commits.clone()?,
            main_changes: self.main_changes.clone()?,
            attempted_port: self.attempted_port.clone()?,
            contradiction: self.contradiction.clone()?,
            recommendation: self.recommendation.clone()?,
        })
    }
}
