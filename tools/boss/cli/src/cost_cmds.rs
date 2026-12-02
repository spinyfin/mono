//! `boss cost …` handlers: read-only reporting over recorded per-run
//! token spend. See `boss cost --help` and `Commands::Cost`'s doc
//! comment for the token-vs-USD contract.

use crate::*;

#[derive(Debug, Subcommand)]
pub(crate) enum CostCommand {
    /// Compare Sol-eligible PRs by Sol/Astra arm, including revisions and retries.
    Sol,
    /// PR-family outcomes per arm of one token experiment, and every
    /// registered experiment with where it stands: off, split, all, held by
    /// its lane, or waiting on a required flag. Without a key, the outcomes of
    /// every PR family as a single arm.
    Experiment(CostExperimentArgs),
    /// Token cost for one work item, aggregated across every execution
    /// and run it has ever had. The natural companion to `boss task
    /// show` / `boss chore show`.
    Task(CostTaskArgs),
    /// Token cost recorded in a time window, broken down by execution
    /// kind, model, reasoning mode, and effort level — the groupings
    /// that answer "where did the budget go."
    Window(CostWindowArgs),
    /// The highest-token-cost runs recorded in a time window, ranked
    /// descending. Excludes runs with no recorded tokens; for a full
    /// run-history listing (including unmeasured/zero-token runs and
    /// driver/status/kind filters), use `boss runs list`.
    Top(CostTopArgs),
    /// Run-grain token usage in a time window as a task → execution → run
    /// tree with the driver and model each execution and run used. Every
    /// figure is computed by the engine; runs with no recorded tokens are
    /// shown as unknown, never as zero. A task's revisions roll up under its
    /// chain root: the root shows its own tokens and the chain's inclusive
    /// total, and list totals count each run once.
    Rows(CostRowsArgs),
    /// Bucketed token usage over time with engine-computed normalizer ratios
    /// (tokens per run, per completed execution, per active hour, per
    /// completed task, per distinct PR) and range coverage notes.
    Series(CostSeriesArgs),
}

/// How deep `boss cost rows` prints the tree in text mode (`--json` is always
/// the whole reply).
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum UsageDepth {
    Task,
    Execution,
    Run,
}

