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
mod tests {
    use super::*;

    #[test]
    fn parse_epoch_bound_accepts_relative_durations_case_insensitively() {
        let now = 2_000_000_000;
        assert_eq!(parse_epoch_bound("7d", now).unwrap(), now - 7 * 86_400);
        assert_eq!(parse_epoch_bound("2W", now).unwrap(), now - 2 * 604_800);
        assert_eq!(parse_epoch_bound("24H", now).unwrap(), now - 24 * 3_600);
    }

    #[test]
    fn parse_epoch_bound_accepts_rfc3339() {
        assert_eq!(parse_epoch_bound("2026-07-01T00:00:00Z", 0).unwrap(), 1_782_864_000);
    }

    #[test]
    fn parse_epoch_bound_rejects_unparseable_input() {
        let err = parse_epoch_bound("yesterday-ish", 0).unwrap_err();
        assert!(err.to_string().contains("could not parse"));
    }

    #[test]
    fn resolve_window_rejects_empty_or_reversed_ranges() {
        let err = resolve_window("0h", Some("0h")).unwrap_err();
        assert!(err.to_string().contains("--until must be after --since"));
    }

    #[test]
    fn experiment_and_pipeline_dimensions_parse_in_cli_requests() {
        use clap::Parser;
        #[derive(Parser)]
        struct Rows {
            #[command(flatten)]
            args: CostRowsArgs,
        }
        let rows = Rows::try_parse_from([
            "rows",
            "--since",
            "14d",
            "--experiment",
            "batched_search",
            "--group-by",
            "experiment_arm,pipeline_stage",
            "--filter",
            "pipeline_stage=ci_fix_revision",
            "--filter",
            "experiment_arm=treatment,control",
        ])
        .unwrap();
        assert_eq!(rows.args.experiment.as_deref(), Some("batched_search"));
        assert_eq!(
            rows.args.group_by,
            vec![
                boss_protocol::UsageDimension::ExperimentArm,
                boss_protocol::UsageDimension::PipelineStage
            ]
        );
        assert_eq!(rows.args.filters[1].values, ["treatment", "control"]);
        #[derive(Parser)]
        struct Series {
            #[command(flatten)]
            args: CostSeriesArgs,
        }
        let series = Series::try_parse_from([
            "series",
            "--since",
            "14d",
            "--experiment",
            "batched_search",
            "--group-by",
            "experiment_arm",
        ])
        .unwrap();
        assert_eq!(series.args.experiment.as_deref(), Some("batched_search"));
        assert_eq!(series.args.group_by, Some(boss_protocol::UsageDimension::ExperimentArm));
        let set = parse_usage_filter(r#"experiment_arm={"zeta":"control","alpha":"treatment"}"#).unwrap();
        assert_eq!(set.values, [r#"{"alpha":"treatment","zeta":"control"}"#]);

        let by_end_reason = Rows::try_parse_from([
            "rows",
            "--since",
            "7d",
            "--group-by",
            "end_reason",
            "--filter",
            "end_reason=failed:declared_blocked,orphaned:stale_worker_reconcile",
        ])
        .unwrap();
        assert_eq!(
            by_end_reason.args.group_by,
            vec![boss_protocol::UsageDimension::EndReason]
        );
        assert_eq!(
            by_end_reason.args.filters[0].dimension,
            boss_protocol::UsageDimension::EndReason
        );
        assert_eq!(
            by_end_reason.args.filters[0].values,
            ["failed:declared_blocked", "orphaned:stale_worker_reconcile"]
        );
    }

    #[test]
    fn parse_usage_filter_accepts_dimension_and_values() {
        let filter = parse_usage_filter("driver=claude, codex").unwrap();
        assert_eq!(filter.dimension, boss_protocol::UsageDimension::Driver);
        assert_eq!(filter.values, ["claude", "codex"]);
        assert!(parse_usage_filter("driver").unwrap_err().contains("DIMENSION=VALUE"));
        assert!(
            parse_usage_filter("driver=")
                .unwrap_err()
                .contains("at least one value")
        );
        assert!(
            parse_usage_filter("flavour=x")
                .unwrap_err()
                .contains("unknown usage dimension")
        );
    }

    fn measurement(runs_total: u32, runs_measured: u32, total_tokens: i64) -> CostMeasurement {
        CostMeasurement::builder()
            .agent_active_ms(0)
            .estimated_usd_partial(false)
            .runs_measured(runs_measured)
            .runs_total(runs_total)
            .runs_unmeasured(runs_total - runs_measured)
            .runs_zero(0)
            .total_tokens(total_tokens)
            .maybe_input_tokens((runs_measured > 0).then_some(total_tokens))
            .build()
    }

    fn usage_run(
        id: &str,
        coverage: boss_protocol::RunCoverage,
        total: Option<i64>,
        caveat: &str,
    ) -> boss_protocol::RunUsageRow {
        boss_protocol::RunUsageRow::builder()
            .run_id(id)
            .coverage(coverage)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .caveats(vec![boss_protocol::UsageCaveat {
                code: caveat.to_owned(),
                detail: None,
            }])
            .maybe_total_tokens(total)
            .build()
    }

    fn usage_execution(
        runs: Vec<boss_protocol::RunUsageRow>,
        driver: Option<&str>,
    ) -> boss_protocol::ExecutionUsageNode {
        boss_protocol::ExecutionUsageNode::builder()
            .execution_id("exec_1")
            .work_item_id("task_1")
            .created_at_epoch_s(1)
            .driver_source(boss_protocol::DriverSource::LaunchTuple)
            .kind("chore_implementation")
            .measurement(measurement(runs.len() as u32, 1, 40))
            .spend_class(boss_protocol::SpendClass::Implementation)
            .status("completed")
            .runs(runs)
            .maybe_driver(driver.map(str::to_owned))
            .build()
    }

    fn usage_task(
        id: &str,
        short_id: i64,
        revisions: Vec<boss_protocol::TaskUsageNode>,
    ) -> boss_protocol::TaskUsageNode {
        let chain = !revisions.is_empty();
        boss_protocol::TaskUsageNode::builder()
            .task_id(id)
            .chain_root_id(id)
            .direct(measurement(2, 1, 40))
            .is_chain_root(true)
            .kind("chore")
            .name("Fix cursor flicker")
            .product_id("prod_1")
            .runs_outside_window(3)
            .status("done")
            .executions(vec![usage_execution(
                vec![
                    usage_run(
                        "run_known",
                        boss_protocol::RunCoverage::Partial,
                        Some(40),
                        "tokens_partial",
                    ),
                    usage_run(
                        "run_unknown",
                        boss_protocol::RunCoverage::Unmeasured,
                        None,
                        "pre_capture",
                    ),
                ],
                None,
            )])
            .revisions(revisions)
            .maybe_inclusive(chain.then(|| measurement(3, 2, 70)))
            .short_id(short_id)
            .build()
    }

    #[test]
    fn usage_rows_show_unknown_never_zero_and_the_chain_total_beside_direct() {
        let revision = usage_task("task_rev", 8, Vec::new());
        let root = usage_task("task_root", 7, vec![revision]);
        let rows = usage_tree_rows(&[root], &[], UsageDepth::Run, false);
        let cells: Vec<String> = rows.iter().map(|row| row.join(" | ")).collect();

        // Task row: direct tokens, the chain's inclusive total, and the runs outside the window.
        assert!(
            cells[0].contains("40") && cells[0].contains("(70 incl. revisions)"),
            "{}",
            cells[0]
        );
        assert!(cells[0].contains("1/2 (+3 outside window)"), "{}", cells[0]);
        // The execution has no recorded driver: it says so rather than guessing.
        assert!(cells[1].contains("not recorded"), "{}", cells[1]);
        // A partial run's total is a floor; an unmeasured run is unknown and never 0.
        assert!(
            cells[2].contains("40 (partial)") && cells[2].contains("tokens_partial"),
            "{}",
            cells[2]
        );
        assert!(
            cells[3].contains("unknown") && cells[3].contains("pre_capture"),
            "{}",
            cells[3]
        );
        assert!(!cells[3].contains("| 0 |"), "{}", cells[3]);
        // The revision nests under its root.
        assert!(cells[4].contains("↳") && cells[4].contains("T8"), "{}", cells[4]);
    }

    #[test]
    fn a_chain_root_with_no_runs_of_its_own_prints_a_dash_not_zero() {
        let mut root = usage_task("task_root", 7, vec![usage_task("task_rev", 8, Vec::new())]);
        root.direct = measurement(0, 0, 0);
        root.executions.clear();
        let rows = usage_tree_rows(&[root], &[], UsageDepth::Task, false);
        assert!(
            rows[0][5].starts_with("—") && rows[0][5].contains("incl. revisions"),
            "{:?}",
            rows[0]
        );
    }

    #[test]
    fn usage_rows_stop_at_the_requested_depth_and_label_taskless_executions() {
        let taskless = usage_execution(
            vec![usage_run(
                "run_guide",
                boss_protocol::RunCoverage::Measured,
                Some(5),
                "gross_input",
            )],
            Some("codex"),
        );
        let at_task = usage_tree_rows(&[usage_task("task_a", 1, Vec::new())], &[], UsageDepth::Task, false);
        assert_eq!(at_task.len(), 1);
        let at_execution = usage_tree_rows(
            &[usage_task("task_a", 1, Vec::new())],
            std::slice::from_ref(&taskless),
            UsageDepth::Execution,
            false,
        );
        assert_eq!(
            at_execution.len(),
            4,
            "task, its execution, the no-task header, that execution"
        );
        assert!(
            at_execution[2][0].starts_with("(no task) task_1"),
            "{:?}",
            at_execution[2]
        );
        assert!(!at_execution.iter().any(|row| row[0].contains("run ")));

        let mut coord_exec = usage_execution(
            vec![usage_run(
                "coord_run_1",
                boss_protocol::RunCoverage::Measured,
                Some(50),
                "estimate_only",
            )],
            Some("claude"),
        );
        coord_exec.execution_id = "coord_sess_abcd1234-5678-90ab-cdef-1234567890ab".into();
        coord_exec.work_item_id = "coordinator:abcd1234-5678-90ab-cdef-1234567890ab".into();
        coord_exec.kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
        coord_exec.spend_class = boss_protocol::SpendClass::Overhead;
        coord_exec.display_label = Some(boss_protocol::coordinator_session_label(&coord_exec.execution_id));
        let coord_rows = usage_tree_rows(&[], &[coord_exec], UsageDepth::Execution, false);
        assert_eq!(coord_rows[0][0], "Coordinator session abcd1234");
    }

    #[test]
    fn call_columns_show_each_run_figure_and_a_dash_for_one_the_driver_did_not_expose() {
        let exposed = boss_protocol::RunUsageRow::builder()
            .run_id("run_exposed")
            .coverage(boss_protocol::RunCoverage::Measured)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .rounds(41)
            .peak_context_tokens(173_801)
            .compactions(2)
            .build();
        let hidden = boss_protocol::RunUsageRow::builder()
            .run_id("run_hidden")
            .coverage(boss_protocol::RunCoverage::Partial)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .rounds(3)
            .build();
        let rows = usage_tree_rows(
            &[],
            &[usage_execution(vec![exposed, hidden], Some("claude"))],
            UsageDepth::Run,
            false,
        );
        // [0] is the no-task header, [1] the execution, [2] and [3] the runs.
        assert_eq!(rows[2][7..10], ["41", "173,801", "2"]);
        assert_eq!(
            rows[3][7..10],
            ["3", "—", "—"],
            "a peak or compaction count that was not recorded is a dash, never 0"
        );
    }

    #[test]
    fn coordinator_rows_show_peak_compactions_and_inbound_turns_and_never_a_partial_sum() {
        let summary = |peak, compactions, inbound| boss_protocol::CoordinatorContextSummary {
            peak_context_tokens: peak,
            compactions,
            inbound_turns: inbound,
            sessions: 1,
        };
        assert_eq!(
            coordinator_context_cells(&summary(Some(173_801), Some(3), Some(5))),
            ["max 173,801", "3, 5 inbound"]
        );
        assert_eq!(
            coordinator_context_cells(&summary(None, None, None)),
            ["—", "—, — inbound"],
            "a peak or count unknown for any slice is a dash, never a partial max or sum"
        );
        assert_eq!(
            coordinator_context_cells(&summary(None, Some(2), Some(4))),
            ["—", "2, 4 inbound"],
            "an unknown peak renders as a dash even when counts are known"
        );
        let slice = boss_protocol::RunUsageRow::builder()
            .run_id("slice")
            .coverage(boss_protocol::RunCoverage::Measured)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .compactions(2)
            .inbound_turns(5)
            .build();
        assert_eq!(run_call_cells(&slice)[2], "2, 5 inbound");
    }

    #[test]
    fn coordinator_sessions_print_a_per_utc_day_line() {
        let mut coord_exec = usage_execution(
            vec![usage_run(
                "coord_run_1",
                boss_protocol::RunCoverage::Measured,
                Some(50),
                "estimate_only",
            )],
            Some("claude"),
        );
        coord_exec.kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
        coord_exec.spend_class = boss_protocol::SpendClass::Overhead;
        coord_exec.coordinator_context = Some(boss_protocol::CoordinatorContextSummary {
            peak_context_tokens: Some(173_801),
            compactions: Some(3),
            inbound_turns: Some(5),
            sessions: 1,
        });
        coord_exec.coordinator_days = vec![
            boss_protocol::CoordinatorDayUsage::builder()
                .day_start_epoch_s(1_790_035_200)
                .peak_context_tokens(173_801)
                .compactions(1)
                .inbound_turns(2)
                .build(),
        ];
        let rows = usage_tree_rows(&[], &[coord_exec], UsageDepth::Execution, false);
        let day = rows
            .iter()
            .find(|row| row[0].contains("day 2026-09-22 UTC"))
            .expect("a per-UTC-day line under the coordinator session");
        assert_eq!(day[8], "max 173,801");
        assert_eq!(day[9], "1, 2 inbound");
    }

    #[test]
    fn node_call_columns_average_rounds_and_count_compacted_runs_over_those_that_record_them() {
        let calls = boss_protocol::CallStats::builder()
            .runs_with_rounds(4)
            .rounds(52)
            .rounds_per_run(13.0)
            .max_peak_context(220_000)
            .runs_with_compactions_recorded(3)
            .runs_compacted(1)
            .build();
        assert_eq!(node_call_cells(&calls), ["13.0/run", "max 220,000", "1/3 runs"]);
        assert_eq!(
            node_call_cells(&boss_protocol::CallStats::default()),
            ["—", "—", "—"],
            "no run recorded anything: dashes, not zeros"
        );
    }

    #[test]
    fn call_stats_line_names_the_runs_each_figure_is_over_and_says_unknown_for_the_rest() {
        let calls = boss_protocol::CallStats::builder()
            .runs_with_rounds(4)
            .rounds(52)
            .rounds_per_run(13.0)
            .tokens_per_round(47_213.4)
            .runs_with_first_call_context(2)
            .median_first_call_context(24_500.0)
            .runs_with_peak_context(3)
            .median_peak_context(180_000.0)
            .max_peak_context(220_000)
            .runs_with_compactions_recorded(3)
            .runs_compacted(1)
            .build();
        assert_eq!(
            format_call_stats(&calls),
            "52 rounds over 4 runs (13.0/run), 47,213 tokens/round; \
             first-call context median 24,500 (2 runs); \
             peak context median 180,000, max 220,000 (3 runs); 1 of 3 runs compacted"
        );
        assert_eq!(
            format_call_stats(&boss_protocol::CallStats::default()),
            "rounds unknown; first-call context unknown; peak context unknown; compactions unknown"
        );
    }

    #[test]
    fn tool_call_columns_show_run_counts_node_averages_and_dashes_for_null() {
        use boss_protocol::{RunToolCalls, ToolCallClassAverage, ToolCallClassSummary, ToolCallStats};

        let recorded = boss_protocol::RunUsageRow::builder()
            .run_id("run_with_tools")
            .coverage(boss_protocol::RunCoverage::Measured)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .tool_calls(
                RunToolCalls::builder()
                    .file_read(ToolCallClassSummary {
                        calls: 12,
                        result_bytes: 20_480,
                    })
                    .search(ToolCallClassSummary {
                        calls: 5,
                        result_bytes: 4_096,
                    })
                    .poll(ToolCallClassSummary {
                        calls: 3,
                        result_bytes: 900,
                    })
                    .wait(ToolCallClassSummary {
                        calls: 1,
                        result_bytes: 0,
                    })
                    .ci_watch(ToolCallClassSummary {
                        calls: 2,
                        result_bytes: 1_200,
                    })
                    .build(),
            )
            .build();
        let unrecorded = boss_protocol::RunUsageRow::builder()
            .run_id("run_without_tools")
            .coverage(boss_protocol::RunCoverage::Partial)
            .created_at_epoch_s(1)
            .host_id("local")
            .input_convention(boss_protocol::InputConvention::Net)
            .status("completed")
            .build();
        let rows = usage_tree_rows(
            &[],
            &[usage_execution(vec![recorded, unrecorded], Some("claude"))],
            UsageDepth::Run,
            false,
        );
        assert_eq!(rows[2][10..13], ["23", "12/5", "3/1/2"]);
        assert_eq!(
            rows[3][10..13],
            ["—", "—", "—"],
            "unrecorded tool calls print as dashes, never 0"
        );

        let stats = ToolCallStats::builder()
            .runs_with_tool_calls(2)
            .calls_per_run(11.5)
            .file_read(ToolCallClassAverage {
                calls: 12,
                calls_per_run: Some(6.0),
                result_bytes: 20_480,
                result_bytes_per_run: Some(10_240.0),
            })
            .search(ToolCallClassAverage {
                calls: 5,
                calls_per_run: Some(2.5),
                result_bytes: 4_096,
                result_bytes_per_run: Some(2_048.0),
            })
            .poll(ToolCallClassAverage {
                calls: 3,
                calls_per_run: Some(1.5),
                result_bytes: 900,
                result_bytes_per_run: Some(450.0),
            })
            .wait(ToolCallClassAverage {
                calls: 1,
                calls_per_run: Some(0.5),
                result_bytes: 0,
                result_bytes_per_run: Some(0.0),
            })
            .ci_watch(ToolCallClassAverage {
                calls: 2,
                calls_per_run: Some(1.0),
                result_bytes: 1_200,
                result_bytes_per_run: Some(600.0),
            })
            .runs_with_poll_yield(1)
            .poll_requested_yield_ms(90_000)
            .poll_requested_yield_ms_per_run(90_000.0)
            .runs_with_poll_wall_gap(1)
            .poll_wall_gap_ms(32_500)
            .poll_wall_gap_ms_per_run(32_500.0)
            .shell_classes_approximate(true)
            .build();
        assert_eq!(node_tool_call_cells(&stats), ["11.5/run", "6.0/2.5", "1.5/0.5/1.0"]);
        assert_eq!(node_tool_call_cells(&ToolCallStats::default()), ["—", "—", "—"]);

        let line = format_tool_call_stats(&stats);
        assert!(line.starts_with("11.5/run over 2 runs ("), "{line}");
        assert!(line.contains("read 6.0 [10.0 KB]"), "{line}");
        assert!(
            line.contains("poll yield 90.0s/run (1 run), wall gap 32.5s/run (1 run)"),
            "{line}"
        );
        assert!(line.contains("shell classes approx"), "{line}");
        assert_eq!(format_tool_call_stats(&ToolCallStats::default()), "unknown");
    }

    #[test]
    fn a_tiny_priced_run_never_prints_as_zero_dollars() {
        assert_eq!(format_usd_estimate(0.0018), "<$0.01");
        assert_eq!(format_usd_estimate(0.0), "$0.00", "only a priced zero prints as zero");
        assert_eq!(format_usd_estimate(15.54366), "$15.54");
    }

    #[test]
    fn usd_summaries_label_unsplit_cache_writes_for_task_window_and_top() {
        let mut clean = measurement(1, 1, 1_000_000);
        clean.estimated_usd = Some(13.60);
        assert_eq!(
            format_measurement_usd_summary(&clean).as_deref(),
            Some("$13.60 (ESTIMATE, not billing truth)")
        );

        let mut unsplit = measurement(2, 2, 2_000_000);
        unsplit.estimated_usd = Some(23.60);
        unsplit.unsplit_cache_write_runs = 1;
        assert_eq!(
            format_measurement_usd_summary(&unsplit).as_deref(),
            Some("$23.60, unsplit_cache_write ×1 — priced at single 5m cache-write rate (ESTIMATE, not billing truth)")
        );

        let mut partial_and_unsplit = unsplit.clone();
        partial_and_unsplit.estimated_usd_partial = true;
        assert_eq!(
            format_measurement_usd_summary(&partial_and_unsplit).as_deref(),
            Some(
                "$23.60, PARTIAL — see pricing gaps; unsplit_cache_write ×1 — priced at single 5m cache-write rate (ESTIMATE, not billing truth)"
            )
        );

        let top_row = |estimated_usd: Option<f64>, unsplit_cache_write: bool| {
            boss_protocol::CostTopRow::builder()
                .execution_id("e1")
                .run_id("r1")
                .work_item_id("t1")
                .kind("chore_implementation")
                .name("Test")
                .status("completed")
                .total_tokens(1_000_000)
                .maybe_estimated_usd(estimated_usd)
                .unsplit_cache_write(unsplit_cache_write)
                .build()
        };
        assert_eq!(format_top_row_usd(&top_row(Some(13.60), false)), "$13.60");
        assert_eq!(
            format_top_row_usd(&top_row(Some(10.00), true)),
            "$10.00 (unsplit_cache_write)"
        );
        assert_eq!(format_top_row_usd(&top_row(None, false)), "—");
    }

    #[test]
    fn display_helpers_format_tokens() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(1_000_000), "1,000,000");
        assert_eq!(format_tokens(-1234), "-1,234");
        assert_eq!(format_optional_tokens(None), "unknown");
        assert_eq!(format_optional_tokens(Some(0)), "0");
        assert_eq!(format_token_total(12, true), "12 (partial)");
    }

    #[test]
    fn series_table_renders_unknown_and_missing_ratios_as_dashes_never_zero() {
        let mut partial_m = measurement(2, 2, 3_000);
        partial_m.tokens_partial = true;
        let unmeasured_m = measurement(1, 0, 0);
        let report = boss_protocol::TokenUsageSeriesReport::builder()
            .bucket_secs(86_400)
            .bucket_width(boss_protocol::UsageBucketWidth::Day)
            .capture_start_epoch_s(1_785_144_180)
            .coverage(boss_protocol::UsageSeriesCoverage::builder().build())
            .generated_at_epoch_s(1_790_121_600)
            .since_epoch_s(1_790_035_200)
            .spans_capture_boundary(false)
            .until_epoch_s(1_790_121_600)
            .group_by(boss_protocol::UsageDimension::Driver)
            .groups(vec!["claude".into(), "grok".into()])
            .buckets(vec![boss_protocol::UsageBucket {
                start_epoch_s: 1_790_035_200,
                cells: vec![
                    boss_protocol::UsageCell::builder()
                        .distinct_prs(1)
                        .executions_completed(2)
                        .group("claude")
                        .measurement(partial_m)
                        .ratios(
                            boss_protocol::UsageRatios::builder()
                                .tokens_per_run(1_500.0)
                                .tokens_per_completed_execution(1_500.0)
                                .tokens_per_pr(3_000.0)
                                .build(),
                        )
                        .tasks_completed(0)
                        .tasks_completed_cost(measurement(0, 0, 0))
                        .share_of_bucket_total_tokens(1.0)
                        .build(),
                    boss_protocol::UsageCell::builder()
                        .distinct_prs(0)
                        .executions_completed(0)
                        .group("grok")
                        .measurement(unmeasured_m)
                        .ratios(boss_protocol::UsageRatios::default())
                        .tasks_completed(0)
                        .tasks_completed_cost(measurement(0, 0, 0))
                        .build(),
                ],
            }])
            .build();
        let tz = resolve_display_tz(true);
        let rows = series_table_rows(&report, false, &tz);
        assert_eq!(rows.len(), 2);
        let claude = rows[0].join(" | ");
        assert!(claude.contains("3,000 (partial)"), "{claude}");
        assert!(claude.contains("100.0%"), "{claude}");
        assert!(claude.contains("—"), "missing ratios print as dash: {claude}");
        let grok = rows[1].join(" | ");
        assert!(grok.contains("unknown"), "unmeasured bucket prints unknown: {grok}");
        assert!(
            !grok.contains("| 0.0%"),
            "unmeasured group never gets 0.0% share: {grok}"
        );
    }

    fn outcome_metrics(families: u64, merged: u64, tokens: Option<f64>) -> boss_protocol::FamilyOutcomeMetrics {
        boss_protocol::FamilyOutcomeMetrics::builder()
            .families(families)
            .merged_families(merged)
            .maybe_merge_rate((families > 0).then(|| merged as f64 / families as f64))
            .ci_observed_families(families)
            .first_attempt_ci_passes(families / 2)
            .ci_fix_loops(families)
            .revisions_before_merge(0)
            .revisions(families * 2)
            .review_batches(0)
            .review_findings(0)
            .post_merge_followups(0)
            .merged_cost(measurement(0, 0, 0))
            .maybe_first_attempt_ci_pass_rate((families > 0).then_some(0.5))
            .maybe_ci_fix_loops_per_family((families > 0).then_some(1.0))
            .maybe_median_ci_fix_loops_per_family((families > 0).then_some(1.0))
            .maybe_median_time_to_merge_secs((merged > 0).then_some(900.0))
            .maybe_revisions_per_family((families > 0).then_some(2.0))
            .maybe_revisions_per_merged_pr((merged > 0).then_some(1.5))
            .maybe_tokens_per_merged_family(tokens)
            .maybe_median_tokens_per_merged_family(tokens.map(|tokens| tokens / 2.0))
            .maybe_trimmed_mean_tokens_per_merged_family(tokens.map(|tokens| tokens * 0.75))
            .stage_tokens(
                tokens
                    .map(|tokens| {
                        vec![boss_protocol::StageTokens {
                            stage: "filed_work".to_owned(),
                            total_tokens: tokens as u64,
                            mean_tokens_per_merged_family: Some(tokens),
                            median_tokens_per_merged_family: Some(tokens / 2.0),
                        }]
                    })
                    .unwrap_or_default(),
            )
            .merged_families_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
            .maybe_output_tokens_per_merged_family(tokens.map(|t| (t * 0.05).round()))
            .merged_families_output_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
            .maybe_cache_read_tokens_per_merged_family(tokens.map(|t| (t * 0.80).round()))
            .merged_families_cache_read_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
            .build()
    }

    fn experiment_report(experiment: Option<&str>, master: bool) -> boss_protocol::ExperimentOutcomesReport {
        let entry = |key: &str, state: &str| {
            boss_protocol::ExperimentListEntry::builder()
                .key(key)
                .state(state)
                .splits(true)
        };
        boss_protocol::ExperimentOutcomesReport {
            master_switch_on: master,
            experiments: vec![
                entry("batched_search", "split").lane("worker_prompt").build(),
                entry("delta_rereview", "waiting")
                    .lane("pre_merge_review")
                    .requires(vec!["review_batch_fanout".into()])
                    .waiting_on(vec!["review_batch_fanout".into()])
                    .build(),
                entry("slim_worker_brief", "held")
                    .lane("worker_prompt")
                    .held_by("batched_search")
                    .build(),
                entry("min_review_changed_lines", "off").build(),
            ],
            outcomes: boss_protocol::ExperimentOutcomes::builder()
                .maybe_experiment(experiment.map(str::to_owned))
                .arms(vec![boss_protocol::ArmOutcomes {
                    arm: if experiment.is_some() { "treatment" } else { "all" }.to_owned(),
                    outcomes: outcome_metrics(10, 4, Some(1_234_567.0)),
                    by_driver: vec![
                        boss_protocol::DriverOutcomes {
                            driver: "claude".to_owned(),
                            outcomes: outcome_metrics(6, 2, Some(100.0)),
                        },
                        boss_protocol::DriverOutcomes {
                            driver: "codex".to_owned(),
                            outcomes: outcome_metrics(4, 2, None),
                        },
                    ],
                }])
                .mixed_families(3)
                .stopped_families(1)
                .not_enrolled_families(5)
                .not_applicable_families(4)
                .not_recorded_families(2)
                .comparable(false)
                .min_comparable_families(15)
                .maybe_not_comparable_reason(
                    experiment
                        .map(|_| "treatment has 10 families and control has 0 families; need 15 per arm".to_owned()),
                )
                .notes(vec!["A note.".to_owned()])
                .build(),
        }
    }

    #[test]
    fn the_experiment_listing_names_each_state_and_what_it_waits_on() {
        let lines = experiment_outcome_lines(
            &experiment_report(Some("batched_search"), true),
            &resolve_display_tz(true),
        )
        .join("\n");
        assert!(lines.contains("`token_experiments` is on"), "{lines}");
        assert!(
            lines.contains("batched_search") && lines.contains("split  (lane worker_prompt, splits)"),
            "{lines}"
        );
        assert!(lines.contains("waiting on review_batch_fanout"), "{lines}");
        assert!(lines.contains("held by batched_search"), "{lines}");
        assert!(
            lines.contains("min_review_changed_lines  off  (no lane, splits)"),
            "{lines}"
        );
    }

    #[test]
    fn a_switched_off_master_is_said_before_anything_else_is() {
        let lines = experiment_outcome_lines(&experiment_report(None, false), &resolve_display_tz(true));
        assert!(lines[0].contains("is off: every experiment is off"), "{}", lines[0]);
    }

    #[test]
    fn an_experiment_prints_each_arm_by_driver_and_what_was_left_out() {
        let lines = experiment_outcome_lines(
            &experiment_report(Some("batched_search"), true),
            &resolve_display_tz(true),
        );
        let text = lines.join("\n");
        assert!(text.contains("Outcomes of batched_search:"), "{text}");
        assert!(
            text.contains("treatment: 10 families, 4 merged (40.0%); first CI passes 5/10 (50.0%); CI-fix loops/family 1.00 (median 1.00); median time to merge 15m; revisions/family 2.00; revisions/merged PR 1.50"),
            "{text}"
        );
        assert!(text.contains("tokens/merged family 1,234,567"), "{text}");
        assert!(text.contains("(median 617,284, trimmed mean 925,925)"), "{text}");
        assert!(text.contains("output tokens/merged family 61,728"), "{text}");
        assert!(text.contains("cache-read tokens/merged family 987,654"), "{text}");
        assert!(
            text.contains("tokens/merged family by stage: filed_work 1,234,567 (median 617,284)"),
            "{text}"
        );
        assert!(text.contains("first launch on claude: 6 families"), "{text}");
        assert!(
            text.contains("Not comparable: treatment has 10 families and control has 0 families; need 15 per arm."),
            "{text}"
        );
        assert!(
            text.contains(
                "Left out: 3 mixed families, 1 stopped family, 5 not enrolled, 4 not applicable, 2 not recorded."
            ),
            "{text}"
        );
        // A family count with nothing to divide by is unknown, never 0.00.
        assert!(text.contains("review batches/PR unknown"), "{text}");
        // Merged families with no measured cost say so beside the figure.
        assert!(
            text.contains("tokens/merged family unknown (2 merged unmeasured)"),
            "{text}"
        );
        assert!(
            text.contains("output tokens/merged family unknown (2 merged unmeasured)"),
            "{text}"
        );
        assert!(
            text.contains("cache-read tokens/merged family unknown (2 merged unmeasured)"),
            "{text}"
        );
    }

    #[test]
    fn a_comparable_experiment_prints_window_and_treatment_minus_control_deltas() {
        let mut report = experiment_report(Some("batched_search"), true);
        report.outcomes.since_epoch_s = Some(1_790_035_200);
        report.outcomes.until_epoch_s = Some(1_790_121_600);
        report.outcomes.comparable = true;
        report.outcomes.not_comparable_reason = None;
        report.outcomes.primary_stage = Some("filed_work".to_owned());
        report.outcomes.deltas = Some(
            boss_protocol::ExperimentOutcomeDeltas::builder()
                .merge_rate(0.125)
                .first_attempt_ci_pass_rate(-0.05)
                .ci_fix_loops_per_family(-0.5)
                .median_ci_fix_loops_per_family(-1.0)
                .median_time_to_merge_secs(-400.0)
                .revisions_per_family(-0.25)
                .revisions_per_merged_pr(-0.5)
                .review_batches_per_pr(0.0)
                .review_findings_per_pr(-1.25)
                .post_merge_followups_per_merged_pr(-0.1)
                .tokens_per_merged_family(-250_000.0)
                .median_tokens_per_merged_family(-300_000.0)
                .trimmed_mean_tokens_per_merged_family(-280_000.0)
                .output_tokens_per_merged_family(-15_000.0)
                .cache_read_tokens_per_merged_family(-210_000.0)
                .stage_tokens(vec![
                    boss_protocol::StageTokensDelta {
                        stage: "filed_work".to_owned(),
                        mean_tokens_per_merged_family: Some(-200_000.0),
                        median_tokens_per_merged_family: Some(-250_000.0),
                    },
                    boss_protocol::StageTokensDelta {
                        stage: "pre_merge_review".to_owned(),
                        mean_tokens_per_merged_family: Some(-50_000.0),
                        median_tokens_per_merged_family: None,
                    },
                ])
                .build(),
        );
        report.outcomes.by_driver = vec![
            boss_protocol::DriverComparison {
                driver: "claude".to_owned(),
                comparable: true,
                not_comparable_reason: None,
                deltas: Some(
                    boss_protocol::ExperimentOutcomeDeltas::builder()
                        .merge_rate(0.10)
                        .tokens_per_merged_family(-100_000.0)
                        .build(),
                ),
            },
            boss_protocol::DriverComparison {
                driver: "codex".to_owned(),
                comparable: false,
                not_comparable_reason: Some("control has 2 families; need 15".to_owned()),
                deltas: None,
            },
        ];
        report.outcomes.applicable_drivers = vec!["claude".to_owned(), "codex".to_owned()];
        let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
        assert!(text.contains("Applicable drivers: claude, codex"), "{text}");
        assert!(text.contains("Window:"), "{text}");
        assert!(
            text.contains(
                "Delta (treatment - control): merge rate +12.5pp; first CI -5.0pp; CI-fix loops/family -0.50 (median -1.00); median time to merge -6m 40s; revisions/family -0.25; revisions/merged PR -0.50; review batches/PR +0.00; findings/PR -1.25; post-merge follow-ups/merged PR -0.10; tokens/merged family -250,000 (median -300,000, trimmed mean -280,000); output tokens/merged family -15,000; cache-read tokens/merged family -210,000"
            ),
            "{text}"
        );
        // The experiment's own stage leads, ahead of the whole-family deltas.
        let primary = text
            .find("Primary stage filed_work (treatment - control): tokens/merged family -200,000 (median -250,000)")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(primary < text.find("Delta (treatment - control)").unwrap(), "{text}");
        assert!(
            text.contains(
                "Delta by stage, tokens/merged family: filed_work -200,000 (median -250,000); pre_merge_review -50,000 (median unknown)"
            ),
            "{text}"
        );
        assert!(
            text.contains("first launch on claude: Delta (treatment - control): merge rate +10.0pp"),
            "{text}"
        );
        assert!(
            text.contains("first launch on codex: Not comparable: control has 2 families; need 15."),
            "{text}"
        );
    }

    #[test]
    fn the_all_families_figure_has_no_exclusion_or_comparability_line() {
        let text = experiment_outcome_lines(&experiment_report(None, true), &resolve_display_tz(true)).join("\n");
        assert!(text.contains("Outcomes of every PR family:"), "{text}");
        assert!(text.contains("  all: 10 families"), "{text}");
        assert!(!text.contains("Left out"), "{text}");
        assert!(!text.contains("Not comparable"), "{text}");
        assert!(!text.contains("Delta"), "{text}");
    }

    #[test]
    fn resolve_optional_window_handles_all_time_one_sided_and_rejects_reversed() {
        assert_eq!(resolve_optional_window(None, None).unwrap(), (None, None));
        let (since, until) = resolve_optional_window(Some("2026-07-01T00:00:00Z"), None).unwrap();
        assert!(since.is_some());
        assert_eq!(until, None);
        let (since, until) = resolve_optional_window(None, Some("2026-07-02T00:00:00Z")).unwrap();
        assert_eq!(since, None);
        assert!(until.is_some());
        let err = resolve_optional_window(Some("2026-07-02T00:00:00Z"), Some("2026-07-01T00:00:00Z")).unwrap_err();
        assert!(err.to_string().contains("--until must be after --since"), "{err:?}");
    }

    #[test]
    fn cost_experiment_args_parse_optional_key_and_window_flags() {
        use clap::Parser;
        #[derive(Parser)]
        struct Exp {
            #[command(flatten)]
            args: CostExperimentArgs,
        }
        let bare = Exp::try_parse_from(["experiment"]).unwrap().args;
        assert_eq!(bare.key, None);
        assert_eq!(bare.since, None);
        assert_eq!(bare.until, None);
        assert!(!bare.utc);

        let full = Exp::try_parse_from([
            "experiment",
            "batched_search",
            "--since",
            "7d",
            "--until",
            "1d",
            "--utc",
        ])
        .unwrap()
        .args;
        assert_eq!(full.key.as_deref(), Some("batched_search"));
        assert_eq!(full.since.as_deref(), Some("7d"));
        assert_eq!(full.until.as_deref(), Some("1d"));
        assert!(full.utc);
    }
}

#[cfg(test)]
mod coordinator_tests {
    use super::*;

