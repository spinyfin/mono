//! Kiro CLI / KAS preflight and runtime error classification.
//!
//! Distinguishes remote-host exclusion, missing executable, unsupported CLI or
//! KAS version, missing or expired login (with the `kiro-cli login` remedy,
//! never launching a browser in an unattended pane), credit/quota exhaustion,
//! and transient network/service failures.
//!
//! Measured false positive on CLI 3.8.1: `chat_cli::auth: not logged in - no
//! valid token found` is logged repeatedly on healthy social-provider launches
//! and must never be used to classify a missing login.

use std::fmt;

use boss_engine_utils::epoch_time::now_epoch_secs;

use super::environment::{ADMITTED_KAS_VERSION, ADMITTED_KIRO_CLI_VERSION};
use crate::WorkerErrorClass;
use crate::provider_limit::{
    ProviderLimitKind, ProviderLimitSignal, contains_any, has_status_token, latest_error_record, signal_from_text,
};

/// Launcher log line emitted on social-provider logins even when authentication succeeds.
pub const FALSE_POSITIVE_BUILDER_TOKEN_LOG: &str = "chat_cli::auth: not logged in - no valid token found";

/// Actionable remedy included on every Kiro login failure.
pub const KIRO_LOGIN_REMEDY: &str = "run `kiro-cli login` in an interactive terminal on this Mac; Boss never opens a browser in an unattended worker pane";

/// Typed host/driver preflight failure categories required by the Kiro admission gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KiroPreflightFailureKind {
    /// Kiro is qualified for a local Mac only; remote hosts are explicitly unsupported.
    RemoteHostNotSupported,
    /// `kiro-cli` executable could not be found or is not an executable regular file.
    BinaryMissing,
    /// Installed `kiro-cli` or embedded KAS version has a different major or is below its qualified floor.
    UnsupportedVersion,
    /// Account is not signed in or refresh credentials have expired.
    LoginMissingOrExpired,
    /// Kiro credit allowance or account quota is exhausted.
    QuotaExhausted,
    /// Network or upstream service failure during preflight.
    NetworkFailure,
}

impl KiroPreflightFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RemoteHostNotSupported => "remote_host_not_supported",
            Self::BinaryMissing => "binary_missing",
            Self::UnsupportedVersion => "unsupported_version",
            Self::LoginMissingOrExpired => "login_missing_or_expired",
            Self::QuotaExhausted => "quota_exhausted",
            Self::NetworkFailure => "network_failure",
        }
    }

    pub fn worker_error_class(self) -> WorkerErrorClass {
        match self {
            Self::RemoteHostNotSupported
            | Self::BinaryMissing
            | Self::UnsupportedVersion
            | Self::LoginMissingOrExpired => WorkerErrorClass::Permanent,
            Self::QuotaExhausted => WorkerErrorClass::QuotaExhausted,
            Self::NetworkFailure => WorkerErrorClass::Transient,
        }
    }
}

/// Actionable preflight/admission error surfaced before a Kiro worker receives its brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroPreflightError {
    pub kind: KiroPreflightFailureKind,
    pub message: String,
    /// Only a real launch can verify recovery from an agent-server version refusal.
    pub requires_launch_verification: bool,
}

impl KiroPreflightError {
    pub fn new(kind: KiroPreflightFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            requires_launch_verification: false,
        }
    }

    pub fn remote_not_supported(context: &str) -> Self {
        Self::new(
            KiroPreflightFailureKind::RemoteHostNotSupported,
            format!(
                "kiro admission refused ({context}): remote worker hosts are not supported for Kiro (local Mac only)"
            ),
        )
    }

    pub fn binary_missing(detail: impl fmt::Display) -> Self {
        Self::new(
            KiroPreflightFailureKind::BinaryMissing,
            format!(
                "kiro admission refused (binary_missing): {detail}; install kiro-cli {ADMITTED_KIRO_CLI_VERSION} or later (same major) on this Mac or set BOSS_KIRO_BIN"
            ),
        )
    }

    pub fn unsupported_version(observed: impl fmt::Display) -> Self {
        Self::new(
            KiroPreflightFailureKind::UnsupportedVersion,
            format!(
                "kiro admission refused (unsupported_version): observed {observed}; requires kiro-cli >= {ADMITTED_KIRO_CLI_VERSION} (same major) / KAS >= {ADMITTED_KAS_VERSION} (same major)"
            ),
        )
    }

    pub fn unsupported_agent_server_version(observed: impl fmt::Display) -> Self {
        let mut error = Self::unsupported_version(observed);
        error.requires_launch_verification = true;
        error
    }

    pub fn login_missing(detail: impl fmt::Display) -> Self {
        Self::new(
            KiroPreflightFailureKind::LoginMissingOrExpired,
            format!("kiro admission refused (login_missing_or_expired): {detail}; {KIRO_LOGIN_REMEDY}"),
        )
    }

    pub fn quota_exhausted(detail: impl fmt::Display) -> Self {
        Self::new(
            KiroPreflightFailureKind::QuotaExhausted,
            format!("kiro admission refused (quota_exhausted): {detail}"),
        )
    }

    pub fn network_failure(detail: impl fmt::Display) -> Self {
        Self::new(
            KiroPreflightFailureKind::NetworkFailure,
            format!("kiro admission refused (network_failure): {detail}"),
        )
    }

    pub fn worker_error_class(&self) -> WorkerErrorClass {
        self.kind.worker_error_class()
    }

    /// Convert into an `anyhow::Error`, attaching a typed
    /// [`crate::DriverCredentialsUnavailable`] when the failure is a missing or
    /// expired host login so dispatch defers without consuming item retries.
    pub fn into_anyhow(self) -> anyhow::Error {
        if self.kind == KiroPreflightFailureKind::LoginMissingOrExpired {
            let reason = self.message.clone();
            anyhow::Error::new(self).context(crate::DriverCredentialsUnavailable::new("kiro", reason))
        } else {
            anyhow::Error::new(self)
        }
    }
}

