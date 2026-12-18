use crate::*;

#[derive(Debug, Subcommand)]
pub(crate) enum ReportCommand {
    /// Attention health across card questions, attention groups, engine
    /// signals, automation-created tasks, and the background reviewer filter.
    Attention {
        /// Scope flow and outcome metrics to events at or after this time
        /// (for example `7d`, `28d`, `90d`, RFC3339, `YYYY-MM-DD`, or Unix
        /// epoch). Point-in-time open backlog counts always reflect current
        /// state. Omitted: all-time.
        #[arg(long)]
        since: Option<String>,
    },
    /// Items without live work, grouped by the reason they are waiting.
    Stuck {
        /// Only include items that entered their current stuck or parked state
        /// (or last changed state) at or after this time, and scope question
        /// counts to the same window. Accepts relative durations (30m/6h/2d/7d),
        /// RFC3339, YYYY-MM-DD, or Unix epoch.
        #[arg(long)]
        since: Option<String>,
        /// Only include items that have been in their current stuck or parked
        /// state for at least this duration (e.g. 0s, 1h, 7d). Defaults to 7d
        /// when neither `--since` nor `--min-age` is given (0s when `--since` is
        /// set).
        #[arg(long = "min-age")]
        min_age: Option<String>,
    },
    /// Review findings that revision workers rejected with evidence: rejection
    /// counts and rates per product, severity, disposition and reviewer source,
    /// the decisions raised for the repo owner, and how often the owner
    /// overturned a rejection (a high rate means workers are dodging work; a
    /// reviewer source with many upheld rejections is producing bad findings).
    Findings(FindingsArgs),
    /// Every recorded press of a Merge control in the macOS app (including
    /// presses on disabled controls), each with its confirmation, local drop,
    /// send, reply and linked request ids, next to the merge requests the
    /// engine received. Clicks and engine requests are counted separately.
    #[command(name = "merge-clicks")]
    MergeClicks(MergeClicksArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct MergeClicksArgs {
    /// Only clicks for this work item (id or short id); widens to its PR.
    #[arg(long)]
    pub(crate) item: Option<String>,
    /// Only clicks for this pull request: URL, `owner/repo#n`, or number.
    #[arg(long)]
    pub(crate) pr: Option<String>,
    /// Window start: relative (`24h`, `7d`), `YYYY-MM-DD`, RFC3339, or Unix
    /// epoch. Omitted: everything recorded.
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Window end (exclusive), same formats as `--since`. Omitted: now.
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Most clicks to list (newest kept; default 200, at most 2000).
    #[arg(long)]
    pub(crate) limit: Option<u32>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct FindingsArgs {
    /// Only this product (slug or id). Omitted: every product.
    #[arg(long)]
    pub(crate) product: Option<String>,
    /// Window start: an RFC3339 timestamp or a relative duration ago (`24h`,
    /// `7d`, `2w`). Omitted: all-time.
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Window end (exclusive), same formats as `--since`. Omitted: now.
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Only findings of this severity: `critical`, `high`, `medium` or `low`.
    #[arg(long)]
    pub(crate) severity: Option<String>,
    /// Only this disposition: `rejected_premise`, `not_reproducible`, `already_handled` or `scope_disposition`.
    #[arg(long)]
    pub(crate) disposition: Option<String>,
    /// Only findings this reviewer source raised (for example `claude_reviewer`).
    #[arg(long)]
    pub(crate) source: Option<String>,
}

pub(crate) async fn run(command: ReportCommand, ctx: &RunContext) -> Result<(), CliError> {
    let (since, min_age) = match command {
        ReportCommand::Attention { since } => return run_attention(since, ctx).await,
        ReportCommand::Stuck { since, min_age } => (since, min_age),
        ReportCommand::Findings(args) => return run_findings(args, ctx).await,
        ReportCommand::MergeClicks(args) => return run_merge_clicks(args, ctx).await,
    };
    if let Some(raw) = since.as_deref() {
        boss_client::stuck_report::entered_since(raw).map_err(|error| CliError::usage(error.to_string()))?;
    }
    if let Some(raw) = min_age.as_deref() {
        boss_client::stuck_report::minimum_age(raw).map_err(|error| CliError::usage(error.to_string()))?;
    }
    let mut client = connect_for_work(ctx).await?;
    let report = boss_client::stuck_report::fetch(&mut client, since.as_deref(), min_age.as_deref())
        .await
        .map_err(CliError::internal)?;
    print_entity(ctx, &report, || {
        print!("{}", boss_client::stuck_report::render(&report))
    })
}

async fn run_attention(since: Option<String>, ctx: &RunContext) -> Result<(), CliError> {
    if let Some(raw) = since.as_deref() {
        boss_client::attention_report::parse_since(raw).map_err(|error| CliError::usage(error.to_string()))?;
    }
    let mut client = connect_for_work(ctx).await?;
    let report = boss_client::attention_report::fetch(&mut client, since.as_deref())
        .await
        .map_err(CliError::internal)?;
    print_entity(ctx, &report, || {
        print!("{}", boss_client::attention_report::render(&report))
    })
}

async fn run_findings(args: FindingsArgs, ctx: &RunContext) -> Result<(), CliError> {
    let (since_epoch_secs, until_epoch_secs) =
        crate::cost_cmds::resolve_optional_window(args.since.as_deref(), args.until.as_deref())?;
    let mut client = connect_for_work(ctx).await?;
    let product_id = match args.product {
        Some(selector) => Some(resolve_product(&mut client, Some(selector), ctx).await?.id),
        None => None,
    };
    let report = boss_client::finding_disposition_report::fetch(
        &mut client,
        boss_protocol::FindingDispositionFilter {
            work_item_id: None,
            product_id,
            since_epoch_secs,
            until_epoch_secs,
            severity: args.severity,
            disposition: args.disposition,
            source: args.source,
            include_chain_revisions: false,
            rows_only: false,
        },
    )
    .await
    .map_err(CliError::internal)?;
    print_entity(ctx, &report, || {
        print!("{}", boss_client::finding_disposition_report::render(&report))
    })
}

async fn run_merge_clicks(args: MergeClicksArgs, ctx: &RunContext) -> Result<(), CliError> {
    let filter = boss_client::merge_click_history::filter(
        boss_client::merge_click_history::HistoryArgs {
            item: args.item.as_deref(),
            pr: args.pr.as_deref(),
            since: args.since.as_deref(),
            until: args.until.as_deref(),
            limit: args.limit,
        },
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .map_err(|error| CliError::usage(error.to_string()))?;
    let mut client = connect_for_work(ctx).await?;
    let report = boss_client::merge_click_history::fetch(&mut client, filter)
        .await
        .map_err(CliError::internal)?;
    print_entity(ctx, &report, || {
        print!("{}", boss_client::merge_click_history::render(&report))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_clicks_accepts_item_pr_window_and_limit() {
        let cli = Cli::try_parse_from([
            "boss",
            "report",
            "merge-clicks",
            "--pr",
            "spinyfin/mono#5153",
            "--since",
            "2026-12-17",
            "--limit",
            "50",
            "--json",
        ])
        .unwrap();
        assert!(cli.global.json);
        let Commands::Report {
            command: ReportCommand::MergeClicks(args),
        } = cli.command
        else {
            panic!("expected merge-clicks");
        };
        assert_eq!(args.pr.as_deref(), Some("spinyfin/mono#5153"));
        assert_eq!(args.since.as_deref(), Some("2026-12-17"));
        assert_eq!(args.limit, Some(50));
        assert!(args.item.is_none());
    }

    #[test]
    fn attention_accepts_default_window_since_and_global_json() {
        let default = Cli::try_parse_from(["boss", "report", "attention"]).unwrap();
        assert!(matches!(
            default.command,
            Commands::Report {
                command: ReportCommand::Attention { since: None }
            }
        ));
        assert!(!default.global.json);

        let windowed = Cli::try_parse_from(["boss", "report", "attention", "--since", "28d", "--json"]).unwrap();
        assert!(windowed.global.json);
        assert!(matches!(
            windowed.command,
            Commands::Report {
                command: ReportCommand::Attention { since: Some(ref s) }
            } if s == "28d"
        ));
    }

    #[test]
    fn stuck_accepts_default_window_and_global_json_after_subcommand() {
        let default = Cli::try_parse_from(["boss", "report", "stuck"]).unwrap();
        assert!(matches!(
            default.command,
            Commands::Report {
                command: ReportCommand::Stuck {
                    since: None,
                    min_age: None,
                }
            }
        ));
        let json =
            Cli::try_parse_from(["boss", "report", "stuck", "--since", "2d", "--min-age", "1h", "--json"]).unwrap();
        assert!(matches!(
            json.command,
            Commands::Report {
                command: ReportCommand::Stuck {
                    since: Some(ref s),
                    min_age: Some(ref m),
                }
            } if s == "2d" && m == "1h"
        ));
    }

    #[test]
    fn findings_accepts_filters_and_defaults_to_every_product_all_time() {
        let bare = Cli::try_parse_from(["boss", "report", "findings"]).unwrap();
        assert!(matches!(
            bare.command,
            Commands::Report {
                command: ReportCommand::Findings(FindingsArgs {
                    product: None,
                    since: None,
                    ..
                })
            }
        ));
        let narrowed = Cli::try_parse_from([
            "boss",
            "report",
            "findings",
            "--since",
            "30d",
            "--severity",
            "high",
            "--source",
            "claude_reviewer",
        ])
        .unwrap();
        let Commands::Report {
            command: ReportCommand::Findings(args),
        } = narrowed.command
        else {
            panic!("expected report findings");
        };
        assert_eq!(args.since.as_deref(), Some("30d"));
        assert_eq!(args.severity.as_deref(), Some("high"));
        assert_eq!(args.source.as_deref(), Some("claude_reviewer"));
    }
}
