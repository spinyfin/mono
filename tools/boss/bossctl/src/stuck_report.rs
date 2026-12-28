//! Render the engine's stuck-work report for dispatch diagnostics.
use anyhow::Result;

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
    let mut client = super::connect(socket_path).await?;
    let report = boss_client::stuck_report::fetch(&mut client, since, min_age).await?;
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
