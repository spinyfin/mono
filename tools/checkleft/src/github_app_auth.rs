//! GitHub App installation-token credential support for the Check Runs fallback.
//!
//! Reads `CHECKS_GITHUB_APP_ID`, `CHECKS_GITHUB_APP_PRIVATE_KEY`, and optional
//! `CHECKS_GITHUB_INSTALLATION_ID`, then delegates JWT signing, installation
//! discovery, and token exchange to [`github_app_auth`].
//!
//! **Secret handling:** private keys and tokens are never logged. `AppCreds`
//! does not implement `Debug`; the acquired token is returned as an opaque
//! `String`.

use std::time::{Duration, Instant};

use anyhow::Result;
pub use github_app_auth::{AppCreds, build_jwt, build_jwt_at};
use http_retry::RetrySettings;

use crate::github_http::{GITHUB_API_TIMEOUT, GithubRetryPolicy};

/// `CHECKS_GITHUB_APP_ID`: GitHub App numeric ID.
pub const CHECKS_GITHUB_APP_ID_ENV: &str = "CHECKS_GITHUB_APP_ID";
/// `CHECKS_GITHUB_APP_PRIVATE_KEY`: RSA private key for the GitHub App (PEM-encoded).
pub const CHECKS_GITHUB_APP_PRIVATE_KEY_ENV: &str = "CHECKS_GITHUB_APP_PRIVATE_KEY";
/// `CHECKS_GITHUB_INSTALLATION_ID`: optional installation ID override. When absent,
/// the installation is discovered via `GET /repos/{owner}/{repo}/installation`.
pub const CHECKS_GITHUB_INSTALLATION_ID_ENV: &str = "CHECKS_GITHUB_INSTALLATION_ID";

