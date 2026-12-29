//! Shared GitHub App RS256 JWT signing and installation-token exchange.
//!
//! **Secret handling:** private keys, JWTs, and installation tokens are never
//! logged. [`AppCreds`] intentionally does not implement `Debug`.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use http_retry::{RetrySettings, SendOutcome, retry_loop, send_attempt};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// GitHub allows JWT lifetimes up to 10 minutes; 9 gives clock-skew slack on
/// both ends.
pub const JWT_TTL_SECS: u64 = 9 * 60;

/// GitHub App credentials.
///
/// Does not implement `Debug` to prevent accidental logging of the private key.
pub struct AppCreds {
    pub app_id: String,
    /// RSA private key in PEM format (PKCS#1 or PKCS#8). Never log.
    pub private_key_pem: String,
    /// Optional pre-configured installation ID. When `None`,
    /// [`acquire_installation_token`] discovers it via the GitHub API.
    pub installation_id: Option<String>,
}

/// Sign a 9-minute GitHub App JWT with the given RSA private key.
///
/// The key must be PKCS#1 or PKCS#8 PEM-encoded RSA. The issued-at time is
/// back-dated 60 seconds to absorb clock skew between the signing host and
/// GitHub's servers.
pub fn build_jwt(app_id: &str, private_key_pem: &[u8]) -> Result<String> {
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .context("system clock is before UNIX epoch")?;
    build_jwt_at(app_id, private_key_pem, iat)
}

/// [`build_jwt`] with the issued-at timestamp injected so tests can pin it.
pub fn build_jwt_at(app_id: &str, private_key_pem: &[u8], iat: u64) -> Result<String> {
    let key = EncodingKey::from_rsa_pem(private_key_pem)
        .context("parse GitHub App private key (must be PKCS#1 or PKCS#8 PEM-encoded RSA)")?;

    #[derive(Serialize)]
    struct Claims<'a> {
        iat: u64,
        exp: u64,
        iss: &'a str,
    }
    let claims = Claims {
        iat: iat.saturating_sub(60),
        exp: iat + JWT_TTL_SECS,
        iss: app_id,
    };
    let header = Header::new(Algorithm::RS256);
    encode(&header, &claims, &key).context("sign GitHub App JWT (RS256)")
}

/// URL for `GET /repos/{owner}/{repo}/installation`.
pub fn installation_url(base_url: &str, owner_repo: &str) -> String {
    format!("{}/repos/{}/installation", base_url.trim_end_matches('/'), owner_repo)
}

/// URL for `POST /app/installations/{installation_id}/access_tokens`.
pub fn access_tokens_url(base_url: &str, installation_id: &str) -> String {
    format!(
        "{}/app/installations/{}/access_tokens",
        base_url.trim_end_matches('/'),
        installation_id
    )
}

#[derive(Deserialize)]
struct InstallationResponse {
    id: u64,
}

#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
}

/// Parse the numeric installation ID from `GET /repos/{owner}/{repo}/installation`.
pub fn parse_installation_id(bytes: &[u8]) -> Result<String> {
    let parsed: InstallationResponse = serde_json::from_slice(bytes)?;
    Ok(parsed.id.to_string())
}

/// Parse the installation access token from `POST /app/installations/{id}/access_tokens`.
pub fn parse_installation_token(bytes: &[u8]) -> Result<String> {
    let parsed: InstallationTokenResponse = serde_json::from_slice(bytes)?;
    Ok(parsed.token)
}

/// Shared context for GitHub App API requests made with the same JWT and
/// retry policy.
struct GithubJsonContext<'a> {
    client: &'a reqwest::Client,
    jwt: &'a str,
    user_agent: &'a str,
    settings: &'a RetrySettings<'a>,
}

/// Discover the GitHub App installation for `owner_repo` via the GitHub API.
pub async fn discover_installation_id(
    owner_repo: &str,
    jwt: &str,
    base_url: &str,
    client: &reqwest::Client,
    user_agent: &str,
    settings: &RetrySettings<'_>,
) -> Result<String> {
    let url = installation_url(base_url, owner_repo);
    let what = format!("GET /repos/{owner_repo}/installation");
    let ctx = GithubJsonContext {
        client,
        jwt,
        user_agent,
        settings,
    };
    let bytes = send_github_json(
        &ctx,
        Method::GET,
        &url,
        "discovering the GitHub App installation",
        &what,
    )
    .await?;
    parse_installation_id(&bytes).with_context(|| format!("parsing {what} response"))
}