    #[test]
    fn unreadable_only_session_is_unknown_in_text_and_json() {
        let label = boss_protocol::coordinator_session_label("short-session");
        let report: TopCostReport = serde_json::from_value(serde_json::json!({
            "since_epoch_s":0,"until_epoch_s":3600,"limit":10,"rows":[],
            "excluded_unmeasured_count":1,"generated_at_epoch_s":3600,
            "pricing_gaps":[], "truncated":false, "unmeasured_coordinator":[{
                "execution_id":"coordinator:short-session", "label":label,
                "status":"active", "reason":"Transcript unreadable"
            }]
        }))
        .unwrap();
        let text = format_unmeasured_coordinators(&report);
        assert!(text.contains("Coordinator session short-session"));
        assert!(text.contains("usage UNKNOWN, not ranked and not counted as zero"));
        assert!(text.contains("Transcript unreadable"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["unmeasured_coordinator"][0]["label"], label);
        assert_eq!(json["unmeasured_coordinator"][0]["reason"], "Transcript unreadable");
        assert_eq!(json["rows"], serde_json::json!([]));
        assert!(json["unmeasured_coordinator"][0].get("total_tokens").is_none());
        let mut without_reason = report;
        without_reason.unmeasured_coordinator[0].reason = None;
        let text = format_unmeasured_coordinators(&without_reason);
        assert!(text.contains("usage UNKNOWN, not ranked and not counted as zero"));
        assert!(!text.contains("Transcript unreadable"));
        let json = serde_json::to_value(&without_reason).unwrap();
        assert!(json["unmeasured_coordinator"][0]["reason"].is_null());
        assert!(json["unmeasured_coordinator"][0].get("total_tokens").is_none());
    }

    #[test]
    fn classify_runs_list_owner_passes_canonical_non_task_ids() {
        assert_eq!(classify_runs_list_owner("42"), RunsListOwnerSelector::Friendly);
        assert_eq!(classify_runs_list_owner("t12"), RunsListOwnerSelector::Friendly);
        assert_eq!(classify_runs_list_owner("acme/7"), RunsListOwnerSelector::Friendly);
        assert_eq!(
            classify_runs_list_owner("task_abc"),
            RunsListOwnerSelector::Canonical("task_abc".into())
        );
        assert_eq!(
            classify_runs_list_owner("comment_owner_1"),
            RunsListOwnerSelector::Canonical("comment_owner_1".into())
        );
        assert_eq!(
            classify_runs_list_owner("auto_owner_1"),
            RunsListOwnerSelector::Canonical("auto_owner_1".into())
        );
        assert_eq!(
            classify_runs_list_owner("cmp_owner_1"),
            RunsListOwnerSelector::Canonical("cmp_owner_1".into())
        );
    }

    #[test]
    fn resolve_runs_list_window_defaults_to_24h_when_unscoped() {
        let (since, until) = resolve_runs_list_window(None, None, false).unwrap();
        assert_eq!(until.unwrap() - since.unwrap(), 86_400);
    }

    #[test]
    fn resolve_runs_list_window_keeps_explicit_since() {
        let (since, until) = resolve_runs_list_window(Some("7d"), None, false).unwrap();
        assert_eq!(until.unwrap() - since.unwrap(), 7 * 86_400);
    }

    #[test]
    fn resolve_runs_list_window_with_work_item_and_no_since_is_unbounded() {
        let (since, until) = resolve_runs_list_window(None, None, true).unwrap();
        assert_eq!((since, until), (None, None));
    }

    #[test]
    fn resolve_runs_list_window_until_only_with_work_item() {
        let (since, until) = resolve_runs_list_window(None, Some("2026-07-01T00:00:00Z"), true).unwrap();
        assert_eq!(since, None);
        assert_eq!(until, Some(1_782_864_000));
    }

    #[test]
    fn resolve_runs_list_window_until_only_without_work_item_anchors_24h_to_until() {
        let (since, until) = resolve_runs_list_window(None, Some("1h"), false).unwrap();
        assert_eq!(until.unwrap() - since.unwrap(), 86_400);

        let (since_older, until_older) = resolve_runs_list_window(None, Some("2d"), false).unwrap();
        assert_eq!(until_older.unwrap() - since_older.unwrap(), 86_400);
    }

    #[test]
    fn runs_list_cli_rejects_limit_zero() {
        let err = Cli::try_parse_from(["boss", "runs", "list", "--limit", "0"]).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("must be at least 1"),
            "expected --limit 0 to be rejected, got: {text}"
        );
    }