impl fmt::Display for KiroPreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KiroPreflightError {}

/// Recover launch-only evidence from verifier stderr retained by local, host and spoke launchers.
/// JSON is decoded from the marker onward so surrounding runner diagnostics are harmless.
pub fn launch_refusal_from_diagnostics(raw: &str) -> Option<KiroPreflightError> {
    let (_, payload) = raw.split_once("BOSS_KIRO_LAUNCH_REFUSAL=")?;
    let value = serde_json::Deserializer::from_str(payload)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    if value["kind"].as_str()? != "unsupported_agent_server_version" {
        return None;
    }
    Some(KiroPreflightError::unsupported_agent_server_version(
        value["observed"].as_str()?,
    ))
}

/// Remove known benign log noise so social-provider logins are never misclassified as signed out.
pub fn strip_false_positive_auth_lines(raw: &str) -> String {
    let mut kept = Vec::new();
    for line in raw.lines() {
        if line
            .to_ascii_lowercase()
            .contains(&FALSE_POSITIVE_BUILDER_TOKEN_LOG.to_ascii_lowercase())
        {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Explicit login-missing or expired markers shared between preflight
/// classification and [`crate::KiroDriver::classify_auth_failure`].
/// Deliberately excludes generic `"unauthorized"` or bare `401` tokens so
/// ordinary non-auth errors or assistant prose cannot mark Kiro auth-failed.
pub(crate) const EXPLICIT_LOGIN_MARKERS: &[&str] = &[
    "login_missing_or_expired",
    "you are not logged in",
    "login now?",
    "not logged in.",
    "run `kiro-cli login`",
    "\"stage\":\"auth\"",
    "\"stage\": \"auth\"",
    "\"account\":null",
    "\"account\": null",
    "token has expired",
    "refresh token expired",
    "expired token",
    "re-authenticate",
    "authentication required",
    "unauthenticated",
    "invalid_grant",
    "kiro credentials missing or expired",
    "kiro credential store",
    "kiro credential database",
];

/// Classify `raw` as an explicit Kiro login failure using [`classify_preflight_output`]
/// after stripping known benign social-login noise. Unlike preflight's default
/// fallthrough for a failed `whoami` exit, returns `None` unless an explicit
/// login marker is present and [`classify_preflight_output`] agrees the failure
/// is [`KiroPreflightFailureKind::LoginMissingOrExpired`].
pub(crate) fn classify_explicit_login_failure(raw: &str) -> Option<String> {
    let cleaned = strip_false_positive_auth_lines(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !contains_any(&lower, EXPLICIT_LOGIN_MARKERS) {
        return None;
    }
    let preflight = classify_preflight_output(trimmed);
    if preflight.kind != KiroPreflightFailureKind::LoginMissingOrExpired {
        return None;
    }
    let line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| contains_any(&line.to_ascii_lowercase(), EXPLICIT_LOGIN_MARKERS))
        .unwrap_or(&preflight.message);
    Some(line.to_owned())
}

/// Classify a failed Kiro preflight or startup output into an actionable [`KiroPreflightError`].
pub fn classify_preflight_output(raw: &str) -> KiroPreflightError {
    let cleaned = strip_false_positive_auth_lines(raw);
    let trimmed = cleaned.trim();
    let lower = trimmed.to_ascii_lowercase();

    if contains_any(
        &lower,
        &[
            "remote worker hosts are not supported",
            "remote host is not supported",
            "remote_host_not_supported",
        ],
    ) {
        return KiroPreflightError::remote_not_supported(trimmed);
    }

    if let Some(signal) = extract_kiro_provider_limit(trimmed, now_epoch_secs())
        && signal.kind == ProviderLimitKind::QuotaExhausted
    {
        return KiroPreflightError::quota_exhausted(&signal.provider_message);
    }

    if contains_any(&lower, EXPLICIT_LOGIN_MARKERS) {
        return KiroPreflightError::login_missing(if trimmed.is_empty() {
            "CLI reported an unauthenticated session"
        } else {
            trimmed
        });
    }

    if contains_any(
        &lower,
        &[
            "connection refused",
            "econnrefused",
            "connection reset",
            "econnreset",
            "network is unreachable",
            "no route to host",
            "dns error",
            "failed to lookup address",
            "name or service not known",
            "temporary failure in name resolution",
            "timed out",
            "timeout",
            "tls handshake",
            "service unavailable",
            "502 bad gateway",
            "503 service unavailable",
            "504 gateway timeout",
        ],
    ) {
        return KiroPreflightError::network_failure(trimmed);
    }

    // Default unauthenticated `whoami` exit with no network indicator is treated as missing login.
    KiroPreflightError::login_missing(if trimmed.is_empty() {
        "CLI preflight failed to confirm an active Kiro login"
    } else {
        trimmed
    })
}

pub(super) fn extract_kiro_provider_limit(text: &str, now_epoch_s: i64) -> Option<ProviderLimitSignal> {
    let cleaned = strip_false_positive_auth_lines(text);
    let text = latest_error_record(&cleaned);
    let lower = text.to_ascii_lowercase();

    if contains_any(
        &lower,
        &[
            "credit_consumption_rate_exceeded",
            "insufficient credits",
            "out of credits",
            "credit limit",
            "credits exhausted",
            "monthly limit reached",
            "usage limit reached",
            "quota_exhausted",
            "quota exhausted",
            "exhausted your quota",
            "subscription limit",
        ],
    ) {
        return Some(signal_from_text(ProviderLimitKind::QuotaExhausted, text, now_epoch_s));
    }

    let has_429 = has_status_token(&lower, "429") || contains_any(&lower, &["http 429", "code 429", "status 429"]);
    let has_rate_limit = contains_any(
        &lower,
        &[
            "rate limit",
            "rate_limit",
            "throttlingexception",
            "too many requests",
            "slow down",
        ],
    );
    if has_429 || has_rate_limit {
        return Some(signal_from_text(ProviderLimitKind::RateLimit, text, now_epoch_s));
    }
    None
}

pub(super) fn classify_kiro_error(raw: &str) -> WorkerErrorClass {
    let cleaned = strip_false_positive_auth_lines(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return WorkerErrorClass::Indeterminate;
    }
    let now = now_epoch_secs();
    if let Some(signal) = extract_kiro_provider_limit(trimmed, now) {
        return signal.worker_error_class(now);
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_status = |code: &str| has_status_token(&lower, code);

    if contains_any(
        &lower,
        &[
            "remote_host_not_supported",
            "remote worker hosts are not supported",
            "binary_missing",
            "unsupported_version",
            "login_missing_or_expired",
            "token has expired",
            "refresh token expired",
            "expired token",
            "re-authenticate",
            "you are not logged in",
            "login now?",
            "not logged in.",
            "run `kiro-cli login`",
            "kiro credentials missing or expired",
            "unauthenticated",
            "authentication required",
            "authentication failed",
            "invalid_grant",
            "accessdeniedexception",
            "validationexception",
            "prompt is too long",
            "context window exceeded",
            "configuration integrity",
            "kiro permission relay failed",
        ],
    ) || ["400", "401", "403"].iter().any(|code| has_status(code))
    {
        return WorkerErrorClass::Permanent;
    }

    if contains_any(
        &lower,
        &[
            "internal server error",
            "service unavailable",
            "bad gateway",
            "gateway timeout",
            "connection reset",
            "econnreset",
            "connection refused",
            "econnrefused",
            "no route to host",
            "network is unreachable",
            "unexpected eof",
            "timed out",
            "serviceunavailableexception",
            "internalserverexception",
        ],
    ) || ["500", "502", "503", "504"].iter().any(|code| has_status(code))
    {
        return WorkerErrorClass::Transient;
    }

    WorkerErrorClass::Indeterminate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_consumption_throttle_is_quota_even_for_a_short_or_missing_hint() {
        for (hint, wait) in [
            ("retryAfterHintMs: 3600000", Some(3600)),
            ("retryAfterHintMs: 300000", Some(300)),
            ("", None),
        ] {
            let text = format!(
                "[ACPEventAdapter] warning\nhooks.trigger.sessionEndSemanticsChanged\nHTTP 429 ThrottlingException: ClientThrottleError: Too many requests\n  reason: CREDIT_CONSUMPTION_RATE_EXCEEDED\n  {hint}"
            );
            let signal = extract_kiro_provider_limit(&text, 100).unwrap();
            assert_eq!(signal.kind, ProviderLimitKind::QuotaExhausted);
            assert_eq!(signal.retry_after_secs, wait);
            assert_eq!(signal.reset_epoch_s, wait.map(|secs| 100 + secs as i64));
            assert!(signal.provider_message.starts_with("HTTP 429"), "{signal:?}");
        }
    }

    #[test]
    fn permission_relay_failure_is_a_permanent_driver_error() {
        assert_eq!(
            classify_kiro_error(
                "Kiro permission relay failed: approval for read_file (fs_read), turn identity-3, call identity-4 was never answered within 45 seconds"
            ),
            WorkerErrorClass::Permanent
        );
        assert_eq!(
            classify_kiro_error(
                "Kiro permission relay failed: approval for execute_bash (shell), turn first, call call was never answered; the permission adapter reported its own failure: hook crashed"
            ),
            WorkerErrorClass::Permanent
        );
    }
}