/// Parse `DIMENSION=VALUE[,VALUE…]` for `--filter`.
pub(crate) fn parse_usage_filter(input: &str) -> Result<boss_protocol::UsageFilter, String> {
    let (dimension, values) = input
        .split_once('=')
        .ok_or_else(|| format!("expected DIMENSION=VALUE[,VALUE…], got {input:?}"))?;
    let dimension: boss_protocol::UsageDimension = dimension.trim().parse()?;
    // An entire arm set is one dimension value, even when it contains commas.
    if dimension == boss_protocol::UsageDimension::ExperimentArm && values.trim_start().starts_with('{') {
        let arms: std::collections::BTreeMap<String, String> =
            serde_json::from_str(values).map_err(|error| format!("invalid experiment arm set: {error}"))?;
        return Ok(boss_protocol::UsageFilter {
            dimension,
            values: vec![serde_json::to_string(&arms).map_err(|e| e.to_string())?],
        });
    }
    let values: Vec<String> = values
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    if values.is_empty() {
        return Err(format!("--filter {dimension} needs at least one value"));
    }
    Ok(boss_protocol::UsageFilter { dimension, values })
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostExperimentArgs {
    /// The experiment to read, by key (for example `worker_autocompact`). A
    /// key that is no longer registered, including a retired one such as
    /// `batched_search`, still reads from what its executions recorded. Omit
    /// it to list the experiments and read every PR family as one arm.
    #[arg(value_name = "EXPERIMENT")]
    pub(crate) key: Option<String>,

    /// Include only PR families whose first launch is at or after this bound:
    /// an RFC3339 timestamp (e.g. `2026-07-01T00:00:00Z`) or a relative
    /// duration ago (`24h`, `7d`, `2w`). Omitted: all-time.
    #[arg(long)]
    pub(crate) since: Option<String>,

    /// Include only PR families whose first launch is before this bound, same
    /// accepted formats as `--since`. Omitted: no upper bound.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostTaskArgs {
    /// Task/chore id. Accepts: primary id (`task_…`), friendly short id
    /// (case-insensitive `t`-prefixed form, `42`, or `#42`), or
    /// cross-product form (`boss/42` or `boss/#42`). Globally unique
    /// short ids resolve without `--product`.
    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) id: String,

    /// Resolve a friendly short id (`42` or `#42`) against this product
    /// (slug or id). Optional when the short id is globally unique.
    /// Ignored when the selector already embeds a product slug or is a
    /// primary id.
    #[arg(long)]
    pub(crate) product: Option<String>,

    /// Include an estimated USD figure alongside the token totals,
    /// priced from `boss-engine`'s human-maintained pricing table
    /// (`tools/boss/engine/core/src/cost_pricing.rs`). Always labelled
    /// as an estimate in the output — never billing truth.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostWindowArgs {
    /// Start of the window: an RFC3339 timestamp (e.g.
    /// `2026-07-01T00:00:00Z`) or a relative duration ago (`24h`, `7d`,
    /// `2w`).
    #[arg(long)]
    pub(crate) since: String,

    /// End of the window, same accepted formats as `--since`. Defaults
    /// to now.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Include an estimated USD figure alongside the token totals. See
    /// `boss cost task --usd`'s help for the pricing-table caveat.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostTopArgs {
    /// Start of the window: an RFC3339 timestamp (e.g.
    /// `2026-07-01T00:00:00Z`) or a relative duration ago (`24h`, `7d`,
    /// `2w`).
    #[arg(long)]
    pub(crate) since: String,

    /// End of the window, same accepted formats as `--since`. Defaults
    /// to now.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// How many of the highest-token-cost runs to return.
    #[arg(long, default_value_t = 20)]
    pub(crate) limit: u32,

    /// Include an estimated USD figure alongside the token totals. See
    /// `boss cost task --usd`'s help for the pricing-table caveat.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostRowsArgs {
    /// Select the experiment for experiment_arm grouping and filters. Without
    /// this option the dimension is the whole recorded arm set. Selected values:
    /// treatment, control, stopped, not_applicable, not_enrolled, not_recorded.
    #[arg(long, value_name = "KEY")]
    pub(crate) experiment: Option<String>,

    /// Start of the window: an RFC3339 timestamp (e.g.
    /// `2026-07-01T00:00:00Z`) or a relative duration ago (`24h`, `7d`,
    /// `2w`).
    #[arg(long)]
    pub(crate) since: String,

    /// End of the window, same accepted formats as `--since`. Defaults
    /// to now.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Group runs by up to two dimensions, outermost first (e.g.
    /// `driver,model`). Dimensions: product, project, task_kind,
    /// execution_kind, spend_class, driver, model, effort, reasoning,
    /// task_status, execution_status, end_reason, coverage, host,
    /// experiment_arm, pipeline_stage. Reasoning is the task's current
    /// setting; the launch tuple does not record it.
    #[arg(long, value_delimiter = ',', value_name = "DIMENSION")]
    pub(crate) group_by: Vec<boss_protocol::UsageDimension>,

    /// Keep runs whose value for DIMENSION is one of the listed values, e.g.
    /// `--filter driver=claude,codex`. Repeat to filter on several
    /// dimensions: filters AND across dimensions and OR within one.
    /// Repeating the same dimension unions its values, so
    /// `--filter driver=claude --filter driver=codex` equals
    /// `--filter driver=claude,codex`.
    #[arg(long = "filter", value_name = "DIMENSION=VALUE[,VALUE…]", value_parser = parse_usage_filter)]
    pub(crate) filters: Vec<boss_protocol::UsageFilter>,

    /// List revisions as top-level rows instead of nesting them under
    /// their chain root.
    #[arg(long)]
    pub(crate) no_roll_up: bool,

    /// How deep the text output goes. `--json` always carries every level.
    #[arg(long, value_enum, default_value_t = UsageDepth::Execution)]
    pub(crate) depth: UsageDepth,

    /// Include an estimated USD figure alongside the token totals. See
    /// `boss cost task --usd`'s help for the pricing-table caveat; Grok and
    /// Antigravity are subscription-billed and never priced.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CostSeriesArgs {
    /// Select the experiment for experiment_arm grouping and filters. Without
    /// this option the dimension is the whole recorded arm set. Selected values:
    /// treatment, control, stopped, not_applicable, not_enrolled, not_recorded.
    #[arg(long, value_name = "KEY")]
    pub(crate) experiment: Option<String>,

    /// Start of the window: an RFC3339 timestamp (e.g.
    /// `2026-07-01T00:00:00Z`) or a relative duration ago (`24h`, `7d`,
    /// `90d`).
    #[arg(long)]
    pub(crate) since: String,

    /// End of the window, same accepted formats as `--since`. Defaults
    /// to now.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Bucket width: `hour`, `day`, `week`, or `month` (UTC calendar months).
    /// Omitted lets the engine choose from the window span and coarsen at the
    /// 5,000-cell cap. All bucket starts are UTC-aligned (week = Monday).
    #[arg(long, value_name = "WIDTH")]
    pub(crate) bucket: Option<boss_protocol::UsageBucketWidth>,

    /// Group series cells by one dimension (e.g. `driver`, `model`,
    /// `end_reason`, `experiment_arm`, `pipeline_stage`).
    #[arg(long, value_name = "DIMENSION")]
    pub(crate) group_by: Option<boss_protocol::UsageDimension>,

    /// Keep facts whose value for DIMENSION is one of the listed values, e.g.
    /// `--filter driver=claude,codex`. Repeat to filter on several dimensions
    /// (AND across dimensions, OR within one).
    #[arg(long = "filter", value_name = "DIMENSION=VALUE[,VALUE…]", value_parser = parse_usage_filter)]
    pub(crate) filters: Vec<boss_protocol::UsageFilter>,

    /// Include an estimated USD figure alongside the token totals. Always
    /// labelled as an estimate; Grok and Antigravity are never priced.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

pub(crate) async fn run_cost_command(command: CostCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        CostCommand::Sol => {
            let response = client
                .send_request(&FrontendRequest::GetSolComparisonReport {
                    since_epoch_s: None,
                    until_epoch_s: None,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::SolComparisonReport { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost sol", &other)),
            };
            print_entity(ctx, &serde_json::json!({"report": report}), || {
                for arm in &report.arms {
                    println!(
                        "{}: {} PRs, {} merged; first CI passes {}/{}; findings/PR {}; revisions/merged PR {}; tokens/merged PR {}; {} unmeasured runs",
                        arm.arm,
                        arm.prs,
                        arm.merged_prs,
                        arm.first_attempt_ci_passes,
                        arm.ci_observed_prs,
                        format_optional_average(arm.findings_per_pr),
                        format_optional_average(arm.revisions_per_merged_pr),
                        format_optional_average(arm.tokens_per_merged_pr),
                        arm.merged_pr_cost.runs_unmeasured
                    );
                }
                for note in &report.notes {
                    println!("{note}");
                }
            })
        }
        CostCommand::Experiment(args) => {
            let (since_epoch_s, until_epoch_s) = resolve_optional_window(args.since.as_deref(), args.until.as_deref())?;
            let response = client
                .send_request(&FrontendRequest::GetExperimentOutcomes {
                    experiment: args.key,
                    since_epoch_s,
                    until_epoch_s,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::ExperimentOutcomesReport { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost experiment", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                for line in experiment_outcome_lines(&report, &tz) {
                    println!("{line}");
                }
            })
        }
        CostCommand::Task(args) => {
            let task_id = resolve_leaf_work_item_id(&mut client, ctx, &args.id, args.product).await?;
            let response = client
                .send_request(&FrontendRequest::GetWorkItemCostReport {
                    work_item_id: task_id,
                    estimate_usd: args.usd,
                    include_revisions: false,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::WorkItemCostReport { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost task", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_task_cost_report(&report, &tz)
            })
        }
        CostCommand::Window(args) => {
            let (since_epoch_s, until_epoch_s) = resolve_window(&args.since, args.until.as_deref())?;
            let response = client
                .send_request(&FrontendRequest::GetCostWindowReport {
                    since_epoch_s,
                    until_epoch_s,
                    estimate_usd: args.usd,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::CostWindowReport { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost window", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_window_cost_report(&report, &tz)
            })
        }
        CostCommand::Rows(args) => {
            let (since_epoch_s, until_epoch_s) = resolve_window(&args.since, args.until.as_deref())?;
            let response = client
                .send_request(&FrontendRequest::GetTokenUsageRows(
                    boss_protocol::TokenUsageRowsRequest {
                        since_epoch_s,
                        until_epoch_s,
                        filters: args.filters.clone(),
                        experiment: args.experiment.clone(),
                        group_by: args.group_by.clone(),
                        roll_up_revisions: !args.no_roll_up,
                        estimate_usd: args.usd,
                    },
                ))
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::TokenUsageRows { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost rows", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_usage_rows_report(&report, args.depth, args.usd, &tz)
            })
        }
        CostCommand::Series(args) => {
            let (since_epoch_s, until_epoch_s) = resolve_window(&args.since, args.until.as_deref())?;
            let response = client
                .send_request(&FrontendRequest::GetTokenUsageSeries(
                    boss_protocol::TokenUsageSeriesRequest {
                        since_epoch_s,
                        until_epoch_s,
                        bucket: args.bucket,
                        experiment: args.experiment.clone(),
                        group_by: args.group_by,
                        filters: args.filters.clone(),
                        estimate_usd: args.usd,
                    },
                ))
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::TokenUsageSeries { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost series", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_usage_series_report(&report, args.usd, &tz)
            })
        }
        CostCommand::Top(args) => {
            let (since_epoch_s, until_epoch_s) = resolve_window(&args.since, args.until.as_deref())?;
            let response = client
                .send_request(&FrontendRequest::GetTopCostConsumers {
                    since_epoch_s,
                    until_epoch_s,
                    limit: args.limit,
                    estimate_usd: args.usd,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::TopCostConsumers { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("cost top", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_top_cost_report(&report, &tz)
            })
        }
    }
}

async fn resolve_leaf_work_item_id(
    client: &mut WorkerClient,
    ctx: &RunContext,
    raw_selector: &str,
    product: Option<String>,
) -> Result<String, CliError> {
    let work_item = match parse_work_item_selector(raw_selector) {
        WorkItemSelector::ShortId(n) => resolve_short_id_item(client, ctx, product, n).await?,
        WorkItemSelector::ProductShortId { product_slug, n } => {
            resolve_short_id_item(client, ctx, Some(product_slug), n).await?
        }
        WorkItemSelector::PrimaryId(id) | WorkItemSelector::Other(id) => get_work_item(client, &id).await?,
    };
    let (task, _label) = expect_leaf_work_item(work_item)?;
    Ok(task.id.clone())
}

/// How `boss runs list --work-item` treats a selector: friendly short ids
/// still resolve through the engine, while canonical owner ids (task,
/// comment, automation, comparison, product, project) pass through as
/// `work_executions.work_item_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunsListOwnerSelector {
    Friendly,
    Canonical(String),
}

fn classify_runs_list_owner(raw: &str) -> RunsListOwnerSelector {
    match parse_work_item_selector(raw) {
        WorkItemSelector::ShortId(_) | WorkItemSelector::ProductShortId { .. } => RunsListOwnerSelector::Friendly,
        WorkItemSelector::PrimaryId(id) | WorkItemSelector::Other(id) => RunsListOwnerSelector::Canonical(id),
    }
}

async fn resolve_runs_list_owner_id(
    client: &mut WorkerClient,
    ctx: &RunContext,
    raw_selector: &str,
    product: Option<String>,
) -> Result<String, CliError> {
    match classify_runs_list_owner(raw_selector) {
        RunsListOwnerSelector::Friendly => resolve_leaf_work_item_id(client, ctx, raw_selector, product).await,
        RunsListOwnerSelector::Canonical(id) => Ok(id),
    }
}

pub(crate) async fn run_runs_command(command: RunsCommand, ctx: &RunContext) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    match command {
        RunsCommand::List(args) => {
            let work_item_id = match args.work_item.as_deref() {
                Some(raw) => Some(resolve_runs_list_owner_id(&mut client, ctx, raw, args.product).await?),
                None => None,
            };
            let (since_epoch_s, until_epoch_s) =
                resolve_runs_list_window(args.since.as_deref(), args.until.as_deref(), work_item_id.is_some())?;
            let response = client
                .send_request(&FrontendRequest::GetRunHistory {
                    since_epoch_s,
                    until_epoch_s,
                    driver: args.driver,
                    kind: args.kind,
                    status: args.status,
                    work_item_id,
                    limit: args.limit,
                })
                .await
                .map_err(CliError::internal)?;
            let report = match response {
                FrontendEvent::RunHistory { report } => report,
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    return Err(CliError::application(message));
                }
                other => return Err(unexpected_event("runs list", &other)),
            };
            let tz = resolve_display_tz(args.utc);
            print_entity(ctx, &serde_json::json!({ "report": report }), || {
                print_runs_list_report(&report, &tz)
            })
        }
    }
}

// ── Time-window parsing ──────────────────────────────────────────────

/// Parse a `--since`/`--until` bound: an RFC3339 timestamp, or a
/// relative duration ago (`24h`, `7d`, `2w`) resolved against `now`.
pub(crate) fn parse_epoch_bound(input: &str, now: i64) -> Result<i64, CliError> {
    let trimmed = input.trim();
    if let Some(epoch) = boss_engine_utils::iso8601::parse_iso8601_lenient(trimmed) {
        return Ok(epoch);
    }
    let secs = boss_engine_utils::duration::parse_compact_duration_secs(trimmed).map_err(|_| {
        CliError::usage(format!(
            "could not parse {input:?} as a time bound: expected RFC3339 (e.g. 2026-07-01T00:00:00Z) \
             or a relative duration like 24h / 7d / 2w"
        ))
    })?;
    Ok(now.saturating_sub(i64::try_from(secs).unwrap_or(i64::MAX)))
}

fn resolve_window_bounds(
    since: Option<&str>,
    until: Option<&str>,
    default_until_now: bool,
) -> Result<(Option<i64>, Option<i64>), CliError> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let since_epoch_s = since.map(|s| parse_epoch_bound(s, now)).transpose()?;
    let until_epoch_s = match until {
        Some(u) => Some(parse_epoch_bound(u, now)?),
        None if default_until_now => Some(now),
        None => None,
    };
    if let (Some(s), Some(u)) = (since_epoch_s, until_epoch_s)
        && u <= s
    {
        return Err(CliError::usage("--until must be after --since"));
    }
    Ok((since_epoch_s, until_epoch_s))
}

