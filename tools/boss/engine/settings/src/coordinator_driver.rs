//! Coordinator driver and Codex provider-specific model/effort settings.
//!
//! Claude remains the default interactive coordinator driver. Codex preferences
//! are stored independently so switching drivers or toggling the
//! `coordinator_codex` kill switch never overwrites the other provider's saved
//! model or effort selection.

use anyhow::Result;

pub const COORDINATOR_DRIVER_SETTING: &str = "coordinator.driver";
pub const COORDINATOR_CODEX_MODEL_SETTING: &str = "coordinator.codex_model";
pub const COORDINATOR_CODEX_EFFORT_SETTING: &str = "coordinator.codex_effort";

pub const COORDINATOR_DRIVER_CLAUDE: &str = "claude";
pub const COORDINATOR_DRIVER_CODEX: &str = "codex";

pub const COORDINATOR_DRIVER_OPTIONS: &[&str] = &[COORDINATOR_DRIVER_CLAUDE, COORDINATOR_DRIVER_CODEX];

/// Default Codex coordinator model from the pinned `codex-cli` bundled catalog.
pub const DEFAULT_COORDINATOR_CODEX_MODEL: &str = "gpt-6.3-astra";

/// Default Codex coordinator reasoning effort (matching the qualification baseline).
pub const DEFAULT_COORDINATOR_CODEX_EFFORT: &str = "medium";

/// Preset Codex models surfaced by Settings pickers (from the pinned bundled catalog).
pub const CODEX_COORDINATOR_MODEL_OPTIONS: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6-astra",
    "gpt-6.1-sol",
];

/// Supported reasoning effort selections for the Codex coordinator.
pub const CODEX_COORDINATOR_EFFORT_OPTIONS: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];

/// Validate a Codex coordinator model slug strictly.
///
/// Accepts lowercase versioned `gpt-<segments>` identifiers (for example
/// `gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-5.3-codex`, `gpt-5.5`) whose first
/// segment after `gpt-` begins with a digit and whose segments use only
/// `[a-z0-9.]` without empty or double-dot runs.
///
/// Rejects empty/blank strings, whitespace, control/shell characters,
/// uppercase characters, Claude aliases/IDs, context-window suffixes like
/// `[1m]`, `default`, and arbitrary unversioned strings.
pub fn validate_codex_coordinator_model(raw: &str) -> Result<()> {
    if raw.is_empty() {
        anyhow::bail!("Codex coordinator model must not be empty");
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("Codex coordinator model must not contain whitespace or control characters: {raw:?}");
    }
    let Some(rest) = raw.strip_prefix("gpt-") else {
        anyhow::bail!(
            "unsupported Codex coordinator model {raw:?}; expected a versioned lowercase `gpt-...` model ID (for example {DEFAULT_COORDINATOR_CODEX_MODEL})"
        );
    };
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        anyhow::bail!("Codex coordinator model contains invalid characters: {raw:?}");
    }
    let segments: Vec<&str> = rest.split('-').collect();
    if segments
        .iter()
        .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.contains(".."))
    {
        anyhow::bail!("Codex coordinator model has malformed version segments: {raw:?}");
    }
    if !segments[0].as_bytes().first().is_some_and(u8::is_ascii_digit) {
        anyhow::bail!("Codex coordinator model must start with a version number after `gpt-`: {raw:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_coordinator_model_validation_accepts_valid_and_rejects_invalid() {
        for valid in [
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-5.3-codex",
            "gpt-5.5",
            "gpt-5.6-terra",
        ] {
            validate_codex_coordinator_model(valid)
                .unwrap_or_else(|err| panic!("expected {valid:?} to be valid: {err:#}"));
        }

        for invalid in [
            "",
            "   ",
            " gpt-6.3-astra",
            "gpt-6.3-astra ",
            "gpt-6.3-astra\n",
            "GPT-6.3-astra",
            "gpt-6.3-Astra",
            "default",
            "codex",
            "opus",
            "sonnet",
            "claude-opus-4-6",
            "gpt",
            "gpt-",
            "gpt-astra",
            "gpt-foo-6",
            "gpt--6.3-astra",
            "gpt-6.3-",
            "gpt-.6.3-astra",
            "gpt-6..3-astra",
            "gpt-6.3-astra[1m]",
            "gpt-6.3-astra;rm -rf /",
            "grok-3",
            "gemini-2.5-pro",
        ] {
            assert!(
                validate_codex_coordinator_model(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }
}