    #[test]
    fn runs_list_cli_parses_canonical_non_task_work_item() {
        let cli = Cli::try_parse_from([
            "boss",
            "runs",
            "list",
            "--work-item",
            "comment_owner_1",
            "--kind",
            "answer_agent",
        ])
        .expect("canonical owner id is accepted");
        let Commands::Runs {
            command: RunsCommand::List(args),
        } = cli.command
        else {
            panic!("expected RunsCommand::List");
        };
        assert_eq!(args.work_item.as_deref(), Some("comment_owner_1"));
        assert_eq!(args.kind.as_deref(), Some("answer_agent"));
    }

    #[test]
    fn runs_list_cli_parses_filters_and_help_cross_references() {
        use clap::CommandFactory;
        let cli = Cli::try_parse_from([
            "boss",
            "runs",
            "list",
            "--since",
            "14d",
            "--until",
            "1d",
            "--driver",
            "agy",
            "--kind",
            "task_implementation",
            "--status",
            "failed",
            "--work-item",
            "42",
            "--limit",
            "100",
            "--json",
        ])
        .expect("boss runs list parses");
        assert!(cli.global.json);
        let Commands::Runs {
            command: RunsCommand::List(args),
        } = cli.command
        else {
            panic!("expected RunsCommand::List");
        };
        assert_eq!(args.since.as_deref(), Some("14d"));
        assert_eq!(args.until.as_deref(), Some("1d"));
        assert_eq!(args.driver.as_deref(), Some("agy"));
        assert_eq!(args.kind.as_deref(), Some("task_implementation"));
        assert_eq!(args.status.as_deref(), Some("failed"));
        assert_eq!(args.work_item.as_deref(), Some("42"));
        assert_eq!(args.limit, Some(100));

        let mut root_cmd = Cli::command();
        let root_help = root_cmd.render_help().to_string();
        assert!(
            root_help.contains("runs"),
            "boss --help should mention runs: {root_help}"
        );

        let cost_cmd = root_cmd.find_subcommand_mut("cost").expect("cost subcommand");
        let top_cmd = cost_cmd.find_subcommand_mut("top").expect("cost top subcommand");
        let top_help = top_cmd.render_help().to_string();
        assert!(
            top_help.contains("boss runs list"),
            "boss cost top --help should cross-reference boss runs list: {top_help}"
        );
    }
}
