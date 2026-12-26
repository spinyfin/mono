//! `bossctl dispatch bedrock-routing`: read or set whether Amazon Bedrock takes
//! a share of the driver traffic split or only overflow from exhausted
//! subscriptions.

use anyhow::{Result, bail};
use boss_protocol::{BedrockRoutingMode, BedrockRoutingSetting, FrontendRequest};

use super::traffic_split;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ModeArg {
    #[value(alias = "share_of_split")]
    ShareOfSplit,
    #[value(alias = "overflow_only")]
    OverflowOnly,
}

impl From<ModeArg> for BedrockRoutingMode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::ShareOfSplit => Self::ShareOfSplit,
            ModeArg::OverflowOnly => Self::OverflowOnly,
        }
    }
}

/// Human-readable lines, shared with `dispatch traffic-split`.
pub(crate) fn lines(setting: &BedrockRoutingSetting) -> Vec<String> {
    let headline = match setting.mode {
        BedrockRoutingMode::ShareOfSplit => "Bedrock routing: share of split",
        BedrockRoutingMode::OverflowOnly => "Bedrock routing: overflow only",
    };
    let mut lines = vec![headline.to_owned()];
    if setting.overflow_only() {
        lines.push(
            "  Bedrock ignores its share and takes routine work only when every subscription that could take it is exhausted."
                .to_owned(),
        );
    } else if setting.mode == BedrockRoutingMode::OverflowOnly {
        lines.push(
            "  Overflow only is switched off by the bedrock_subscription_overflow flag, so Bedrock follows its share."
                .to_owned(),
        );
    }
    lines
}

fn render(setting: &BedrockRoutingSetting, json: bool, audited: bool) -> Result<String> {
    if json {
        let mut value = serde_json::to_value(setting)?;
        if audited {
            value["audited"] = serde_json::Value::Bool(true);
        }
        return Ok(serde_json::to_string(&value)?);
    }
    let mut lines = lines(setting);
    if audited {
        lines.push("recorded in engine audit log".to_owned());
    }
    Ok(lines.join("\n"))
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, set: Option<ModeArg>) -> Result<()> {
    let request = match set {
        Some(mode) => FrontendRequest::SetBedrockRoutingMode { mode: mode.into() },
        None => FrontendRequest::GetDriverTrafficSplit,
    };
    let view = traffic_split::request(socket_path, request).await?;
    let Some(setting) = &view.routing.bedrock_routing else {
        bail!("engine did not report bedrock_routing");
    };
    println!("{}", render(setting, json, set.is_some())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn parse(value: &str) -> Option<ModeArg> {
        let cli = crate::Cli::try_parse_from(["bossctl", "dispatch", "bedrock-routing", "--set", value]).ok()?;
        match cli.command {
            crate::Command::Dispatch {
                action: crate::DispatchAction::BedrockRouting { set },
            } => set,
            _ => None,
        }
    }

    #[test]
    fn set_accepts_both_spellings_and_refuses_anything_else() {
        assert_eq!(parse("overflow-only"), Some(ModeArg::OverflowOnly));
        assert_eq!(parse("overflow_only"), Some(ModeArg::OverflowOnly));
        assert_eq!(parse("share-of-split"), Some(ModeArg::ShareOfSplit));
        assert_eq!(parse("share_of_split"), Some(ModeArg::ShareOfSplit));
        assert_eq!(parse("off"), None);
    }

    #[test]
    fn render_says_when_the_kill_switch_overrides_the_stored_mode() {
        let mut setting = BedrockRoutingSetting {
            mode: BedrockRoutingMode::OverflowOnly,
            overflow_enabled: true,
        };
        let on = render(&setting, false, true).unwrap();
        assert!(on.contains("Bedrock routing: overflow only"), "{on}");
        assert!(on.contains("every subscription"), "{on}");
        assert!(on.contains("audit log"), "{on}");

        setting.overflow_enabled = false;
        let off = render(&setting, false, false).unwrap();
        assert!(off.contains("bedrock_subscription_overflow"), "{off}");
        assert!(!off.contains("audit log"), "{off}");

        let json: serde_json::Value = serde_json::from_str(&render(&setting, true, false).unwrap()).unwrap();
        assert_eq!(json["mode"], "overflow_only");
        assert_eq!(json["overflow_enabled"], false);
    }
}
