//! OpenRouter launch switch and stable plugin-error classification.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::{ProviderLimitKind, ProviderLimitSignal, WorkerErrorClass};

static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn enabled() -> bool {
    crate::test_support::openrouter::enabled_override().unwrap_or_else(|| ENABLED.load(Ordering::Acquire))
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

static HOST_CHECK_ENABLED: AtomicBool = AtomicBool::new(true);

pub fn host_check_enabled() -> bool {
    crate::test_support::openrouter::host_check_override().unwrap_or_else(|| HOST_CHECK_ENABLED.load(Ordering::Acquire))
}

pub fn set_host_check_enabled(enabled: bool) {
    HOST_CHECK_ENABLED.store(enabled, Ordering::Release);
}

pub(super) fn check_enabled() -> anyhow::Result<()> {
    anyhow::ensure!(enabled(), "OpenRouter launches are disabled by openrouter_opencode_acp");
    Ok(())
}

/// Whether an OpenRouter plugin class holds the whole driver or only the
/// model that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRouterHoldScope {
    /// Authentication, exhausted credits, and 403 refusals: the account.
    Driver,
    /// Throttling and host-policy refusals: the model that produced them.
    Model,
}

fn plugin_error_class(text: &str) -> Option<&str> {
    // Consume only the plugin's stable marker, not incidental HTTP digits in
    // tool output. Never retain provider bodies or possible credentials.
    let marker = text.split("boss_openrouter_error=").nth(1)?;
    let class = marker.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
    match class {
        "authentication"
        | "credits_exhausted"
        | "rate_limited"
        | "no_compliant_provider"
        | "unapproved_provider"
        | "unverified_provider"
        | "forbidden" => Some(class),
        _ => None,
    }
}

fn failure_message_for_class(class: &str) -> Option<&'static str> {
    match class {
        "authentication" => Some("OpenRouter rejected the API key (401). Replace the key in Settings."),
        "credits_exhausted" => Some("OpenRouter credits are exhausted (402). Add credits to the OpenRouter account."),
        "rate_limited" => Some("OpenRouter is throttling requests (429). The driver will retry in 30 minutes."),
        "no_compliant_provider" => Some(
            "OpenRouter has no available provider satisfying the approved host, precision and zero-data-retention policy. Privacy restrictions remain enforced.",
        ),
        "unapproved_provider" => Some(
            "OpenRouter routed a response to an unapproved provider. The response was refused to enforce the approved-host and zero-data-retention policy.",
        ),
        "unverified_provider" => Some(
            "OpenRouter returned a response that does not show which host served it. The response was refused to enforce the approved-host policy.",
        ),
        "forbidden" => Some("OpenRouter refused access (403). Check the account and key permissions."),
        _ => None,
    }
}

fn failure_message(text: &str) -> Option<&'static str> {
    failure_message_for_class(plugin_error_class(text)?)
}

const MODEL_SCOPED_CLASSES: &[&str] = &[
    "rate_limited",
    "no_compliant_provider",
    "unapproved_provider",
    "unverified_provider",
];

fn hold_scope_for_class(class: &str) -> OpenRouterHoldScope {
    if MODEL_SCOPED_CLASSES.contains(&class) {
        OpenRouterHoldScope::Model
    } else {
        OpenRouterHoldScope::Driver
    }
}

/// Scope implied by a [`ProviderLimitSignal::provider_message`] for OpenRouter.
///
/// Recording sees the operator-facing message, not the plugin marker.
/// Unknown messages default to [`OpenRouterHoldScope::Driver`] so an
/// unrecognized quota or account failure cannot leave other models unheld.
pub fn hold_scope_for_message(message: &str) -> OpenRouterHoldScope {
    if let Some(class) = plugin_error_class(message) {
        return hold_scope_for_class(class);
    }
    if MODEL_SCOPED_CLASSES
        .iter()
        .copied()
        .filter_map(failure_message_for_class)
        .any(|model_message| message.contains(model_message))
    {
        OpenRouterHoldScope::Model
    } else {
        OpenRouterHoldScope::Driver
    }
}

pub(super) fn extract_provider_limit(text: &str, now: i64) -> Option<ProviderLimitSignal> {
    Some(ProviderLimitSignal {
        kind: ProviderLimitKind::QuotaExhausted,
        provider_message: failure_message(text)?.to_owned(),
        reset_epoch_s: Some(now.saturating_add(30 * 60)),
        retry_after_secs: Some(30 * 60),
    })
}

pub(super) fn classify_error(text: &str) -> WorkerErrorClass {
    if failure_message(text).is_some() {
        WorkerErrorClass::QuotaExhausted
    } else {
        WorkerErrorClass::Indeterminate
    }
}

#[cfg(test)]
mod hold_scope_tests {
    use super::*;

    #[test]
    fn authentication_credits_and_forbidden_hold_the_driver() {
        for class in ["authentication", "credits_exhausted", "forbidden"] {
            assert_eq!(hold_scope_for_class(class), OpenRouterHoldScope::Driver, "{class}");
            assert_eq!(
                hold_scope_for_message(failure_message_for_class(class).unwrap()),
                OpenRouterHoldScope::Driver,
                "{class}"
            );
        }
    }

    #[test]
    fn throttle_and_host_policy_classes_hold_the_model() {
        for class in [
            "rate_limited",
            "no_compliant_provider",
            "unapproved_provider",
            "unverified_provider",
        ] {
            assert_eq!(hold_scope_for_class(class), OpenRouterHoldScope::Model, "{class}");
            assert_eq!(
                hold_scope_for_message(failure_message_for_class(class).unwrap()),
                OpenRouterHoldScope::Model,
                "{class}"
            );
        }
    }

    #[test]
    fn unknown_messages_hold_the_driver() {
        assert_eq!(
            hold_scope_for_message("429: quota exhausted"),
            OpenRouterHoldScope::Driver
        );
        assert_eq!(hold_scope_for_class("unknown"), OpenRouterHoldScope::Driver);
    }
}
