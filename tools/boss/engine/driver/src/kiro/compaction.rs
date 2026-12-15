//! Native Kiro compaction policy. Keep history management inside Kiro.

use anyhow::bail;
use serde_json::{Value, json};

/// 20% of the qualified models' 1M window: roughly 200k tokens, leaving
/// headroom below 400k for tool results and Kiro's compaction rearm guard.
pub const KIRO_AUTO_COMPACTION_THRESHOLD_PERCENT: u64 = 20;

pub fn cli_settings(early_compaction: bool) -> Value {
    let mut settings = json!({"app.disableAutoupdates": true});
    if early_compaction {
        settings["chat.disableAutoCompaction"] = json!(false);
        settings["compaction.autoCompactionThreshold"] = json!(KIRO_AUTO_COMPACTION_THRESHOLD_PERCENT);
    }
    settings
}

pub fn validate_settings(settings: &Value) -> anyhow::Result<()> {
    if settings != &cli_settings(false) && settings != &cli_settings(true) {
        bail!("Kiro CLI settings must match the rendered default or early-compaction policy");
    }
    Ok(())
}

pub fn verifier_constants() -> String {
    format!(
        "KIRO_CLI_SETTINGS = [{}, {}]\n",
        python_json(&cli_settings(false)),
        python_json(&cli_settings(true)),
    )
}

fn python_json(value: &Value) -> String {
    format!("json.loads({:?})", value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_native_defaults_and_tampering_is_refused() {
        assert!(validate_settings(&cli_settings(false)).is_ok());
        assert!(validate_settings(&cli_settings(true)).is_ok());
        let mut changed = cli_settings(true);
        changed["compaction.autoCompactionThreshold"] = json!(80);
        assert!(validate_settings(&changed).is_err());
        changed = cli_settings(true);
        changed["chat.disableAutoCompaction"] = json!(true);
        assert!(validate_settings(&changed).is_err());
        changed = cli_settings(true);
        changed["permissions"] = json!({});
        assert!(validate_settings(&changed).is_err());
    }
}
