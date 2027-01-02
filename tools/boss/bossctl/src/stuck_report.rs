//! Render the engine's stuck-work report for dispatch diagnostics.
use anyhow::{Result, anyhow};
use boss_protocol_client_convert::stuck_report_from_proto;
use boss_protocol_client_operator::v1 as proto;

use crate::api_client::{ApiClient, PermissionHint, request, take_operator_outcome};

const GET_STUCK_REPORT_PATH: &str = "/boss.client.v1.SettingsService/GetStuckReport";

pub(crate) async fn run(
    socket_path: &Option<String>,
    json: bool,
    since: Option<&str>,
    min_age: Option<&str>,
) -> Result<()> {
    // Validate CLI bounds before opening a socket connection.
    if let Some(raw) = since {
        boss_client::stuck_report::entered_since(raw)?;
    }
    if let Some(raw) = min_age {
        boss_client::stuck_report::minimum_age(raw)?;
    }
    let (minimum_age_secs, entered_since_epoch_s) = boss_client::stuck_report::resolve_filters(since, min_age)?;
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    let body = proto::GetStuckReportRequest {
        minimum_age_secs,
        entered_since_epoch_s,
    };
    let report = match take_operator_outcome(
        GET_STUCK_REPORT_PATH,
        api.call_outcome_with_status(GET_STUCK_REPORT_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .get_stuck_report(request(body))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| match status.code() {
            tonic::Code::FailedPrecondition | tonic::Code::PermissionDenied => anyhow!("{}", status.message()),
            _ => api.explain_call_status(GET_STUCK_REPORT_PATH, status),
        },
    )? {
        Some(response) => {
            let report = response
                .report
                .ok_or_else(|| anyhow!("missing required field `report`"))?;
            stuck_report_from_proto(report).map_err(|error| anyhow!("{error}"))?
        }
        None => {
            let mut client = super::connect(socket_path).await?;
            boss_client::stuck_report::fetch(&mut client, since, min_age).await?
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", boss_client::stuck_report::render(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Cli, Command, DispatchAction};
    use clap::Parser;

    #[test]
    fn dispatch_stuck_accepts_window_and_json() {
        let bare = Cli::try_parse_from(["bossctl", "dispatch", "stuck"]).unwrap();
        assert!(matches!(
            bare.command,
            Command::Dispatch {
                action: DispatchAction::Stuck {
                    since: None,
                    min_age: None,
                }
            }
        ));
        let cli = Cli::try_parse_from([
            "bossctl",
            "dispatch",
            "stuck",
            "--since",
            "2d",
            "--min-age",
            "1h",
            "--json",
        ])
        .unwrap();
        assert!(cli.global.json);
        assert!(matches!(
            cli.command,
            Command::Dispatch {
                action: DispatchAction::Stuck {
                    since: Some(ref s),
                    min_age: Some(ref m),
                }
            } if s == "2d" && m == "1h"
        ));
    }
}