fn resolve_window(since: &str, until: Option<&str>) -> Result<(i64, i64), CliError> {
    let (since_epoch_s, until_epoch_s) = resolve_window_bounds(Some(since), until, true)?;
    Ok((
        since_epoch_s.expect("since was Some"),
        until_epoch_s.expect("default_until_now guarantees Some"),
    ))
}

pub(crate) fn resolve_optional_window(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<i64>, Option<i64>), CliError> {
    resolve_window_bounds(since, until, false)
}

fn resolve_runs_list_window(
    since: Option<&str>,
    until: Option<&str>,
    has_work_item: bool,
) -> Result<(Option<i64>, Option<i64>), CliError> {
    match (since, until) {
        (Some(s), u) => {
            let (since_s, until_s) = resolve_window(s, u)?;
            Ok((Some(since_s), Some(until_s)))
        }
        (None, u) if !has_work_item => {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let until_s = match u {
                Some(u) => parse_epoch_bound(u, now)?,
                None => now,
            };
            Ok((Some(until_s.saturating_sub(86_400)), Some(until_s)))
        }
        (None, Some(u)) => {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            Ok((None, Some(parse_epoch_bound(u, now)?)))
        }
        (None, None) => Ok((None, None)),
    }
}

// ── Rendering ─────────────────────────────────────────────────────────

fn format_tokens(n: i64) -> String {
    let negative = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let mut result: String = grouped.chars().rev().collect();
    if negative {
        result.insert(0, '-');
    }
    result
}

fn format_measurement_usd_summary(m: &CostMeasurement) -> Option<String> {
    let usd = m.estimated_usd?;
    let mut notes = Vec::new();
    if m.estimated_usd_partial {
        notes.push("PARTIAL — see pricing gaps".to_owned());
    }
    if m.unsplit_cache_write_runs > 0 {
        notes.push(format!(
            "unsplit_cache_write ×{} — priced at single 5m cache-write rate",
            m.unsplit_cache_write_runs
        ));
    }
    if notes.is_empty() {
        Some(format!("${usd:.2} (ESTIMATE, not billing truth)"))
    } else {
        Some(format!("${usd:.2}, {} (ESTIMATE, not billing truth)", notes.join("; ")))
    }
}

fn format_top_row_usd(row: &boss_protocol::CostTopRow) -> String {
    match row.estimated_usd {
        Some(value) if row.unsplit_cache_write => format!("${value:.2} (unsplit_cache_write)"),
        Some(value) => format!("${value:.2}"),
        None => "—".to_owned(),
    }
}

fn print_measurement_summary(m: &CostMeasurement) {
    if m.runs_measured == 0 && m.runs_unmeasured > 0 {
        println!(
            "  Total tokens: unknown — none of the {} run(s) here have recorded token data",
            m.runs_total
        );
    } else {
        println!("  Total tokens: {}", format_tokens(m.total_tokens));
        println!(
            "    input={} output={} cache_write={} cache_read={}",
            format_optional_tokens(m.input_tokens),
            format_optional_tokens(m.output_tokens),
            format_optional_tokens(m.cache_creation_tokens),
            format_optional_tokens(m.cache_read_tokens),
        );
    }
    if m.tokens_partial {
        println!("  Token totals are a lower bound; unknown categories are not counted.");
    }
    for reason in &m.usage_unavailable {
        println!("  usage_unavailable: {reason}");
    }
    println!(
        "  Runs: {} measured, {} unmeasured (no token data recorded), {} recorded zero",
        m.runs_measured, m.runs_unmeasured, m.runs_zero,
    );
    if let Some(summary) = format_measurement_usd_summary(m) {
        println!("  Estimated cost: {summary}");
    }
}

fn print_pricing_gaps(gaps: &[String]) {
    if gaps.is_empty() {
        return;
    }
    println!();
    println!(
        "  USD estimate excludes these models (unverified rates or incomplete usage): {}",
        gaps.join(", ")
    );
}

fn print_task_cost_report(report: &TaskCostReport, tz: &DisplayTz) {
    let label = boss_protocol::short_id_label(report.short_id).unwrap_or_else(|| report.work_item_id.clone());
    println!("Cost for {label}: {}", report.name);
    println!(
        "Generated {} ({})",
        format_epoch(report.generated_at_epoch_s, tz),
        tz.label
    );
    println!();
    print_measurement_summary(&report.overall);
    print_pricing_gaps(&report.pricing_gaps);

    if report.by_execution.is_empty() {
        println!();
        println!("  No executions recorded for this work item yet.");
        return;
    }
    println!();
    let mut table = new_dynamic_table(vec![
        "EXECUTION",
        "KIND",
        "STATUS",
        "MODEL(S)",
        "TOKENS",
        "MEASURED",
        "UNMEASURED",
    ]);
    for row in &report.by_execution {
        let models = if row.models.is_empty() {
            "—".to_owned()
        } else {
            row.models.join(", ")
        };
        table.add_row(vec![
            row.execution_id.as_str(),
            row.kind.as_str(),
            row.status.as_str(),
            models.as_str(),
            &format_measurement_tokens(&row.measurement),
            &row.measurement.runs_measured.to_string(),
            &row.measurement.runs_unmeasured.to_string(),
        ]);
    }
    print_table(table);
}

fn print_cost_buckets(title: &str, buckets: &[CostBucket], caveat: Option<&str>) {
    println!();
    println!("{title}:");
    if let Some(caveat) = caveat {
        println!("  NOTE: {caveat}");
    }
    if buckets.is_empty() {
        println!("  (no runs)");
        return;
    }
    let mut table = new_dynamic_table(vec!["LABEL", "TOKENS", "MEASURED", "UNMEASURED", "ZERO"]);
    for bucket in buckets {
        table.add_row(vec![
            bucket.label.as_str(),
            &format_measurement_tokens(&bucket.measurement),
            &bucket.measurement.runs_measured.to_string(),
            &bucket.measurement.runs_unmeasured.to_string(),
            &bucket.measurement.runs_zero.to_string(),
        ]);
    }
    print_table(table);
}

fn print_window_cost_report(report: &WindowCostReport, tz: &DisplayTz) {
    println!(
        "Cost from {} to {} ({})",
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        tz.label,
    );
    if report.spans_capture_boundary {
        println!();
        println!(
            "  WARNING: this window starts before per-run token capture began ({}). Runs before that \
             instant have no recorded tokens and are excluded from every total below — these figures \
             are a FLOOR on the window's real spend, not a complete total.",
            format_epoch(report.capture_start_epoch_s, tz),
        );
    } else if report.overall.runs_unmeasured > 0 {
        println!();
        println!(
            "  WARNING: {} run(s) in this window have no recorded tokens and are excluded from every \
             total below — these figures are a FLOOR on the window's real spend, not a complete total.",
            report.overall.runs_unmeasured,
        );
    }
    println!();
    print_measurement_summary(&report.overall);
    print_pricing_gaps(&report.pricing_gaps);

    print_cost_buckets("BY DRIVER", &report.by_driver, None);
    print_cost_buckets("BY EXECUTION KIND", &report.by_kind, None);
    print_cost_buckets("BY MODEL", &report.by_model, None);
    print_cost_buckets(
        "BY REASONING MODE",
        &report.by_reasoning,
        Some(
            "these labels reflect each work item's current setting, not necessarily the setting in force when a run executed.",
        ),
    );
    print_cost_buckets(
        "BY EFFORT LEVEL",
        &report.by_effort_level,
        Some(
            "these labels reflect each work item's current setting, not necessarily the setting in force when a run executed.",
        ),
    );
}

