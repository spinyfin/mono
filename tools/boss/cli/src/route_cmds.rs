//! Read-only router diagnostics over the existing reporting RPCs.
use crate::*;
use boss_protocol::RouteDecisionFilter;

#[derive(Debug, Subcommand)]
pub(crate) enum RouteCommand {
    /// List recent decisions, or count the returned decisions by dimension.
    Decisions(Box<DecisionsArgs>),
    /// Explain every saved routing decision for an execution, oldest first.
    Explain { execution: String },
    /// Show current engine-observed capacity; does not probe providers.
    State,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupBy {
    Class,
    Driver,
    Basis,
    Mode,
}

impl GroupBy {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Driver => "driver",
            Self::Basis => "basis",
            Self::Mode => "mode",
        }
    }
}

#[derive(Debug, Args)]
#[command(
    after_help = "Filters combine with AND and match stored values exactly. Counts are decision rows, not unique executions or launches. Grouping covers only the returned rows; narrow the time range if the limit is reached."
)]
pub(crate) struct DecisionsArgs {
    /// Chosen driver (not the legacy driver).
    #[arg(long)]
    driver: Option<String>,
    /// Router work class, for example revision_ci.
    #[arg(long, visible_alias = "work-class")]
    class: Option<String>,
    #[arg(long)]
    band: Option<String>,
    #[arg(long)]
    basis: Option<String>,
    #[arg(long)]
    mode: Option<String>,
    #[arg(long)]
    trial_key: Option<String>,
    #[arg(long)]
    launch_outcome: Option<String>,
    /// Inclusive decision-time bound: RFC3339, UTC date, or duration ago (24h, 3d).
    #[arg(long)]
    since: Option<String>,
    /// Inclusive upper bound, in the same formats as --since (dates mean midnight UTC).
    #[arg(long)]
    until: Option<String>,
    /// Maximum newest rows; defaults to 200, or 10000 when grouping.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10000))]
    limit: Option<u32>,
    /// Count by one or more dimensions, for example class,driver.
    #[arg(long, value_enum, value_delimiter = ',')]
    group_by: Vec<GroupBy>,
}

impl DecisionsArgs {
    pub(crate) fn filter(&self, now: i64) -> Result<RouteDecisionFilter, CliError> {
        let bound = |s: &Option<String>| s.as_deref().map(|s| cost_cmds::parse_epoch_bound(s, now)).transpose();
        let since = bound(&self.since)?;
        let until = bound(&self.until)?;
        if matches!((since, until), (Some(s), Some(u)) if s > u) {
            return Err(CliError::usage("--until must be at or after --since"));
        }
        Ok(RouteDecisionFilter::builder()
            .maybe_driver(self.driver.clone())
            .maybe_work_class(self.class.clone())
            .maybe_band(self.band.clone())
            .maybe_basis(self.basis.clone())
            .maybe_mode(self.mode.clone())
            .maybe_trial_key(self.trial_key.clone())
            .maybe_launch_outcome(self.launch_outcome.clone())
            .maybe_since_epoch_s(since)
            .maybe_until_epoch_s(until)
            .limit(self.limit.unwrap_or(if self.group_by.is_empty() { 200 } else { 10000 }))
            .build())
    }
}

pub(crate) async fn run(command: RouteCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        RouteCommand::Decisions(args) => {
            let filter = args.filter(boss_engine_utils::epoch_time::now_epoch_secs())?;
            let limit = filter.limit.unwrap_or(200);
            let mut client = connect_for_work(ctx).await?;
            let rows = client
                .call(rpc::ListRouteDecisions { filter })
                .await
                .map_err(|e| CliError::rpc("route decisions", e))?
                .decisions;
            let report = route_format::decisions(rows, &args.group_by, limit);
            print_entity(ctx, &report, || println!("{}", route_format::decisions_text(&report)))
        }
        RouteCommand::Explain { execution } => {
            let mut client = connect_for_work(ctx).await?;
            let reply = client
                .call(rpc::GetExecutionRouteDecisions {
                    execution_id: execution,
                })
                .await
                .map_err(|e| CliError::rpc("route explain", e))?;
            let report = route_format::explain(&reply.execution_id, reply.decisions);
            print_entity(ctx, &report, || println!("{}", route_format::explain_text(&report)))
        }
        RouteCommand::State => {
            let mut client = connect_for_work(ctx).await?;
            let report = client
                .call(rpc::GetRouterState {})
                .await
                .map_err(|e| CliError::rpc("route state", e))?
                .report;
            print_entity(ctx, &report, || println!("{}", route_format::state_text(&report)))
        }
    }
}

#[cfg(test)]
#[path = "route_cmds_tests.rs"]
mod tests;
