//! Antigravity/Google error vocabulary. Eligibility-service failure was
//! captured in the permission study's incidental observations. The CLI carries
//! QUOTA_EXHAUSTED and "You have exhausted your quota on this model."
//! (agy 1.5.9 / 1.5.20). Google RPC status spellings are accepted alongside prose.
//! These are error strings, not arbitrary pane history or successful output.

use crate::WorkerErrorClass;
use crate::provider_limit::{
    ProviderLimitKind, ProviderLimitSignal, contains_any, has_status_token, latest_error_record, signal_from_text,
};
use boss_engine_utils::epoch_time::now_epoch_secs;

pub(super) fn extract_agy_provider_limit(text: &str, now_epoch_s: i64) -> Option<ProviderLimitSignal> {
    // Kind, message and reset all come from the current (latest) error
    // record; an earlier throttle or quota line must not decide the kind of a
    // later, different failure.
    let text = latest_error_record(text);
    let lower = text.to_ascii_lowercase();
    let has_quota_wording = contains_any(
        &lower,
        &[
            "quota_exhausted",
            "quota exhausted",
            "quota_exceeded",
            "quota exceeded",
            "quota has been exceeded",
            "quota has been exhausted",
            "exhausted your quota",
        ],
    );
    // Google's per-minute / per-second throttle uses quota wording
    // (`Quota exceeded for quota metric '… per minute'`). That is a
    // short-window rate limit, not an exhausted daily/account quota.
    if has_quota_wording
        && contains_any(
            &lower,
            &[
                "per minute",
                "perminute",
                "per_minute",
                "per second",
                "retrydelay",
                "retry in",
            ],
        )
    {
        return Some(signal_from_text(ProviderLimitKind::RateLimit, text, now_epoch_s));
    }
    if contains_any(
        &lower,
        &[
            "quota_exhausted",
            "quota exhausted",
            "quota has been exhausted",
            "exhausted your quota",
            "subscription limit for this account is used up",
            "quota reached",
            "individual quota reached",
        ],
    ) || (has_quota_wording && contains_any(&lower, &["per day", "perday", "per_day"]))
    {
        return Some(signal_from_text(ProviderLimitKind::QuotaExhausted, text, now_epoch_s));
    }
    let has_429 = has_status_token(&lower, "429") || contains_any(&lower, &["http 429", "code 429", "(code 429)"]);
    let has_resource_exhausted = lower.contains("resource_exhausted") || lower.contains("resourceexhausted");
    let has_rate_limit = contains_any(&lower, &["rate limit", "rate_limit", "too many requests"]);
    let has_reset_or_retry = parse_reset_or_retry_present(text, now_epoch_s);
    // Bare RESOURCE_EXHAUSTED is not a limit signal; it is only one when
    // combined with 429 / rate-limit wording or a parsed reset/retry duration.
    if has_429 || has_rate_limit || (has_resource_exhausted && (has_429 || has_rate_limit || has_reset_or_retry)) {
        return Some(signal_from_text(ProviderLimitKind::RateLimit, text, now_epoch_s));
    }
    None
}

fn parse_reset_or_retry_present(text: &str, now_epoch_s: i64) -> bool {
    let (reset, retry) = boss_engine_utils::reset_time::parse_reset_fields(text, now_epoch_s);
    reset.is_some() || retry.is_some()
}

pub(super) fn classify_agy_error(text: &str) -> WorkerErrorClass {
    let now = now_epoch_secs();
    if let Some(signal) = extract_agy_provider_limit(text, now) {
        return signal.worker_error_class(now);
    }
    // Quota / rate-limit vocabulary lives only in `extract_agy_provider_limit`
    // above; everything it recognised has already returned.
    let lower = text.to_ascii_lowercase();
    // Keep status-code boundaries: JSON punctuation and line wraps are OK,
    // but 5000, an identifier, or a path containing 500 must not imply HTTP 500.
    let has_status = |code: &str| has_status_token(&lower, code);
    let has = |markers: &[&str]| contains_any(&lower, markers);

    if has(&["eligibility check failed"]) && has_status("500") {
        return WorkerErrorClass::EligibilityServiceFailure;
    }
    if has(&[
        "unauthenticated",
        "authentication required",
        "authentication failed",
        "invalid_grant",
        "permission_denied",
        "permissiondenied",
        "invalid_argument",
        "invalidargument",
        "invalid api key",
        "api key not valid",
        "not eligible",
        "prompt is too long",
        "exceeds the maximum number of tokens",
    ]) || ["400", "401", "403"].iter().any(|code| has_status(code))
    {
        return WorkerErrorClass::Permanent;
    }
    if has(&[
        "internal server error",
        "service unavailable",
        "deadline_exceeded",
        "deadlineexceeded",
        "deadline exceeded",
        "connection reset",
        "econnreset",
        "connection refused",
        "econnrefused",
        "unexpected eof",
        "timed out",
    ]) || ["500", "502", "503", "504"].iter().any(|code| has_status(code))
    {
        return WorkerErrorClass::Transient;
    }
    WorkerErrorClass::Indeterminate
}