fn format_unmeasured_coordinators(report: &TopCostReport) -> String {
    report
        .unmeasured_coordinator
        .iter()
        .map(|row| {
            format!(
                "  {} ({}): usage UNKNOWN, not ranked and not counted as zero{}\n",
                row.label,
                row.status,
                row.reason
                    .as_deref()
                    .map(|reason| format!(" — {reason}"))
                    .unwrap_or_default()
            )
        })
        .collect()
}

fn print_top_cost_report(report: &TopCostReport, tz: &DisplayTz) {
    println!(
        "Top {} cost consumers from {} to {} ({})",
        report.limit,
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        tz.label,
    );
    if report.excluded_unmeasured_count > 0 {
        println!(
            "  {} run(s) in this window have no recorded tokens and are excluded from ranking (not scored as zero).",
            report.excluded_unmeasured_count,
        );
        for entry in &report.excluded_unmeasured_by_kind {
            println!("    {} x {}: unknown tokens", entry.count, entry.kind);
        }
    }
    print!("{}", format_unmeasured_coordinators(report));
    print_pricing_gaps(&report.pricing_gaps);

    if report.rows.is_empty() {
        println!();
        println!("  No measured runs in this window.");
        return;
    }
    println!();
    let include_usd = report.rows.iter().any(|row| row.estimated_usd.is_some());
    let mut headers = vec!["WORK ITEM", "KIND", "DRIVER", "MODEL", "TOKENS", "STARTED", "STATUS"];
    if include_usd {
        headers.push("USD (EST)");
    }
    let mut table = new_dynamic_table(headers);
    for row in &report.rows {
        let label = boss_protocol::short_id_label(row.short_id).unwrap_or_else(|| row.work_item_id.clone());
        let identity = format!("{label}: {}", row.name);
        let started = row
            .started_at_epoch_s
            .map(|e| format_epoch(e, tz))
            .unwrap_or_else(|| "—".to_owned());
        let mut cells = vec![
            identity,
            row.kind.clone(),
            row.driver.clone().unwrap_or_else(|| "—".to_owned()),
            row.model.clone().unwrap_or_else(|| "—".to_owned()),
            format_token_total(row.total_tokens, row.tokens_partial),
            started,
            row.status.clone(),
        ];
        if include_usd {
            cells.push(format_top_row_usd(row));
        }
        table.add_row(cells);
    }
    print_table(table);
    if include_usd {
        let unsplit_count = report.rows.iter().filter(|row| row.unsplit_cache_write).count();
        if unsplit_count > 0 {
            println!(
                "  USD figures: (ESTIMATE, not billing truth; {unsplit_count} row(s) labelled unsplit_cache_write used the single 5m cache-write rate)"
            );
        } else {
            println!("  USD figures: (ESTIMATE, not billing truth)");
        }
    }
    if report.truncated {
        println!();
        println!(
            "  (truncated to the top {} — more measured runs exist in this window)",
            report.limit
        );
    }
}

// ── `boss cost rows` ──────────────────────────────────────────────────

fn print_usage_rows_report(report: &boss_protocol::TokenUsageRowsReport, depth: UsageDepth, usd: bool, tz: &DisplayTz) {
    println!(
        "Token usage from {} to {} ({})",
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        tz.label,
    );
    if report.spans_capture_boundary {
        println!();
        println!(
            "  WARNING: this window starts before per-run token capture began ({}). Runs before that \
             instant have no recorded tokens and are excluded from every total below — these figures \
             are a FLOOR on the window's real spend, not a complete total.",
            format_epoch(report.capture_start_epoch_s, tz),
        );
    } else if report.overall.runs_unmeasured > 0 {
        println!();
        println!(
            "  WARNING: {} run(s) in this window have no recorded tokens and are excluded from every \
             total below — these figures are a FLOOR on the window's real spend, not a complete total.",
            report.overall.runs_unmeasured,
        );
    }
    if report.truncated {
        println!();
        println!(
            "  WARNING: more than {} runs matched; only the most recent {} are shown. Narrow --since or add --filter to see the rest.",
            report.run_cap, report.run_cap,
        );
    }
    println!();
    print_measurement_summary(&report.overall);
    println!("  Calls: {}", format_call_stats(&report.overall_calls));
    println!("  Tools: {}", format_tool_call_stats(&report.overall_tool_calls));
    print_usage_coverage(&report.coverage);
    print_observed_experiments(&report.observed_experiments);
    print_pricing_gaps(&report.pricing_gaps);

    if report.group_by.is_empty() {
        println!();
        print_usage_tree(&report.tasks, &report.taskless, depth, usd);
    } else {
        let levels: Vec<String> = report.group_by.iter().map(|dimension| dimension.to_string()).collect();
        println!();
        println!("Grouped by {}.", levels.join(" › "));
        print_usage_groups(&report.groups, depth, usd, 0);
    }
    println!();
    println!(
        "  * Tool-call columns show counts on runs and per-run averages on tasks/executions; \
         shell command classes are approximate. — means not recorded."
    );
    if usd {
        println!("  USD figures: (ESTIMATE, not billing truth)");
    }
}

/// Lists each recorded experiment arm with its run and distinct-family counts.
/// Counts cover the whole window before filters and the row cap.
fn print_observed_experiments(observed: &[boss_protocol::UsageObservedExperiment]) {
    if observed.is_empty() {
        return;
    }
    println!("  Observed experiments (whole window, before filters and the row cap):");
    for experiment in observed {
        for arm in &experiment.arms {
            println!(
                "    {} / {}: {} run(s), {} famil{}",
                experiment.experiment,
                arm.arm,
                arm.runs,
                arm.families,
                if arm.families == 1 { "y" } else { "ies" },
            );
        }
    }
}

fn print_usage_coverage(coverage: &boss_protocol::UsageCoverage) {
    println!(
        "  Coverage: {} complete, {} partial (some token classes unreported), {} recorded zero, {} unmeasured (unknown, not counted as zero)",
        coverage.runs_complete, coverage.runs_partial, coverage.runs_zero, coverage.runs_unmeasured,
    );
    if let Some(priceable) = coverage.runs_priceable {
        println!("  USD estimate covers {priceable} of {} run(s)", coverage.runs_total);
    }
    if !coverage.by_caveat.is_empty() {
        let counted: Vec<String> = coverage
            .by_caveat
            .iter()
            .map(|caveat| format!("{} ×{}", caveat.code, caveat.runs))
            .collect();
        println!("  Caveats: {}", counted.join(", "));
    }
    for note in &coverage.notes {
        println!("  NOTE ({}): {}", note.code, note.detail);
    }
}

fn print_usage_groups(groups: &[boss_protocol::UsageGroup], depth: UsageDepth, usd: bool, level: usize) {
    for group in groups {
        let Some(key) = group.key.last() else { continue };
        println!();
        println!(
            "{}{}: {} — {}, {}/{} runs measured",
            "  ".repeat(level),
            key.dimension,
            key.label,
            format_measurement_tokens(&group.measurement),
            group.measurement.runs_measured,
            group.measurement.runs_total,
        );
        println!("{}  calls: {}", "  ".repeat(level), format_call_stats(&group.calls));
        println!(
            "{}  tools: {}",
            "  ".repeat(level),
            format_tool_call_stats(&group.tool_calls)
        );
        if group.subgroups.is_empty() {
            print_usage_tree(&group.tasks, &group.taskless, depth, usd);
        } else {
            print_usage_groups(&group.subgroups, depth, usd, level + 1);
        }
    }
}

fn print_usage_tree(
    tasks: &[boss_protocol::TaskUsageNode],
    taskless: &[boss_protocol::ExecutionUsageNode],
    depth: UsageDepth,
    usd: bool,
) {
    let rows = usage_tree_rows(tasks, taskless, depth, usd);
    if rows.is_empty() {
        println!("  (no runs)");
        return;
    }
    let mut headers = vec![
        "NAME",
        "KIND",
        "DRIVER",
        "MODEL",
        "STATUS",
        "TOKENS",
        "RUNS",
        "ROUNDS",
        "PEAK CTX",
        "COMPACT",
        "TOOLS*",
        "READ/SRCH*",
        "POLL/WAIT/CI*",
        "CAVEATS",
    ];
    if usd {
        headers.push("USD (EST)");
    }
    let mut table = new_dynamic_table(headers);
    for row in rows {
        table.add_row(row);
    }
    print_table(table);
}

const NOT_RECORDED: &str = "not recorded";

/// A priced run that costs under half a cent must not print as `$0.00`, which
/// reads as "free"; only an unpriceable run prints a dash.
fn format_usd_estimate(usd: f64) -> String {
    if usd > 0.0 && usd < 0.005 {
        "<$0.01".to_owned()
    } else {
        format!("${usd:.2}")
    }
}

