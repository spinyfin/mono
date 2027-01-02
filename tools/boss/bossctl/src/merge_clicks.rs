//! `bossctl merge-clicks`: the Merge click history, scoped by item or PR.
use anyhow::Result;
use boss_protocol_client_convert::review::{
    merge_click_history_filter_to_proto, merge_click_history_report_from_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient;
use clap::Args;

use crate::api_client::{ApiClient, MAX_REPLY_BYTES, PermissionHint, request};

const LIST_PATH: &str = "/boss.client.v1.MergeReviewService/ListMergeClicks";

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

pub(crate) async fn run(socket_path: &Option<String>, json: bool, args: &MergeClicksArgs) -> Result<()> {
    // Validate the window before opening a socket connection.
    let filter = boss_client::merge_click_history::filter(
        boss_client::merge_click_history::HistoryArgs {
            item: args.item.as_deref(),
            pr: args.pr.as_deref(),
            since: args.since.as_deref(),
            until: args.until.as_deref(),
            limit: args.limit,
        },
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )?;
    match try_api(socket_path, json, &filter).await? {
        Some(()) => Ok(()),
        None => run_legacy(socket_path, json, filter).await,
    }
}

async fn try_api(
    socket_path: &Option<String>,
    json: bool,
    filter: &boss_protocol::MergeClickHistoryFilter,
) -> Result<Option<()>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = MergeReviewServiceClient::new(api.channel()).max_decoding_message_size(MAX_REPLY_BYTES);
    let body = proto::ListMergeClicksRequest {
        filter: Some(merge_click_history_filter_to_proto(filter)),
    };
    let Some(reply) = api
        .try_operator_call(LIST_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move { client.list_merge_clicks(request(body)).await }
        })
        .await?
    else {
        return Ok(None);
    };
    let report = merge_click_history_report_from_proto(
        reply
            .into_inner()
            .report
            .ok_or_else(|| anyhow::anyhow!("missing required field `report`"))?,
    )?;
    print_merge_clicks(json, &report)?;
    Ok(Some(()))
}

async fn run_legacy(
    socket_path: &Option<String>,
    json: bool,
    filter: boss_protocol::MergeClickHistoryFilter,
) -> Result<()> {
    let mut client = super::connect(socket_path).await?;
    let report = boss_client::merge_click_history::fetch(&mut client, filter).await?;
    print_merge_clicks(json, &report)
}

fn print_merge_clicks(json: bool, report: &boss_protocol::MergeClickHistoryReport) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print!("{}", boss_client::merge_click_history::render(report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Cli, Command};
    use clap::Parser;

    #[test]
    fn merge_clicks_accepts_item_window_and_json() {
        let cli = Cli::try_parse_from([
            "bossctl",
            "merge-clicks",
            "--item",
            "task_a",
            "--since",
            "2d",
            "--until",
            "1h",
            "--json",
        ])
        .unwrap();
        assert!(cli.global.json);
        let Command::MergeClicks { args } = cli.command else {
            panic!("expected merge-clicks");
        };
        assert_eq!(args.item.as_deref(), Some("task_a"));
        assert_eq!(args.since.as_deref(), Some("2d"));
        assert_eq!(args.until.as_deref(), Some("1h"));
        assert!(args.pr.is_none());
    }
}
