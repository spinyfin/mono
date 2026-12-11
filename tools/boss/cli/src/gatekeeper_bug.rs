use crate::CliError;
use boss_protocol::{FrontendRequest, GatekeeperBugAction, GatekeeperBugReport};
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub(crate) enum BugCommand {
    /// Inspect all open Boss items before filing. Returns candidates in the search action.
    Search { event: String },
    /// File an evidenced Boss defect. JSON fields: name, component (engine/cli/app/drivers),
    /// observed, expected, evidence, dedup_reason, effort, effort_matched_rule,
    /// effort_reasons, reasoning. New bugs autostart; daily cap is five (UTC).
    File {
        event: String,
        #[arg(long)]
        report_file: PathBuf,
    },
    /// Record that an existing open Boss item covers the defect.
    Duplicate {
        event: String,
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        task_id: String,
        #[arg(long)]
        reason: String,
    },
}

impl BugCommand {
    pub(crate) fn request(self) -> Result<FrontendRequest, CliError> {
        let (event_id, action) = match self {
            Self::Search { event } => (event, GatekeeperBugAction::Search),
            Self::Duplicate { event, task_id, reason } => (event, GatekeeperBugAction::Duplicate { task_id, reason }),
            Self::File { event, report_file } => {
                let body = std::fs::read_to_string(report_file).map_err(|e| CliError::usage(e.to_string()))?;
                let report: GatekeeperBugReport =
                    serde_json::from_str(&body).map_err(|e| CliError::usage(e.to_string()))?;
                (
                    event,
                    GatekeeperBugAction::File {
                        report: Box::new(report),
                    },
                )
            }
        };
        Ok(FrontendRequest::GatekeeperBossBug { event_id, action })
    }
}