/// One printable line per node, down to `depth`. A task shows its own
/// (direct) tokens and, on a chain root with revisions, the chain's inclusive
/// total beside it; list-level totals elsewhere count direct only.
fn usage_tree_rows(
    tasks: &[boss_protocol::TaskUsageNode],
    taskless: &[boss_protocol::ExecutionUsageNode],
    depth: UsageDepth,
    usd: bool,
) -> Vec<Vec<String>> {
    fn usd_cell(value: Option<f64>, partial: bool) -> String {
        match value {
            Some(usd) if partial => format!("{} (partial)", format_usd_estimate(usd)),
            Some(usd) => format_usd_estimate(usd),
            None => "—".to_owned(),
        }
    }

    fn push_task(
        rows: &mut Vec<Vec<String>>,
        task: &boss_protocol::TaskUsageNode,
        nested: bool,
        depth: UsageDepth,
        usd: bool,
    ) {
        let label = boss_protocol::short_id_label(task.short_id).unwrap_or_else(|| task.task_id.clone());
        let name = format!("{}{label}: {}", if nested { "  ↳ " } else { "" }, task.name);
        // A chain root that owns no run in this slice has nothing of its own
        // to count: a dash, not a zero.
        let mut tokens = if task.direct.runs_total == 0 {
            "—".to_owned()
        } else {
            format_measurement_tokens(&task.direct)
        };
        if let Some(inclusive) = task.inclusive.as_ref().filter(|_| !task.revisions.is_empty()) {
            tokens = format!("{tokens} ({} incl. revisions)", format_measurement_tokens(inclusive));
        }
        let mut runs = format!("{}/{}", task.direct.runs_measured, task.direct.runs_total);
        if task.runs_outside_window > 0 {
            runs.push_str(&format!(" (+{} outside window)", task.runs_outside_window));
        }
        let [rounds, peak, compacted] = node_call_cells(&task.calls);
        let [tools_total, read_search, poll_wait_ci] = node_tool_call_cells(&task.tool_calls);
        let mut row = vec![
            name,
            task.kind.clone(),
            String::new(),
            String::new(),
            task.status.clone(),
            tokens,
            runs,
            rounds,
            peak,
            compacted,
            tools_total,
            read_search,
            poll_wait_ci,
            String::new(),
        ];
        if usd {
            row.push(usd_cell(task.direct.estimated_usd, task.direct.estimated_usd_partial));
        }
        rows.push(row);
        if depth != UsageDepth::Task {
            for execution in &task.executions {
                push_execution(rows, execution, "    ", depth, usd);
            }
        }
        for revision in &task.revisions {
            push_task(rows, revision, true, depth, usd);
        }
    }

    fn push_execution(
        rows: &mut Vec<Vec<String>>,
        execution: &boss_protocol::ExecutionUsageNode,
        indent: &str,
        depth: UsageDepth,
        usd: bool,
    ) {
        let [rounds, peak, compacted] = if let Some(context) = &execution.coordinator_context {
            let [rounds, ..] = node_call_cells(&execution.calls);
            let [peak, compacted] = coordinator_context_cells(context);
            [rounds, peak, compacted]
        } else {
            node_call_cells(&execution.calls)
        };
        let [tools_total, read_search, poll_wait_ci] = node_tool_call_cells(&execution.tool_calls);
        let mut row = vec![
            format!("{indent}{} ({})", execution.kind, execution.spend_class.as_str()),
            String::new(),
            execution.driver.clone().unwrap_or_else(|| NOT_RECORDED.to_owned()),
            execution.model_launched.clone().unwrap_or_else(|| "—".to_owned()),
            execution.status.clone(),
            format_measurement_tokens(&execution.measurement),
            format!(
                "{}/{}",
                execution.measurement.runs_measured, execution.measurement.runs_total
            ),
            rounds,
            peak,
            compacted,
            tools_total,
            read_search,
            poll_wait_ci,
            String::new(),
        ];
        if usd {
            row.push(usd_cell(
                execution.measurement.estimated_usd,
                execution.measurement.estimated_usd_partial,
            ));
        }
        rows.push(row);
        for day in &execution.coordinator_days {
            let [peak, compacted] = coordinator_day_cells(day);
            let mut row = vec![
                format!("{indent}  day {} UTC", format_utc_day(day.day_start_epoch_s)),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                peak,
                compacted,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ];
            if usd {
                row.push(String::new());
            }
            rows.push(row);
        }
        if depth == UsageDepth::Run {
            for run in &execution.runs {
                let tokens = match run.total_tokens {
                    Some(total) => format_token_total(total, run.coverage == boss_protocol::RunCoverage::Partial),
                    None => "unknown".to_owned(),
                };
                let caveats: Vec<&str> = run.caveats.iter().map(|caveat| caveat.code.as_str()).collect();
                let [rounds, peak, compacted] = run_call_cells(run);
                let [tools_total, read_search, poll_wait_ci] = run_tool_call_cells(run);
                let mut row = vec![
                    format!("{indent}  run {}", run.run_id),
                    String::new(),
                    String::new(),
                    run.model_observed.clone().unwrap_or_else(|| "—".to_owned()),
                    run.status.clone(),
                    tokens,
                    run.coverage.as_str().to_owned(),
                    rounds,
                    peak,
                    compacted,
                    tools_total,
                    read_search,
                    poll_wait_ci,
                    caveats.join(","),
                ];
                if usd {
                    row.push(match (run.estimated_usd, run.unpriceable_cause.as_deref()) {
                        (Some(value), _) => format_usd_estimate(value),
                        (None, Some(cause)) => format!("— ({cause})"),
                        (None, None) => "—".to_owned(),
                    });
                }
                rows.push(row);
            }
        }
    }

    let mut rows = Vec::new();
    for task in tasks {
        push_task(&mut rows, task, false, depth, usd);
    }
    for execution in taskless {
        let heading = execution
            .display_label
            .clone()
            .unwrap_or_else(|| format!("(no task) {}", execution.work_item_id));
        let mut row = vec![heading];
        row.resize(14, String::new());
        if usd {
            row.push(String::new());
        }
        rows.push(row);
        push_execution(&mut rows, execution, "  ", depth, usd);
    }
    rows
}

const NO_FIGURE: &str = "—";

/// The three call columns of a run: its own figures, each a dash when the
/// driver's transcript did not expose it (never `0`).
fn run_call_cells(run: &boss_protocol::RunUsageRow) -> [String; 3] {
    let cell = |value: Option<i64>, format: fn(i64) -> String| value.map_or_else(|| NO_FIGURE.to_owned(), format);
    [
        cell(run.rounds, |rounds| rounds.to_string()),
        cell(run.peak_context_tokens, format_tokens),
        match run.inbound_turns {
            // A coordinator slice also counts the turns an inbound message started.
            Some(inbound) => format!(
                "{}, {inbound} inbound",
                cell(run.compactions, |compactions| compactions.to_string())
            ),
            None => cell(run.compactions, |compactions| compactions.to_string()),
        },
    ]
}

/// The peak and compactions columns of a coordinator session row, printed
/// directly from the engine's per-session summary: the largest peak across
/// every slice, and the compactions with inbound-message turns beside them.
/// Any figure unknown for any contributing slice is `None` and renders as a
/// dash, never a partial max or sum.
fn coordinator_context_cells(summary: &boss_protocol::CoordinatorContextSummary) -> [String; 2] {
    coordinator_figure_cells(summary.peak_context_tokens, summary.compactions, summary.inbound_turns)
}

fn coordinator_day_cells(day: &boss_protocol::CoordinatorDayUsage) -> [String; 2] {
    coordinator_figure_cells(day.peak_context_tokens, day.compactions, day.inbound_turns)
}

fn coordinator_figure_cells(peak: Option<i64>, compactions: Option<i64>, inbound: Option<i64>) -> [String; 2] {
    let peak = peak.map_or_else(|| NO_FIGURE.to_owned(), |peak| format!("max {}", format_tokens(peak)));
    let compactions = compactions.map_or_else(|| NO_FIGURE.to_owned(), |sum| sum.to_string());
    let inbound = inbound.map_or_else(|| NO_FIGURE.to_owned(), |sum| sum.to_string());
    [peak, format!("{compactions}, {inbound} inbound")]
}

/// The three call columns of a task or execution row: the average rounds per
/// run, the largest peak context, and how many runs compacted out of the runs
/// that record compactions. A dash means no run recorded the figure.
fn node_call_cells(calls: &boss_protocol::CallStats) -> [String; 3] {
    [
        calls
            .rounds_per_run
            .map_or_else(|| NO_FIGURE.to_owned(), |average| format!("{average:.1}/run")),
        calls
            .max_peak_context
            .map_or_else(|| NO_FIGURE.to_owned(), |peak| format!("max {}", format_tokens(peak))),
        if calls.runs_with_compactions_recorded == 0 {
            NO_FIGURE.to_owned()
        } else {
            format!("{}/{} runs", calls.runs_compacted, calls.runs_with_compactions_recorded)
        },
    ]
}