#[cfg(test)]
mod tests {
    use crate::{AgentDriver, WorkerErrorClass, agy::AgyDriver};

    #[test]
    fn pretty_printed_rpc_body_is_quota_with_reset() {
        let body = "{\n  \"error\": {\n    \"status\": \"RESOURCE_EXHAUSTED\",\n    \"reason\": \"QUOTA_EXHAUSTED\",\n    \"quotaResetDelay\": \"52h32m50s\"\n  }\n}";
        let signal = AgyDriver::default().extract_provider_limit(body, 0).expect("signal");
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.reset_epoch_s, Some(52 * 3600 + 32 * 60 + 50));
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn final_exhaustion_after_an_earlier_throttle_is_quota() {
        let log = "errorreport.go:1 agent executor error: Quota exceeded for metric per minute. RetryDelay: 8s\n\
                   errorreport.go:2 agent executor error: QUOTA_EXHAUSTED: You have exhausted your quota on this model.";
        let signal = AgyDriver::default().extract_provider_limit(log, 0).unwrap();
        assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
        assert!(signal.provider_message.contains("QUOTA_EXHAUSTED"), "{signal:?}");
        assert_eq!(signal.retry_after_secs, None);
    }

    #[test]
    fn final_non_quota_fatal_after_an_earlier_quota_line_is_not_a_limit() {
        let log = "errorreport.go:1 agent executor error: quota reached. Resets in 3h\n\
                   errorreport.go:2 agent executor error: invalid_argument: bad request";
        assert!(AgyDriver::default().extract_provider_limit(log, 0).is_none());
    }

    #[test]
    fn quota_is_distinct_and_wins_over_retryable_wrappers() {
        for error in [
            "You have exhausted your quota on this model.",
            "Quota exhausted",
            "The subscription limit for this account is used up; it resets in 5h",
            "QUOTA_EXHAUSTED: retry after reset",
            "Quota exceeded for quota metric 'Generate Content API requests per day'",
            "Eligibility check failed: 500 Internal Server Error: QUOTA_EXHAUSTED",
        ] {
            assert_eq!(
                AgyDriver::default().classify_error(error),
                WorkerErrorClass::QuotaExhausted,
                "{error}"
            );
        }
    }

    #[test]
    fn short_window_quota_wording_is_transient_rate_limit() {
        let driver = AgyDriver::default();
        for error in [
            "Quota exceeded for quota metric 'Generate Content API requests per minute' and limit '… per minute …'",
            "rpc error: code = ResourceExhausted desc = Quota exceeded for quota metric 'Generate Content API requests per minute'",
            "RESOURCE_EXHAUSTED: Quota exceeded RetryDelay: 8s",
            "quota exceeded, retry in 20s",
            "Quota exceeded for quota metric GenerateContentRequestsPerMinutePerProject",
        ] {
            assert_eq!(driver.classify_error(error), WorkerErrorClass::Transient, "{error}");
        }
    }

    #[test]
    fn generic_quota_exceeded_without_exhaustion_or_window_is_not_quota() {
        let driver = AgyDriver::default();
        assert_eq!(
            driver.classify_error("rpc error: code = ResourceExhausted desc = Quota exceeded"),
            WorkerErrorClass::Indeterminate
        );
        assert_eq!(
            driver.classify_error("Your image generation quota has been exceeded. Please try again later."),
            WorkerErrorClass::Indeterminate
        );
    }

    #[test]
    fn resource_exhausted_is_quota_only_with_exhaustion_language() {
        let driver = AgyDriver::default();
        assert_eq!(
            driver.classify_error("rpc error: code = ResourceExhausted desc = You have exhausted your quota"),
            WorkerErrorClass::QuotaExhausted
        );
        assert_eq!(
            driver.classify_error("HTTP 429: RESOURCE_EXHAUSTED"),
            WorkerErrorClass::Transient
        );
        assert_eq!(
            driver.classify_error("RESOURCE_EXHAUSTED"),
            WorkerErrorClass::Indeterminate
        );
    }

