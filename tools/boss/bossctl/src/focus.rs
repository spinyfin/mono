//! `bossctl dispatch focus set|add|remove|clear|show`: restrict automatic
//! dispatch to a chosen set of projects and products.
//!
//! Focus mode is purely a dispatch-admission gate. Out-of-scope rows stay
//! queued with the `focus_mode` hold reason and nothing about them is
//! rewritten, so clearing focus leaves every row exactly as it was. The
//! engine owns the semantics; this file is the command surface.

use anyhow::{Context, Result, bail};
use boss_protocol::{DispatchFocusAction, DispatchFocusState, FrontendEvent, FrontendRequest};

use super::connect;

#[derive(clap::Subcommand, Debug)]
pub(crate) enum FocusAction {
    /// Restrict automatic dispatch to exactly these projects and products,
    /// replacing any current focus set. Targets are project or product ids,
    /// project short ids (`P<n>`), or product slugs.
    Set {
        #[arg(required = true, value_name = "PROJECT_OR_PRODUCT")]
        targets: Vec<String>,
    },
    /// Add projects or products to the focus set (turning focus mode on if it
    /// was off).
    Add {
        #[arg(required = true, value_name = "PROJECT_OR_PRODUCT")]
        targets: Vec<String>,
    },
    /// Remove projects or products from the focus set. Removing the last one
    /// turns focus mode off.
    Remove {
        #[arg(required = true, value_name = "PROJECT_OR_PRODUCT")]
        targets: Vec<String>,
    },
    /// Empty the focus set and turn focus mode off. Rows it was holding
    /// dispatch normally; nothing was rewritten, so nothing needs undoing.
    Clear,
    /// Print the focus set and how many ready executions it is holding.
    Show,
}

impl FocusAction {
    fn request(self) -> FrontendRequest {
        let (action, targets) = match self {
            FocusAction::Set { targets } => (DispatchFocusAction::Set, targets),
            FocusAction::Add { targets } => (DispatchFocusAction::Add, targets),
            FocusAction::Remove { targets } => (DispatchFocusAction::Remove, targets),
            FocusAction::Clear => (DispatchFocusAction::Clear, Vec::new()),
            FocusAction::Show => return FrontendRequest::GetDispatchFocus,
        };
        FrontendRequest::UpdateDispatchFocus { action, targets }
    }
}

fn state_from_event(event: FrontendEvent, what: &str) -> Result<DispatchFocusState> {
    match event {
        FrontendEvent::DispatchFocusResult { focus } => Ok(focus),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected {what}: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// The focus state as the engine reports it.
pub(crate) async fn get_focus(socket_path: &Option<String>) -> Result<DispatchFocusState> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::GetDispatchFocus)
        .await
        .context("sending GetDispatchFocus")?;
    state_from_event(response, "GetDispatchFocus")
}

pub(crate) use bossctl_render::focus_lines;

pub(crate) fn focus_json(focus: &DispatchFocusState) -> serde_json::Value {
    serde_json::to_value(focus).unwrap_or(serde_json::Value::Null)
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: FocusAction) -> Result<()> {
    let shows = matches!(action, FocusAction::Show);
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&action.request())
        .await
        .context("sending dispatch focus request")?;
    let focus = state_from_event(
        response,
        if shows {
            "GetDispatchFocus"
        } else {
            "UpdateDispatchFocus"
        },
    )?;
    if json {
        println!("{}", focus_json(&focus));
    } else {
        for line in focus_lines(&focus) {
            println!("{line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use boss_protocol::{DispatchFocusTarget, DispatchFocusTargetKind};
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command, DispatchAction};

    fn parse(args: &[&str]) -> FocusAction {
        let mut argv = vec!["bossctl", "dispatch", "focus"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Dispatch {
                action: DispatchAction::Focus { action },
            } => action,
            other => panic!("expected dispatch focus, got {other:?}"),
        }
    }

    #[test]
    fn set_add_and_remove_take_one_or_more_targets_and_clear_and_show_take_none() {
        match parse(&["set", "P12", "boss"]).request() {
            FrontendRequest::UpdateDispatchFocus { action, targets } => {
                assert_eq!(action, DispatchFocusAction::Set);
                assert_eq!(targets, vec!["P12", "boss"]);
            }
            other => panic!("unexpected request {other:?}"),
        }
        assert!(matches!(
            parse(&["add", "proj_1"]).request(),
            FrontendRequest::UpdateDispatchFocus {
                action: DispatchFocusAction::Add,
                ..
            }
        ));
        assert!(matches!(
            parse(&["remove", "proj_1"]).request(),
            FrontendRequest::UpdateDispatchFocus {
                action: DispatchFocusAction::Remove,
                ..
            }
        ));
        match parse(&["clear"]).request() {
            FrontendRequest::UpdateDispatchFocus { action, targets } => {
                assert_eq!(action, DispatchFocusAction::Clear);
                assert!(targets.is_empty());
            }
            other => panic!("unexpected request {other:?}"),
        }
        assert!(matches!(parse(&["show"]).request(), FrontendRequest::GetDispatchFocus));
        for verb in ["set", "add", "remove"] {
            assert!(
                Cli::try_parse_from(["bossctl", "dispatch", "focus", verb]).is_err(),
                "`{verb}` without a target must fail clap parsing"
            );
        }
    }

    #[test]
    fn lines_name_the_targets_the_hold_reason_and_the_held_count() {
        let off = DispatchFocusState {
            active: false,
            targets: Vec::new(),
            held_count: 0,
            restore_error: None,
        };
        let mut failed = off.clone();
        failed.restore_error = Some("db locked".to_owned());
        assert!(
            focus_lines(&failed)[0].starts_with("WARNING:"),
            "{:?}",
            focus_lines(&failed)
        );
        assert!(focus_lines(&failed)[0].contains("db locked"));
        assert_eq!(focus_lines(&off).len(), 1);
        assert!(focus_lines(&off)[0].starts_with("focus: off"));

        let on = DispatchFocusState {
            active: true,
            targets: vec![
                DispatchFocusTarget {
                    kind: DispatchFocusTargetKind::Project,
                    id: "proj_1".into(),
                    short_id: Some(12),
                    name: "Focus mode".into(),
                },
                DispatchFocusTarget {
                    kind: DispatchFocusTargetKind::Product,
                    id: "prod_1".into(),
                    short_id: None,
                    name: "boss".into(),
                },
            ],
            held_count: 7,
            restore_error: None,
        };
        let text = focus_lines(&on).join("\n");
        assert!(text.contains("focus: on"), "{text}");
        assert!(text.contains("`focus_mode`"), "the hold reason is named: {text}");
        assert!(text.contains("project P12 Focus mode (proj_1)"), "{text}");
        assert!(text.contains("product boss (prod_1)"), "{text}");
        assert!(text.contains("held by focus: 7"), "{text}");
        assert_eq!(focus_json(&on)["held_count"], 7);
    }
}