/// One line of call statistics for a total or a group. Every part names how
/// many runs it is over, and a part no run recorded says `unknown` instead of
/// printing a zero.
fn format_call_stats(calls: &boss_protocol::CallStats) -> String {
    let runs = |count: u32| format!("{count} run{}", if count == 1 { "" } else { "s" });
    let rounds = if calls.runs_with_rounds == 0 {
        "rounds unknown".to_owned()
    } else {
        let mut text = format!(
            "{} rounds over {}",
            format_tokens(calls.rounds),
            runs(calls.runs_with_rounds)
        );
        if let Some(average) = calls.rounds_per_run {
            text.push_str(&format!(" ({average:.1}/run)"));
        }
        if let Some(per_round) = calls.tokens_per_round {
            text.push_str(&format!(", {} tokens/round", format_tokens(per_round.round() as i64)));
        }
        text
    };
    let first = match calls.median_first_call_context {
        Some(median) => format!(
            "first-call context median {} ({})",
            format_tokens(median.round() as i64),
            runs(calls.runs_with_first_call_context)
        ),
        None => "first-call context unknown".to_owned(),
    };
    let peak = match (calls.median_peak_context, calls.max_peak_context) {
        (Some(median), Some(max)) => format!(
            "peak context median {}, max {} ({})",
            format_tokens(median.round() as i64),
            format_tokens(max),
            runs(calls.runs_with_peak_context)
        ),
        _ => "peak context unknown".to_owned(),
    };
    let compactions = if calls.runs_with_compactions_recorded == 0 {
        "compactions unknown".to_owned()
    } else {
        format!(
            "{} of {} compacted",
            calls.runs_compacted,
            runs(calls.runs_with_compactions_recorded)
        )
    };
    format!("{rounds}; {first}; {peak}; {compactions}")
}

/// The three tool-call columns of a run: total calls, `file_read/search`, and
/// `poll/wait/ci_watch`. A dash when the run has no recorded tool calls.
fn run_tool_call_cells(run: &boss_protocol::RunUsageRow) -> [String; 3] {
    let Some(tools) = &run.tool_calls else {
        return [NO_FIGURE.to_owned(), NO_FIGURE.to_owned(), NO_FIGURE.to_owned()];
    };
    [
        format_tokens(tools.total_calls()),
        format!("{}/{}", tools.file_read.calls, tools.search.calls),
        format!("{}/{}/{}", tools.poll.calls, tools.wait.calls, tools.ci_watch.calls),
    ]
}

/// The three tool-call columns of a task or execution node: per-run averages
/// over runs that recorded tool calls. A dash when none did.
fn node_tool_call_cells(stats: &boss_protocol::ToolCallStats) -> [String; 3] {
    if stats.runs_with_tool_calls == 0 {
        return [NO_FIGURE.to_owned(), NO_FIGURE.to_owned(), NO_FIGURE.to_owned()];
    }
    let avg = |value: Option<f64>| format!("{:.1}", value.unwrap_or(0.0));
    [
        format!("{}/run", avg(stats.calls_per_run)),
        format!(
            "{}/{}",
            avg(stats.file_read.calls_per_run),
            avg(stats.search.calls_per_run)
        ),
        format!(
            "{}/{}/{}",
            avg(stats.poll.calls_per_run),
            avg(stats.wait.calls_per_run),
            avg(stats.ci_watch.calls_per_run)
        ),
    ]
}

fn format_bytes_per_run(bytes: f64) -> String {
    if bytes < 1024.0 {
        format!("{} B", bytes.round() as i64)
    } else if bytes < 1_048_576.0 {
        format!("{:.1} KB", bytes / 1024.0)
    } else {
        format!("{:.1} MB", bytes / 1_048_576.0)
    }
}

fn format_ms_as_secs(ms: f64) -> String {
    format!("{:.1}s", ms / 1_000.0)
}

/// One line of tool-call class statistics for a total or a group: per-run call
/// averages and first-written result byte averages for every class, poll
/// requested yield and wall-clock gap averages when observed, and an explicit
/// approximate marker whenever shell commands contributed.
fn format_tool_call_stats(stats: &boss_protocol::ToolCallStats) -> String {
    if stats.runs_with_tool_calls == 0 {
        return "unknown".to_owned();
    }
    let runs = |count: u32| format!("{count} run{}", if count == 1 { "" } else { "s" });
    let classes = [
        ("read", stats.file_read),
        ("search", stats.search),
        ("edit", stats.edit),
        ("build/test", stats.build_or_test),
        ("poll", stats.poll),
        ("wait", stats.wait),
        ("ci_watch", stats.ci_watch),
        ("other", stats.other),
    ];
    let class_parts: Vec<String> = classes
        .into_iter()
        .map(|(label, avg)| {
            format!(
                "{label} {:.1} [{}]",
                avg.calls_per_run.unwrap_or(0.0),
                format_bytes_per_run(avg.result_bytes_per_run.unwrap_or(0.0)),
            )
        })
        .collect();
    let mut extras = Vec::new();
    if stats.poll.calls > 0 || stats.runs_with_poll_yield > 0 || stats.runs_with_poll_wall_gap > 0 {
        let yield_part = match stats.poll_requested_yield_ms_per_run {
            Some(ms) => format!(
                "poll yield {}/run ({})",
                format_ms_as_secs(ms),
                runs(stats.runs_with_poll_yield)
            ),
            None => "poll yield unknown".to_owned(),
        };
        let wall_part = match stats.poll_wall_gap_ms_per_run {
            Some(ms) => format!(
                "wall gap {}/run ({})",
                format_ms_as_secs(ms),
                runs(stats.runs_with_poll_wall_gap)
            ),
            None => "wall gap unknown".to_owned(),
        };
        extras.push(format!("{yield_part}, {wall_part}"));
    }
    if stats.shell_classes_approximate {
        extras.push("shell classes approx".to_owned());
    }
    let suffix = if extras.is_empty() {
        String::new()
    } else {
        format!("; {}", extras.join("; "))
    };
    format!(
        "{:.1}/run over {} ({}{suffix})",
        stats.calls_per_run.unwrap_or(0.0),
        runs(stats.runs_with_tool_calls),
        class_parts.join(", "),
    )
}

fn print_runs_list_report(report: &RunsListReport, tz: &DisplayTz) {
    match (report.since_epoch_s, report.until_epoch_s) {
        (Some(since), Some(until)) => println!(
            "Runs from {} to {} ({})",
            format_epoch(since, tz),
            format_epoch(until, tz),
            tz.label,
        ),
        _ => println!(
            "Runs (generated {} {})",
            format_epoch(report.generated_at_epoch_s, tz),
            tz.label,
        ),
    }
    if report.rows.is_empty() {
        println!();
        println!("  No matching runs.");
        return;
    }
    println!();
    let mut table = new_dynamic_table(vec![
        "WORK ITEM",
        "KIND",
        "DRIVER",
        "MODEL",
        "STATUS",
        "STARTED",
        "FINISHED",
        "TOKENS",
    ]);
    for row in &report.rows {
        let label = boss_protocol::short_id_label(row.short_id).unwrap_or_else(|| row.work_item_id.clone());
        let identity = format!("{label}: {}", row.name);
        let started = row
            .started_at_epoch_s
            .map(|e| format_epoch(e, tz))
            .unwrap_or_else(|| "—".to_owned());
        let finished = row
            .finished_at_epoch_s
            .map(|e| format_epoch(e, tz))
            .unwrap_or_else(|| "—".to_owned());
        let tokens = if !row.tokens_measured {
            "unmeasured".to_owned()
        } else {
            format_token_total(row.total_tokens.unwrap_or(0), row.tokens_partial)
        };
        table.add_row(vec![
            identity,
            row.kind.clone(),
            row.driver.clone().unwrap_or_else(|| "—".to_owned()),
            row.model.clone().unwrap_or_else(|| "—".to_owned()),
            row.status.clone(),
            started,
            finished,
            tokens,
        ]);
    }
    print_table(table);
    if report.truncated
        && let Some(limit) = report.limit
    {
        println!();
        println!("  (truncated to {limit} — more matching runs exist)");
    }
}

fn format_optional_tokens(value: Option<i64>) -> String {
    value.map(format_tokens).unwrap_or_else(|| "unknown".into())
}

fn format_token_total(value: i64, partial: bool) -> String {
    let total = format_tokens(value);
    if partial { format!("{total} (partial)") } else { total }
}