/// Read GitHub App credentials from env vars.
///
/// Returns `None` if either required var (`CHECKS_GITHUB_APP_ID` or
/// `CHECKS_GITHUB_APP_PRIVATE_KEY`) is absent or empty.
pub fn read_app_creds_from_env() -> Option<AppCreds> {
    let app_id = std::env::var(CHECKS_GITHUB_APP_ID_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let private_key_pem = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let installation_id = std::env::var(CHECKS_GITHUB_INSTALLATION_ID_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    Some(AppCreds {
        app_id: app_id.trim().to_owned(),
        private_key_pem,
        installation_id: installation_id.map(|s| s.trim().to_owned()),
    })
}

/// Acquire a short-lived GitHub App installation access token for `owner_repo`.
///
/// Returns `Ok(None)` when the App credential env vars are not set. Returns
/// `Ok(Some(token))` on success, or `Err` when creds are present but signing or
/// token exchange fails.
///
/// Installation discovery and token exchange each receive a fresh retry
/// budget, matching `github_request`'s per-call budget semantics.
pub async fn acquire_installation_token(owner_repo: &str, base_url: &str) -> Result<Option<String>> {
    let Some(creds) = read_app_creds_from_env() else {
        return Ok(None);
    };
    http_retry::ensure_rustls_provider();
    let jwt = build_jwt(&creds.app_id, creds.private_key_pem.as_bytes())?;
    let retry = GithubRetryPolicy::production();
    let token = acquire_token_with_separate_budgets(
        &jwt,
        creds.installation_id.as_deref(),
        owner_repo,
        base_url,
        &retry,
        GITHUB_API_TIMEOUT,
        Instant::now,
    )
    .await?;
    Ok(Some(token))
}

async fn acquire_token_with_separate_budgets(
    jwt: &str,
    configured_installation_id: Option<&str>,
    owner_repo: &str,
    base_url: &str,
    retry: &GithubRetryPolicy,
    request_timeout: Duration,
    now: impl Fn() -> Instant,
) -> Result<String> {
    let client = reqwest::Client::new();
    let installation_id = match configured_installation_id {
        Some(id) => id.to_owned(),
        None => {
            let started = now();
            let remaining = || retry.budget.saturating_sub(now().saturating_duration_since(started));
            let settings = RetrySettings {
                max_attempts: retry.max_attempts,
                base_delay: retry.base_delay,
                max_delay: retry.max_delay,
                jitter: retry.jitter,
                not_found_base_delay: None,
                remaining: Some(&remaining),
                request_timeout: Some(request_timeout),
            };
            github_app_auth::discover_installation_id(owner_repo, jwt, base_url, &client, "checkleft-cli", &settings)
                .await?
        }
    };
    let started = now();
    let remaining = || retry.budget.saturating_sub(now().saturating_duration_since(started));
    let settings = RetrySettings {
        max_attempts: retry.max_attempts,
        base_delay: retry.base_delay,
        max_delay: retry.max_delay,
        jitter: retry.jitter,
        not_found_base_delay: None,
        remaining: Some(&remaining),
        request_timeout: Some(request_timeout),
    };
    github_app_auth::exchange_for_installation_token(
        &installation_id,
        jwt,
        base_url,
        &client,
        "checkleft-cli",
        &settings,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;

    struct AdvanceClockRespond {
        clock_ms: Arc<AtomicU64>,
        advance_ms: u64,
        template: ResponseTemplate,
    }

    impl Respond for AdvanceClockRespond {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            self.clock_ms.fetch_add(self.advance_ms, Ordering::SeqCst);
            self.template.clone()
        }
    }

    struct SequenceRespond {
        attempts: Arc<AtomicU64>,
        first: ResponseTemplate,
        second: ResponseTemplate,
    }

    impl Respond for SequenceRespond {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first.clone()
            } else {
                self.second.clone()
            }
        }
    }

    #[test]
    fn read_app_creds_returns_none_when_vars_absent() {
        let before_id = std::env::var(CHECKS_GITHUB_APP_ID_ENV);
        let before_key = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV);
        if before_id.is_err() && before_key.is_err() {
            assert!(read_app_creds_from_env().is_none());
        }
    }

    #[tokio::test]
    async fn acquire_installation_token_returns_none_without_env_vars() {
        let id_set = std::env::var(CHECKS_GITHUB_APP_ID_ENV).is_ok_and(|v| !v.is_empty());
        let key_set = std::env::var(CHECKS_GITHUB_APP_PRIVATE_KEY_ENV).is_ok_and(|v| !v.is_empty());
        if !id_set && !key_set {
            let result = acquire_installation_token("owner/repo", "https://api.github.com")
                .await
                .unwrap();
            assert!(result.is_none());
        }
    }

    #[tokio::test]
    async fn discovery_elapsed_time_does_not_reduce_exchange_budget() {
        http_retry::ensure_rustls_provider();
        let origin = Instant::now();
        let clock_ms = Arc::new(AtomicU64::new(0));
        let exchange_attempts = Arc::new(AtomicU64::new(0));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/installation"))
            .respond_with(AdvanceClockRespond {
                clock_ms: Arc::clone(&clock_ms),
                // Consume 9990ms of a 10s budget during discovery; if the
                // exchange shared this clock, only 10ms would remain (<= 20ms
                // base_delay), preventing the retry. Scaling the fake budget
                // up keeps real HTTP requests from being clamped to 100ms.
                advance_ms: 9_990,
                template: ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 55 })),
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/app/installations/55/access_tokens"))
            .respond_with(SequenceRespond {
                attempts: Arc::clone(&exchange_attempts),
                first: ResponseTemplate::new(503).set_body_string("transient"),
                second: ResponseTemplate::new(201).set_body_json(serde_json::json!({ "token": "ghs_fresh_budget" })),
            })
            .mount(&server)
            .await;

        let retry = GithubRetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(20),
            jitter: false,
            budget: Duration::from_secs(10),
        };
        let token = acquire_token_with_separate_budgets(
            "test-jwt",
            None,
            "owner/repo",
            &server.uri(),
            &retry,
            Duration::from_secs(5),
            || origin + Duration::from_millis(clock_ms.load(Ordering::SeqCst)),
        )
        .await
        .expect("token exchange should get a fresh budget and retry after 503");

        assert_eq!(token, "ghs_fresh_budget");
        assert_eq!(exchange_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn acquire_token_uses_configured_installation_id() {
        http_retry::ensure_rustls_provider();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "token": "ghs_configured" })))
            .mount(&server)
            .await;

        let retry = GithubRetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(20),
            jitter: false,
            budget: Duration::from_secs(10),
        };
        let token = acquire_token_with_separate_budgets(
            "test-jwt",
            Some("77"),
            "owner/repo",
            &server.uri(),
            &retry,
            Duration::from_secs(5),
            Instant::now,
        )
        .await
        .expect("configured installation id should skip discovery and exchange directly");

        assert_eq!(token, "ghs_configured");
        let received = server.received_requests().await.expect("received requests");
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/app/installations/77/access_tokens");
    }
}