/// Exchange the App JWT for a short-lived installation access token.
pub async fn exchange_for_installation_token(
    installation_id: &str,
    jwt: &str,
    base_url: &str,
    client: &reqwest::Client,
    user_agent: &str,
    settings: &RetrySettings<'_>,
) -> Result<String> {
    let url = access_tokens_url(base_url, installation_id);
    let what = format!("POST /app/installations/{installation_id}/access_tokens");
    let ctx = GithubJsonContext {
        client,
        jwt,
        user_agent,
        settings,
    };
    let bytes = send_github_json(
        &ctx,
        Method::POST,
        &url,
        "exchanging a GitHub App JWT for an installation token",
        &what,
    )
    .await?;
    parse_installation_token(&bytes).context("parsing installation token response")
}

/// Sign a JWT, optionally discover the installation ID, and exchange it for a
/// short-lived installation access token.
pub async fn acquire_installation_token(
    creds: &AppCreds,
    owner_repo: &str,
    base_url: &str,
    user_agent: &str,
    settings: &RetrySettings<'_>,
) -> Result<String> {
    http_retry::ensure_rustls_provider();
    let client = reqwest::Client::new();
    let jwt = build_jwt(&creds.app_id, creds.private_key_pem.as_bytes())?;
    let installation_id = match &creds.installation_id {
        Some(id) => id.clone(),
        None => discover_installation_id(owner_repo, &jwt, base_url, &client, user_agent, settings).await?,
    };
    exchange_for_installation_token(&installation_id, &jwt, base_url, &client, user_agent, settings).await
}

async fn send_github_json(
    ctx: &GithubJsonContext<'_>,
    method: Method,
    url: &str,
    operation: &'static str,
    what: &str,
) -> Result<Vec<u8>> {
    let is_write = method != Method::GET;
    let outcome = retry_loop(
        ctx.settings,
        |_attempt, timeout| {
            let request = ctx
                .client
                .request(method.clone(), url)
                .timeout(timeout)
                .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header(reqwest::header::USER_AGENT, ctx.user_agent)
                .bearer_auth(ctx.jwt);
            send_attempt(request, is_write)
        },
        |notice| {
            warn!(
                attempt = notice.attempt,
                max_attempts = notice.max_attempts,
                operation,
                cause = %notice.cause,
                delay_ms = notice.delay.as_millis() as u64,
                "retrying GitHub API call"
            );
        },
    )
    .await;

    match outcome {
        SendOutcome::Success(bytes) => Ok(bytes),
        SendOutcome::Timeout { attempts } => bail!("{what} timed out after {attempts} attempts"),
        SendOutcome::Transport { error, .. } => Err(error).context(what.to_owned()),
        SendOutcome::Body { error, .. } => Err(error).with_context(|| format!("reading {what} response body")),
        SendOutcome::Http { status, body, .. } => {
            let snippet = truncate_response_body(String::from_utf8_lossy(&body).trim(), 300);
            bail!("{what} returned HTTP {status}: {snippet}");
        }
    }
}