fn format_measurement_tokens(value: &CostMeasurement) -> String {
    if value.runs_measured == 0 && value.runs_unmeasured > 0 {
        "unknown".into()
    } else {
        let mut text = format_token_total(value.total_tokens, value.tokens_partial);
        if value.contains_gross {
            text.push_str(" (gross)");
        }
        text
    }
}

fn format_optional_average(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.2}"))
        .unwrap_or_else(|| "unknown".into())
}

// ── `boss cost experiment` ────────────────────────────────────────────

/// The experiment listing and the outcomes of one experiment (or of every
/// family), as the lines `boss cost experiment` prints.
fn experiment_outcome_lines(report: &boss_protocol::ExperimentOutcomesReport, tz: &DisplayTz) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "Token experiments (master switch `token_experiments` is {})",
        if report.master_switch_on {
            "on"
        } else {
            "off: every experiment is off"
        }
    ));
    if report.experiments.is_empty() {
        lines.push("  No experiments are registered.".to_owned());
    }
    let key_width = report
        .experiments
        .iter()
        .map(|entry| entry.key.len())
        .max()
        .unwrap_or(0);
    for entry in &report.experiments {
        let state = entry.state_label();
        let lane = entry
            .lane
            .as_deref()
            .map(|lane| format!("lane {lane}"))
            .unwrap_or_else(|| "no lane".to_owned());
        let split = if entry.splits { "splits" } else { "no split" };
        let scope = if entry.applicable_drivers.is_empty() {
            String::new()
        } else {
            format!(", drivers: {}", entry.applicable_drivers.join(", "))
        };
        lines.push(format!(
            "  {:<key_width$}  {state}  ({lane}, {split}{scope})",
            entry.key
        ));
    }

    let outcomes = &report.outcomes;
    lines.push(String::new());
    match &outcomes.experiment {
        Some(key) => lines.push(format!("Outcomes of {key}:")),
        None => lines.push("Outcomes of every PR family:".to_owned()),
    }
    if !outcomes.applicable_drivers.is_empty() {
        lines.push(format!(
            "  Applicable drivers: {}",
            outcomes.applicable_drivers.join(", ")
        ));
    }
    match (outcomes.since_epoch_s, outcomes.until_epoch_s) {
        (Some(since), Some(until)) => {
            lines.push(format!(
                "  Window: {} .. {}",
                format_epoch(since, tz),
                format_epoch(until, tz)
            ));
        }
        (Some(since), None) => {
            lines.push(format!("  Window: since {}", format_epoch(since, tz)));
        }
        (None, Some(until)) => {
            lines.push(format!("  Window: until {}", format_epoch(until, tz)));
        }
        (None, None) => {}
    }
    for arm in &outcomes.arms {
        lines.push(format!("  {}", family_outcome_line(&arm.arm, &arm.outcomes)));
        if let Some(stages) = stage_tokens_line(&arm.outcomes) {
            lines.push(format!("    {stages}"));
        }
        for driver in &arm.by_driver {
            lines.push(format!(
                "    first launch on {}",
                family_outcome_line(&driver.driver, &driver.outcomes)
            ));
        }
    }
    if outcomes.experiment.is_some() {
        if outcomes.comparable
            && let Some(deltas) = &outcomes.deltas
        {
            // The experiment's own stage first: a whole-family total hides a
            // real saving in the stage the treatment targets.
            if let Some(stage) = &outcomes.primary_stage {
                lines.push(format!("  {}", primary_stage_delta_line(stage, deltas)));
            }
            lines.push(format!("  {}", experiment_delta_line(deltas)));
            if let Some(stages) = stage_deltas_line(deltas) {
                lines.push(format!("  {stages}"));
            }
        } else if let Some(reason) = &outcomes.not_comparable_reason {
            lines.push(format!("  Not comparable: {reason}."));
        }
        for driver in &outcomes.by_driver {
            if driver.comparable
                && let Some(deltas) = &driver.deltas
            {
                lines.push(format!(
                    "    first launch on {}: {}",
                    driver.driver,
                    experiment_delta_line(deltas)
                ));
            } else if let Some(reason) = &driver.not_comparable_reason {
                lines.push(format!(
                    "    first launch on {}: Not comparable: {reason}.",
                    driver.driver
                ));
            }
        }
        lines.push(format!(
            "  Left out: {} mixed {}, {} stopped {}, {} not enrolled, {} not applicable, {} not recorded.",
            outcomes.mixed_families,
            if outcomes.mixed_families == 1 {
                "family"
            } else {
                "families"
            },
            outcomes.stopped_families,
            if outcomes.stopped_families == 1 {
                "family"
            } else {
                "families"
            },
            outcomes.not_enrolled_families,
            outcomes.not_applicable_families,
            outcomes.not_recorded_families,
        ));
    }
    lines.extend(outcomes.notes.iter().map(|note| format!("  {note}")));
    lines
}

fn format_tokens_per_merged(value: Option<f64>, unmeasured: u64) -> String {
    let tokens = value
        .map(|tokens| format_tokens(tokens.round() as i64))
        .unwrap_or_else(|| "unknown".to_owned());
    if unmeasured == 0 {
        tokens
    } else {
        format!("{tokens} ({unmeasured} merged unmeasured)")
    }
}

fn family_outcome_line(label: &str, metrics: &boss_protocol::FamilyOutcomeMetrics) -> String {
    let tokens = format_tokens_per_merged(
        metrics.tokens_per_merged_family,
        metrics.merged_families_tokens_unmeasured,
    );
    let output_tokens = format_tokens_per_merged(
        metrics.output_tokens_per_merged_family,
        metrics.merged_families_output_tokens_unmeasured,
    );
    let cache_read_tokens = format_tokens_per_merged(
        metrics.cache_read_tokens_per_merged_family,
        metrics.merged_families_cache_read_tokens_unmeasured,
    );
    format!(
        "{label}: {} families, {} merged ({}); first CI passes {}/{} ({}); CI-fix loops/family {} (median {}); median time to merge {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; post-merge follow-ups/merged PR {}; tokens/merged family {tokens} (median {}, trimmed mean {}); output tokens/merged family {output_tokens}; cache-read tokens/merged family {cache_read_tokens}",
        metrics.families,
        metrics.merged_families,
        format_optional_share(metrics.merge_rate),
        metrics.first_attempt_ci_passes,
        metrics.ci_observed_families,
        format_optional_share(metrics.first_attempt_ci_pass_rate),
        format_optional_average(metrics.ci_fix_loops_per_family),
        format_optional_average(metrics.median_ci_fix_loops_per_family),
        format_optional_duration_secs(metrics.median_time_to_merge_secs),
        format_optional_average(metrics.revisions_per_family),
        format_optional_average(metrics.revisions_per_merged_pr),
        format_optional_average(metrics.review_batches_per_pr),
        format_optional_average(metrics.review_findings_per_pr),
        format_optional_average(metrics.post_merge_followups_per_merged_pr),
        format_optional_tokens_f64(metrics.median_tokens_per_merged_family),
        format_optional_tokens_f64(metrics.trimmed_mean_tokens_per_merged_family),
    )
}