    #[test]
    fn eligibility_service_failure_is_distinct_from_denied_entitlement() {
        let driver = AgyDriver::default();
        for error in [
            "Eligibility check failed: failed to fetch user info: 500 Internal Server Error",
            "ELIGIBILITY CHECK FAILED: failed to fetch user info:\n500",
        ] {
            assert_eq!(
                driver.classify_error(error),
                WorkerErrorClass::EligibilityServiceFailure
            );
        }
        assert_eq!(
            driver.classify_error("Eligibility check failed: 403 not eligible"),
            WorkerErrorClass::Permanent
        );
        assert_eq!(
            driver.classify_error("Eligibility check failed"),
            WorkerErrorClass::Indeterminate
        );
    }

    #[test]
    fn google_auth_and_request_failures_are_permanent() {
        for error in [
            "UNAUTHENTICATED: invalid credentials",
            "Authentication required. Please visit the URL to log in:",
            "invalid_grant: Token has been expired or revoked",
            "PERMISSION_DENIED: account not eligible",
            "rpc error: code = InvalidArgument",
            "HTTP 401 Unauthorized",
            "API key not valid. Please pass a valid API key.",
            "input token count exceeds the maximum number of tokens allowed",
            "authentication failed after request timed out",
        ] {
            assert_eq!(
                AgyDriver::default().classify_error(error),
                WorkerErrorClass::Permanent,
                "{error}"
            );
        }
    }

    #[test]
    fn eligibility_failure_recognises_trailing_period_and_equals_delimiters() {
        let driver = AgyDriver::default();
        for error in [
            "Eligibility check failed: failed to fetch user info: 500.",
            "Eligibility check failed status=500",
        ] {
            assert_eq!(
                driver.classify_error(error),
                WorkerErrorClass::EligibilityServiceFailure,
                "{error}"
            );
        }
    }

    #[test]
    fn transient_and_unknown_errors_keep_bounded_recovery() {
        let driver = AgyDriver::default();
        for error in [
            "HTTP 429 Too Many Requests",
            "HTTP 429: RESOURCE_EXHAUSTED",
            "503 Service Unavailable",
            "500",
            r#"{"code":503,"status":"UNAVAILABLE"}"#,
            "model returned an error (code 429)",
            "rpc error: code = DeadlineExceeded",
            "connection reset by peer",
            "request timed out",
            "status=500",
            "code=429;",
            "upstream failed with 503.",
        ] {
            assert_eq!(driver.classify_error(error), WorkerErrorClass::Transient, "{error}");
        }
        for error in [
            "",
            "unknown vendor error",
            "RESOURCE_EXHAUSTED",
            "rpc error: code = ResourceExhausted",
            "quota available",
            "5000",
            "file /tmp/500",
            "Eligibility check failed: code 1500",
        ] {
            assert_eq!(driver.classify_error(error), WorkerErrorClass::Indeterminate, "{error}");
        }
    }

    /// Captured from a production agy 1.5.20 run on 2026-11-30: the account
    /// hit its individual usage quota and the CLI wrote this to
    /// `control/agy.log`. Not a shipped template.
    const AGY_QUOTA_INCIDENT_LOG: &str = include_str!("testdata/quota_exhausted_incident.log");

    #[test]
    fn incident_individual_quota_reached_is_quota_exhausted_with_reset() {
        use crate::ProviderLimitKind;
        let driver = AgyDriver::default();
        let now = 1_764_000_000;
        let signal = driver
            .extract_provider_limit(AGY_QUOTA_INCIDENT_LOG, now)
            .expect("incident log is a quota signal");
        assert_eq!(signal.kind, ProviderLimitKind::QuotaExhausted);
        assert_eq!(signal.reset_epoch_s, Some(now + 189_170));
        assert_eq!(signal.retry_after_secs, Some(189_170));
        assert!(signal.provider_message.contains("Individual quota reached"));
        assert_eq!(
            driver.classify_error(AGY_QUOTA_INCIDENT_LOG),
            WorkerErrorClass::QuotaExhausted
        );
    }

    #[test]
    fn last_error_lines_reads_agy_log_and_drops_credentials() {
        use super::super::home::{AGY_HOMES_ROOT_ENV, log_file_for_run};
        use super::super::test_environment::EnvGuard;
        let tmp = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(&[(AGY_HOMES_ROOT_ENV, tmp.path().to_str().unwrap())]);
        let run_id = "run-quota-incident";
        let path = log_file_for_run(run_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = format!("Authorization: Bearer secret-token\napi_key=sk-ant-secret\n{AGY_QUOTA_INCIDENT_LOG}");
        std::fs::write(&path, body).unwrap();
        let lines = AgyDriver::default().last_error_lines(run_id).expect("log tail");
        assert!(lines.contains("Individual quota reached"));
        assert!(lines.contains("Resets in 52h32m50s"));
        let lower = lines.to_ascii_lowercase();
        assert!(!lower.contains("bearer"));
        assert!(!lower.contains("sk-ant-"));
        assert!(!lower.contains("api_key"));
    }
}