fn truncate_response_body(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
    use serde::Deserialize;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const TEST_ONLY_RSA_KEY_NOT_A_SECRET_PRIVATE_PEM: &str =
        include_str!("test_fixtures/test_only_rsa_key_not_a_secret.pem");
    const TEST_ONLY_RSA_KEY_NOT_A_SECRET_PUBLIC_PEM: &str =
        include_str!("test_fixtures/test_only_rsa_key_not_a_secret.pub.pem");

    fn test_settings() -> RetrySettings<'static> {
        RetrySettings {
            max_attempts: 3,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            jitter: false,
            not_found_base_delay: None,
            remaining: None,
            request_timeout: Some(Duration::from_secs(5)),
        }
    }

    #[test]
    fn build_jwt_produces_rs256_token_with_correct_claims() {
        let iat: u64 = 1_700_000_000;
        let token = build_jwt_at("1234", TEST_ONLY_RSA_KEY_NOT_A_SECRET_PRIVATE_PEM.as_bytes(), iat).unwrap();

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&["1234"]);
        validation.validate_exp = false;

        #[derive(Deserialize)]
        struct Claims {
            iat: u64,
            exp: u64,
            iss: String,
        }
        let key = DecodingKey::from_rsa_pem(TEST_ONLY_RSA_KEY_NOT_A_SECRET_PUBLIC_PEM.as_bytes()).unwrap();
        let decoded = decode::<Claims>(&token, &key, &validation).unwrap();
        assert_eq!(decoded.claims.iss, "1234");
        assert_eq!(decoded.claims.iat, iat - 60, "iat is back-dated 60s for clock skew");
        assert_eq!(decoded.claims.exp, iat + JWT_TTL_SECS);
    }

    #[test]
    fn build_jwt_rejects_garbage_pem() {
        let err = build_jwt_at("42", b"not a pem", 1_000_000).unwrap_err();
        assert!(
            err.to_string().contains("private key"),
            "error should mention private key: {err}"
        );
    }

    #[tokio::test]
    async fn discover_installation_id_parses_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/installation"))
            .and(header("authorization", "Bearer test-jwt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 42 })))
            .mount(&server)
            .await;

        http_retry::ensure_rustls_provider();
        let client = reqwest::Client::new();
        let id = discover_installation_id(
            "owner/repo",
            "test-jwt",
            &server.uri(),
            &client,
            "test-ua",
            &test_settings(),
        )
        .await
        .unwrap();
        assert_eq!(id, "42");
    }

    #[tokio::test]
    async fn discover_installation_id_non_2xx_is_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/installation"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{\"message\":\"Not Found\"}"))
            .mount(&server)
            .await;

        http_retry::ensure_rustls_provider();
        let client = reqwest::Client::new();
        let err = discover_installation_id(
            "owner/repo",
            "test-jwt",
            &server.uri(),
            &client,
            "test-ua",
            &test_settings(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("404"), "error should include status: {msg}");
        assert!(msg.contains("Not Found"), "error should include body excerpt: {msg}");
        assert!(
            msg.contains("owner/repo"),
            "error should include the queried repo slug: {msg}"
        );
        let label = msg.split(" returned HTTP").next().expect("HTTP error label");
        assert!(
            !label.contains('{'),
            "error label should interpolate the repo slug rather than leave a placeholder: {msg}"
        );
    }

    #[tokio::test]
    async fn exchange_for_installation_token_returns_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/99/access_tokens"))
            .and(header("authorization", "Bearer signed-jwt"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "token": "ghs_secret" })))
            .mount(&server)
            .await;

        http_retry::ensure_rustls_provider();
        let client = reqwest::Client::new();
        let token =
            exchange_for_installation_token("99", "signed-jwt", &server.uri(), &client, "test-ua", &test_settings())
                .await
                .unwrap();
        assert_eq!(token, "ghs_secret");
    }

    #[tokio::test]
    async fn exchange_for_installation_token_non_2xx_is_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/99/access_tokens"))
            .respond_with(ResponseTemplate::new(401).set_body_string("{\"message\":\"Bad credentials\"}"))
            .mount(&server)
            .await;

        http_retry::ensure_rustls_provider();
        let client = reqwest::Client::new();
        let err = exchange_for_installation_token("99", "bad-jwt", &server.uri(), &client, "test-ua", &test_settings())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("401"), "error should include status: {msg}");
        assert!(
            msg.contains("Bad credentials"),
            "error should include body excerpt: {msg}"
        );
    }

    #[tokio::test]
    async fn acquire_installation_token_uses_configured_installation_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/77/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "token": "ghs_acquired" })))
            .mount(&server)
            .await;

        let creds = AppCreds {
            app_id: "app-123".into(),
            private_key_pem: TEST_ONLY_RSA_KEY_NOT_A_SECRET_PRIVATE_PEM.into(),
            installation_id: Some("77".into()),
        };
        let token = acquire_installation_token(&creds, "owner/repo", &server.uri(), "test-ua", &test_settings())
            .await
            .unwrap();
        assert_eq!(token, "ghs_acquired");
    }

    #[tokio::test]
    async fn acquire_installation_token_discovers_installation_when_id_absent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/installation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 55 })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/app/installations/55/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "token": "ghs_discovered" })))
            .mount(&server)
            .await;

        let creds = AppCreds {
            app_id: "app-456".into(),
            private_key_pem: TEST_ONLY_RSA_KEY_NOT_A_SECRET_PRIVATE_PEM.into(),
            installation_id: None,
        };
        let token = acquire_installation_token(&creds, "owner/repo", &server.uri(), "test-ua", &test_settings())
            .await
            .unwrap();
        assert_eq!(token, "ghs_discovered");
    }
}