fn format_optional_tokens_f64(value: Option<f64>) -> String {
    value
        .map(|tokens| format_tokens(tokens.round() as i64))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Mean tokens per merged family by pipeline stage; they add up to the mean.
fn stage_tokens_line(metrics: &boss_protocol::FamilyOutcomeMetrics) -> Option<String> {
    if metrics.stage_tokens.is_empty() {
        return None;
    }
    let stages: Vec<String> = metrics
        .stage_tokens
        .iter()
        .map(|stage| {
            format!(
                "{} {} (median {})",
                stage.stage,
                format_optional_tokens_f64(stage.mean_tokens_per_merged_family),
                format_optional_tokens_f64(stage.median_tokens_per_merged_family),
            )
        })
        .collect();
    Some(format!("tokens/merged family by stage: {}", stages.join("; ")))
}

fn primary_stage_delta_line(stage: &str, deltas: &boss_protocol::ExperimentOutcomeDeltas) -> String {
    match deltas.stage_tokens.iter().find(|entry| entry.stage == stage) {
        Some(entry) => format!(
            "Primary stage {stage} (treatment - control): tokens/merged family {} (median {})",
            format_optional_signed_tokens(entry.mean_tokens_per_merged_family),
            format_optional_signed_tokens(entry.median_tokens_per_merged_family),
        ),
        None => format!(
            "Primary stage {stage} (treatment - control): no run in this stage up to the merge in either arm (see `boss cost rows` for stages that run after it)"
        ),
    }
}

fn stage_deltas_line(deltas: &boss_protocol::ExperimentOutcomeDeltas) -> Option<String> {
    if deltas.stage_tokens.is_empty() {
        return None;
    }
    let stages: Vec<String> = deltas
        .stage_tokens
        .iter()
        .map(|stage| {
            format!(
                "{} {} (median {})",
                stage.stage,
                format_optional_signed_tokens(stage.mean_tokens_per_merged_family),
                format_optional_signed_tokens(stage.median_tokens_per_merged_family),
            )
        })
        .collect();
    Some(format!("Delta by stage, tokens/merged family: {}", stages.join("; ")))
}

fn experiment_delta_line(deltas: &boss_protocol::ExperimentOutcomeDeltas) -> String {
    format!(
        "Delta (treatment - control): merge rate {}; first CI {}; CI-fix loops/family {} (median {}); median time to merge {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; post-merge follow-ups/merged PR {}; tokens/merged family {} (median {}, trimmed mean {}); output tokens/merged family {}; cache-read tokens/merged family {}",
        format_optional_pp_delta(deltas.merge_rate),
        format_optional_pp_delta(deltas.first_attempt_ci_pass_rate),
        format_optional_signed_average(deltas.ci_fix_loops_per_family),
        format_optional_signed_average(deltas.median_ci_fix_loops_per_family),
        format_optional_signed_duration_secs(deltas.median_time_to_merge_secs),
        format_optional_signed_average(deltas.revisions_per_family),
        format_optional_signed_average(deltas.revisions_per_merged_pr),
        format_optional_signed_average(deltas.review_batches_per_pr),
        format_optional_signed_average(deltas.review_findings_per_pr),
        format_optional_signed_average(deltas.post_merge_followups_per_merged_pr),
        format_optional_signed_tokens(deltas.tokens_per_merged_family),
        format_optional_signed_tokens(deltas.median_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.trimmed_mean_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.output_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.cache_read_tokens_per_merged_family),
    )
}

fn format_unsigned_duration_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 { format!("{m}m") } else { format!("{m}m {s}s") }
    } else if secs < 86_400 {
        let h = secs / 3_600;
        let m = (secs % 3_600) / 60;
        if m == 0 { format!("{h}h") } else { format!("{h}h {m}m") }
    } else {
        let d = secs / 86_400;
        let h = (secs % 86_400) / 3_600;
        if h == 0 { format!("{d}d") } else { format!("{d}d {h}h") }
    }
}

fn format_optional_duration_secs(value: Option<f64>) -> String {
    match value {
        Some(secs) if secs >= 0.0 => format_unsigned_duration_secs(secs.round() as u64),
        _ => "unknown".to_owned(),
    }
}

fn format_optional_signed_duration_secs(value: Option<f64>) -> String {
    match value {
        Some(secs) => {
            let rounded = secs.round() as i64;
            if rounded == 0 {
                "0s".to_owned()
            } else {
                let sign = if rounded > 0 { "+" } else { "-" };
                format!("{sign}{}", format_unsigned_duration_secs(rounded.unsigned_abs()))
            }
        }
        None => "unknown".to_owned(),
    }
}

fn format_optional_pp_delta(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{:+.1}pp", v * 100.0),
        None => "unknown".to_owned(),
    }
}

fn format_optional_signed_average(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v:+.2}"),
        None => "unknown".to_owned(),
    }
}

fn format_optional_signed_tokens(value: Option<f64>) -> String {
    match value {
        Some(v) => {
            let rounded = v.round() as i64;
            if rounded > 0 {
                format!("+{}", format_tokens(rounded))
            } else {
                format_tokens(rounded)
            }
        }
        None => "unknown".to_owned(),
    }
}

// ── `boss cost series` ────────────────────────────────────────────────

fn format_bucket_width(width: boss_protocol::UsageBucketWidth) -> &'static str {
    match width {
        boss_protocol::UsageBucketWidth::Hour => "hour (3,600s)",
        boss_protocol::UsageBucketWidth::Day => "day (86,400s)",
        boss_protocol::UsageBucketWidth::Week => "week (604,800s)",
        boss_protocol::UsageBucketWidth::Month => "month (UTC calendar)",
    }
}

fn format_optional_ratio(value: Option<f64>) -> String {
    match value {
        Some(v) => format_tokens(v.round() as i64),
        None => "—".to_owned(),
    }
}

fn format_optional_share(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "—".to_owned(),
    }
}

fn series_table_rows(report: &boss_protocol::TokenUsageSeriesReport, usd: bool, tz: &DisplayTz) -> Vec<Vec<String>> {
    let grouped = report.group_by.is_some();
    let mut rows = Vec::new();
    for bucket in &report.buckets {
        let stamp = format_epoch(bucket.start_epoch_s, tz);
        for cell in &bucket.cells {
            let tokens = if cell.measurement.runs_total == 0 {
                "—".to_owned()
            } else {
                format_measurement_tokens(&cell.measurement)
            };
            let mut row = vec![stamp.clone()];
            if grouped {
                let label = report
                    .group_labels
                    .get(&cell.group)
                    .cloned()
                    .unwrap_or_else(|| cell.group.clone());
                row.push(label);
            }
            row.extend([
                tokens,
                format!("{}/{}", cell.measurement.runs_measured, cell.measurement.runs_total),
                cell.executions_completed.to_string(),
                cell.tasks_completed.to_string(),
                cell.distinct_prs.to_string(),
                format_optional_ratio(cell.ratios.tokens_per_run),
                format_optional_ratio(cell.ratios.tokens_per_completed_execution),
                format_optional_ratio(cell.ratios.tokens_per_active_hour),
                format_optional_ratio(cell.ratios.tokens_per_completed_task),
                format_optional_ratio(cell.ratios.tokens_per_pr),
            ]);
            if grouped {
                row.push(format_optional_share(cell.share_of_bucket_total_tokens));
            }
            if usd {
                let cell_usd = match cell.measurement.estimated_usd {
                    Some(v) if cell.measurement.estimated_usd_partial => {
                        format!("{} (partial)", format_usd_estimate(v))
                    }
                    Some(v) => format_usd_estimate(v),
                    None => "—".to_owned(),
                };
                row.push(cell_usd);
            }
            rows.push(row);
        }
    }
    rows
}

fn print_usage_series_report(report: &boss_protocol::TokenUsageSeriesReport, usd: bool, tz: &DisplayTz) {
    println!(
        "Token usage series from {} to {} ({}), bucket {}",
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        tz.label,
        format_bucket_width(report.bucket_width),
    );
    if !tz.utc {
        println!("  Bucket starts are UTC-aligned (week = Monday, month = calendar month).");
    }
    if let Some(dim) = report.group_by {
        println!("  Grouped by {dim}.");
    }
    if report.spans_capture_boundary {
        println!();
        println!(
            "  WARNING: this window starts before per-run token capture began ({}). Runs before that \
             instant have no recorded tokens — buckets before that point are a FLOOR, not a complete total.",
            format_epoch(report.capture_start_epoch_s, tz),
        );
    }
    println!();
    if let Some(data_from) = report.coverage.data_from_epoch_s {
        println!("  Data from: {}", format_epoch(data_from, tz));
    } else {
        println!("  Data from: none (no facts in window)");
    }
    if let Some(dim_from) = report.coverage.dimension_from_epoch_s {
        println!("  Dimension from: {}", format_epoch(dim_from, tz));
    }
    if !report.coverage.by_caveat.is_empty() {
        let counted: Vec<String> = report
            .coverage
            .by_caveat
            .iter()
            .map(|caveat| format!("{} ×{}", caveat.code, caveat.runs))
            .collect();
        println!("  Caveats: {}", counted.join(", "));
    }
    for note in &report.coverage.notes {
        if let Some(epoch_s) = note.epoch_s {
            println!(
                "  NOTE ({} @ {}): {}",
                note.code,
                format_epoch(epoch_s, tz),
                note.detail
            );
        } else {
            println!("  NOTE ({}): {}", note.code, note.detail);
        }
    }
    print_observed_experiments(&report.observed_experiments);
    print_pricing_gaps(&report.pricing_gaps);

    let rows = series_table_rows(report, usd, tz);
    println!();
    if rows.is_empty() {
        println!("  (no buckets with facts in this window)");
        return;
    }
    let grouped = report.group_by.is_some();
    let mut headers = vec!["BUCKET"];
    if grouped {
        headers.push("GROUP");
    }
    headers.extend([
        "TOKENS", "RUNS", "EXECS", "TASKS", "PRS", "TOK/RUN", "TOK/EXEC", "TOK/HR", "TOK/TASK", "TOK/PR",
    ]);
    if grouped {
        headers.push("SHARE");
    }
    if usd {
        headers.push("USD (EST)");
    }
    let mut table = new_dynamic_table(headers);
    for row in rows {
        table.add_row(row);
    }
    print_table(table);
    if usd {
        println!();
        println!("  USD figures: (ESTIMATE, not billing truth)");
    }
}

#[cfg(test)]
#[path = "cost_cmds_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cost_cmds_coordinator_tests.rs"]
mod coordinator_tests;
