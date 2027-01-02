//! Read-only App Store Connect REST API (`GET`-only) check adapter.
//!
//! Reuses `//tools/testflight` for credential loading (`AppStoreConnectCredentials`),
//! JWT minting (`testflight::mint_jwt`), API origin (`APP_STORE_CONNECT_API`), and
//! refresh interval (`DEFAULT_JWT_REFRESH_AFTER`). Only HTTP `GET` is ever issued.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use boss_runbook_format::CheckSpec;
use serde::Deserialize;
use serde_json::Value;
use testflight::{APP_STORE_CONNECT_API, AppStoreConnectCredentials, DEFAULT_JWT_REFRESH_AFTER, ProcessCommandRunner};
use tokio::sync::Mutex;

use crate::{
    CheckEvaluation, CheckUnavailableError, PollHint, RunbookSurfaceDisabled, SurfaceGuard, is_unavailable_http_status,
    join_api_url,
};

/// Default timeout for `asc_api` checks.
pub const DEFAULT_ASC_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum timeout for `asc_api` checks.
pub const MAX_ASC_TIMEOUT: Duration = Duration::from_secs(30);

/// Apple's error code when a pending Program License Agreement blocks API access.
pub const PLA_MISSING_OR_EXPIRED_CODE: &str = "FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED";

/// Raw HTTP response returned by an [`AscClient`].
#[derive(Debug, Clone)]
pub struct AscResponse {
    pub status: u16,
    pub body: String,
}

/// Read-only App Store Connect HTTP transport (strictly `GET`).
#[async_trait]
pub trait AscClient: Send + Sync {
    async fn get(&self, path_and_query: &str) -> Result<AscResponse>;
}

/// Supplies short-lived bearer JWTs for App Store Connect requests.
#[async_trait]
pub trait AscJwtSource: Send + Sync {
    async fn bearer_jwt(&self) -> Result<String>;
}

struct CachedJwt {
    token: String,
    minted_at: Instant,
}

/// Mints and caches App Store Connect JWTs by delegating to `testflight::mint_jwt`.
pub struct TestflightJwtSource {
    credentials: AppStoreConnectCredentials,
    refresh_after: Duration,
    cached: Mutex<Option<CachedJwt>>,
}

impl TestflightJwtSource {
    pub fn new(credentials: AppStoreConnectCredentials) -> Self {
        Self {
            credentials,
            refresh_after: DEFAULT_JWT_REFRESH_AFTER,
            cached: Mutex::new(None),
        }
    }

    pub fn with_refresh_after(mut self, refresh_after: Duration) -> Self {
        self.refresh_after = refresh_after;
        self
    }
}

#[async_trait]
impl AscJwtSource for TestflightJwtSource {
    async fn bearer_jwt(&self) -> Result<String> {
        let mut guard = self.cached.lock().await;
        if let Some(cached) = guard.as_ref()
            && cached.minted_at.elapsed() < self.refresh_after
        {
            return Ok(cached.token.clone());
        }
        let creds = self.credentials.clone();
        let token = tokio::task::spawn_blocking(move || testflight::mint_jwt(&ProcessCommandRunner, &creds))
            .await
            .context("App Store Connect JWT mint task failed")??;
        *guard = Some(CachedJwt {
            token: token.clone(),
            minted_at: Instant::now(),
        });
        Ok(token)
    }
}

/// Live `reqwest`-backed `GET`-only App Store Connect client.
pub struct HttpAscClient {
    base_url: String,
    http: reqwest::Client,
    jwt_source: Arc<dyn AscJwtSource>,
}

impl HttpAscClient {
    /// Build a client targeting Apple's production API origin (`testflight::APP_STORE_CONNECT_API`).
    pub fn production(jwt_source: Arc<dyn AscJwtSource>) -> Result<Self> {
        Self::with_base_url(APP_STORE_CONNECT_API, jwt_source)
    }

    /// Build a client with an explicit base URL (used for local `wiremock` tests).
    pub fn with_base_url(base_url: impl Into<String>, jwt_source: Arc<dyn AscJwtSource>) -> Result<Self> {
        http_retry::ensure_rustls_provider();
        let http = reqwest::Client::builder()
            .timeout(MAX_ASC_TIMEOUT)
            .build()
            .context("failed to build App Store Connect HTTP client")?;
        Ok(Self {
            base_url: base_url.into(),
            http,
            jwt_source,
        })
    }
}

#[async_trait]
impl AscClient for HttpAscClient {
    async fn get(&self, path_and_query: &str) -> Result<AscResponse> {
        let url = join_api_url(&self.base_url, path_and_query)?;
        let jwt = self.jwt_source.bearer_jwt().await?;
        let response = self
            .http
            .get(&url)
            .bearer_auth(jwt)
            .header("Accept", "application/vnd.api+json")
            .send()
            .await
            .with_context(|| format!("ASC GET {path_and_query}"))?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        Ok(AscResponse { status, body })
    }
}

/// Parsed subset of an App Store Connect build resource.
///
/// Expiry is read from Apple's separate `attributes.expired` boolean rather
/// than from `processingState`: a build can remain `processingState == "VALID"`
/// after TestFlight expires it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AscBuildSummary {
    pub id: String,
    pub version: String,
    pub processing_state: String,
    pub expired: bool,
    pub uploaded_date: Option<String>,
}

#[derive(Deserialize)]
struct AscBuildList {
    #[serde(default)]
    data: Vec<AscBuildResource>,
}

#[derive(Deserialize)]
struct AscBuildResource {
    id: String,
    #[serde(default)]
    attributes: AscBuildAttributes,
}

#[derive(Default, Deserialize)]
struct AscBuildAttributes {
    #[serde(default)]
    version: Option<String>,
    #[serde(default, rename = "processingState")]
    processing_state: Option<String>,
    #[serde(default)]
    expired: Option<bool>,
    #[serde(default, rename = "uploadedDate")]
    uploaded_date: Option<String>,
}

impl AscBuildResource {
    fn into_summary(self) -> AscBuildSummary {
        AscBuildSummary {
            id: self.id,
            version: self.attributes.version.unwrap_or_default(),
            processing_state: self.attributes.processing_state.unwrap_or_else(|| "UNKNOWN".to_owned()),
            expired: self.attributes.expired.unwrap_or(false),
            uploaded_date: self.attributes.uploaded_date,
        }
    }
}

#[derive(Deserialize)]
struct AscErrorList {
    #[serde(default)]
    errors: Vec<AscErrorItem>,
}

#[derive(Deserialize)]
struct AscErrorItem {
    #[serde(default)]
    code: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    title: String,
}

fn parse_asc_error(body: &str) -> Option<AscErrorItem> {
    serde_json::from_str::<AscErrorList>(body)
        .ok()
        .and_then(|list| list.errors.into_iter().next())
}

fn format_asc_error(status: u16, body: &str) -> String {
    if let Some(err) = parse_asc_error(body) {
        let code = if err.code.is_empty() {
            "HTTP_ERROR"
        } else {
            err.code.as_str()
        };
        let detail = if !err.detail.is_empty() { err.detail } else { err.title };
        if detail.is_empty() {
            format!("App Store Connect HTTP {status} ({code})")
        } else {
            format!("App Store Connect HTTP {status} ({code}): {detail}")
        }
    } else {
        format!("App Store Connect HTTP {status}")
    }
}

fn is_pla_agreement_error(status: u16, body: &str) -> bool {
    status == 403
        && parse_asc_error(body).is_some_and(|err| {
            err.code == PLA_MISSING_OR_EXPIRED_CODE
                || err.detail.contains("PLA Update available")
                || err.title.contains("PLA Update available")
        })
}

/// Read-only adapter implementing `asc_api` checks and S7 build lookups.
#[derive(Clone)]
pub struct AscApiAdapter {
    client: Arc<dyn AscClient>,
    surface_guard: Option<SurfaceGuard>,
}

impl AscApiAdapter {
    pub fn new(client: Arc<dyn AscClient>) -> Self {
        Self {
            client,
            surface_guard: None,
        }
    }

    pub fn with_surface_guard(mut self, guard: SurfaceGuard) -> Self {
        self.surface_guard = Some(guard);
        self
    }

    async fn get_checked(&self, path_and_query: &str) -> Result<AscResponse> {
        if let Some(guard) = &self.surface_guard
            && !guard()
        {
            return Err(RunbookSurfaceDisabled.into());
        }
        let response = self
            .client
            .get(path_and_query)
            .await
            .map_err(|err| anyhow::Error::from(CheckUnavailableError(format!("ASC transport error: {err}"))))?;
        if matches!(response.status, 401 | 403) && !is_pla_agreement_error(response.status, &response.body) {
            return Err(CheckUnavailableError(format!(
                "App Store Connect credential needs attention (HTTP {})",
                response.status
            ))
            .into());
        }
        Ok(response)
    }

    pub async fn evaluate(&self, spec: &CheckSpec) -> Result<CheckEvaluation> {
        if let Some(steps) = spec.parameters.get("steps").and_then(|v| v.as_array()) {
            return self.evaluate_sequence(steps).await;
        }
        let Some(endpoint) = spec.parameters.get("endpoint").and_then(|v| v.as_str()) else {
            return Ok(CheckEvaluation::fail_malformed(
                "asc_api check requires an 'endpoint' field",
            ));
        };
        let expect = spec.parameters.get("expect");
        let evidence = spec.parameters.get("evidence").and_then(|v| v.as_str());
        let (eval, _) = self.evaluate_single(endpoint, expect, evidence).await?;
        Ok(eval)
    }

    /// Resolve an App Store Connect numeric app id by exact `bundleId` match.
    pub async fn resolve_app_id(&self, bundle_id: &str) -> Result<Option<String>> {
        let path = format!("/apps?filter[bundleId]={bundle_id}&limit=200");
        let resp = self.get_checked(&path).await?;
        if resp.status == 404 {
            return Ok(None);
        }
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format_asc_error(resp.status, &resp.body)).into());
        }
        if resp.status >= 400 {
            bail!("{}", format_asc_error(resp.status, &resp.body));
        }
        let value: Value = serde_json::from_str(&resp.body).context("invalid App Store Connect apps response")?;
        let app_id = value
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("attributes")
                        .and_then(|a| a.get("bundleId"))
                        .and_then(Value::as_str)
                        == Some(bundle_id)
                })
            })
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(app_id)
    }

    /// Fetch a single build directly by its build number (`filter[version]={N}`).
    pub async fn lookup_build_by_number(&self, app_id: &str, build_number: u64) -> Result<Option<AscBuildSummary>> {
        let path = format!("/builds?filter[app]={app_id}&filter[version]={build_number}&limit=1");
        let resp = self.get_checked(&path).await?;
        if resp.status == 404 {
            return Ok(None);
        }
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format_asc_error(resp.status, &resp.body)).into());
        }
        if resp.status >= 400 {
            bail!("{}", format_asc_error(resp.status, &resp.body));
        }
        let list: AscBuildList =
            serde_json::from_str(&resp.body).context("invalid App Store Connect builds response")?;
        Ok(list.data.into_iter().next().map(AscBuildResource::into_summary))
    }

    /// Fetch up to 25 most recently uploaded builds for initial manual-start matching.
    pub async fn list_recent_builds(&self, app_id: &str, limit: usize) -> Result<Vec<AscBuildSummary>> {
        let limit = limit.clamp(1, 25);
        let path = format!("/builds?filter[app]={app_id}&sort=-uploadedDate&limit={limit}");
        let resp = self.get_checked(&path).await?;
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format_asc_error(resp.status, &resp.body)).into());
        }
        if resp.status >= 400 {
            bail!("{}", format_asc_error(resp.status, &resp.body));
        }
        let list: AscBuildList =
            serde_json::from_str(&resp.body).context("invalid App Store Connect builds response")?;
        Ok(list.data.into_iter().map(AscBuildResource::into_summary).collect())
    }

    /// Convert a build lookup result into a [`PollHint`] when Apple is still processing it.
    pub fn poll_hint_for_build(app_id: &str, build_number: u64, build: &AscBuildSummary) -> Vec<PollHint> {
        if build.processing_state == "PROCESSING" && !build.expired {
            vec![PollHint::AscBuild {
                app_id: app_id.to_owned(),
                build_number,
            }]
        } else {
            Vec::new()
        }
    }

    async fn evaluate_sequence(&self, steps: &[Value]) -> Result<CheckEvaluation> {
        let mut vars: BTreeMap<String, String> = BTreeMap::new();
        let mut summaries = Vec::new();
        for step in steps {
            let Some(raw_endpoint) = step.get("endpoint").and_then(Value::as_str) else {
                return Ok(CheckEvaluation::fail_malformed("asc_api step missing 'endpoint'"));
            };
            let endpoint = substitute_vars(raw_endpoint, &vars);
            let expect = step.get("expect");
            let evidence = step.get("evidence").and_then(Value::as_str);
            let (eval, captured) = self.evaluate_single(&endpoint, expect, evidence).await?;
            if eval.outcome != boss_engine_storage_values::runbook::CheckOutcome::Pass {
                return Ok(eval);
            }
            if let Some(id) = captured {
                if let Some(save_as) = step.get("capture_id").and_then(Value::as_str) {
                    vars.insert(save_as.to_owned(), id);
                } else {
                    vars.entry("id".to_owned()).or_insert(id);
                }
            }
            summaries.push(eval.summary);
        }
        Ok(CheckEvaluation::pass(summaries.join(" · ")))
    }

    async fn evaluate_single(
        &self,
        endpoint: &str,
        expect: Option<&Value>,
        evidence_template: Option<&str>,
    ) -> Result<(CheckEvaluation, Option<String>)> {
        // Accept either `/v1/profiles?limit=1` or `/profiles?limit=1`.
        let path = endpoint.strip_prefix("/v1").unwrap_or(endpoint);
        let resp = self.get_checked(path).await?;

        let pla_gate = path.starts_with("/profiles")
            || expect
                .and_then(|e| e.get("pla_gate"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if pla_gate && is_pla_agreement_error(resp.status, &resp.body) {
            return Ok((
                CheckEvaluation::not_yet_present(
                    "Pending Apple Developer Program License Agreement (PLA Update available)",
                ),
                None,
            ));
        }

        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format_asc_error(resp.status, &resp.body)).into());
        }
        if resp.status == 404 {
            return Ok((
                CheckEvaluation::not_yet_present(format!("App Store Connect resource not found at {path}")),
                None,
            ));
        }
        if resp.status >= 400 {
            return Ok((
                CheckEvaluation::fail_malformed(format_asc_error(resp.status, &resp.body)),
                None,
            ));
        }

        if pla_gate && expect.is_none() {
            let summary = evidence_template.unwrap_or(
                "Provisioning & ASC API unblocked (HTTP 200; Paid Apps tax schedules not exposed by Apple API)",
            );
            return Ok((CheckEvaluation::pass(summary), None));
        }

        let json: Value = match serde_json::from_str(&resp.body) {
            Ok(v) => v,
            Err(err) => {
                return Ok((
                    CheckEvaluation::fail_malformed(format!("invalid App Store Connect JSON response: {err}")),
                    None,
                ));
            }
        };

        let Some(expect_val) = expect else {
            return Ok((
                CheckEvaluation::pass(evidence_template.unwrap_or("App Store Connect check passed (HTTP 200)")),
                json.get("data")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ));
        };

        let Some(expect_obj) = expect_val.as_object() else {
            return Ok((
                CheckEvaluation::fail_malformed("asc_api expect must be an object"),
                None,
            ));
        };
        if expect_obj.is_empty() {
            return Ok((
                CheckEvaluation::fail_malformed("asc_api expect must not be empty"),
                None,
            ));
        }
        for key in expect_obj.keys() {
            if !matches!(key.as_str(), "http_status" | "exact_field" | "pla_gate") {
                return Ok((
                    CheckEvaluation::fail_malformed(format!("asc_api expect contains unknown key `{key}`")),
                    None,
                ));
            }
        }

        if let Some(status_val) = expect_obj.get("http_status") {
            let Some(expected_status) = status_val.as_u64() else {
                return Ok((
                    CheckEvaluation::fail_malformed("asc_api expect.http_status must be an integer"),
                    None,
                ));
            };
            if u64::from(resp.status) != expected_status {
                return Ok((
                    CheckEvaluation::fail_malformed(format!(
                        "App Store Connect HTTP {} did not match expected status {expected_status}",
                        resp.status
                    )),
                    None,
                ));
            }
            if expect_obj.get("exact_field").is_none() {
                let summary = evidence_template.unwrap_or(
                    "Provisioning & ASC API unblocked (HTTP 200; Paid Apps tax schedules not exposed by Apple API)",
                );
                return Ok((CheckEvaluation::pass(summary), None));
            }
        }

        if let Some(exact) = expect_obj.get("exact_field") {
            let Some(where_map) = exact.get("where").and_then(Value::as_object) else {
                return Ok((
                    CheckEvaluation::fail_malformed("asc_api expect.exact_field requires a 'where' object"),
                    None,
                ));
            };
            let items = json
                .get("data")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let matched = items.iter().find(|item| {
                let attrs = item.get("attributes").unwrap_or(item);
                where_map.iter().all(|(k, expected)| attrs.get(k) == Some(expected))
            });
            let Some(item) = matched else {
                let criteria = where_map
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Ok((
                    CheckEvaluation::not_yet_present(format!("No App Store Connect record matching {criteria} yet")),
                    None,
                ));
            };
            let id = item.get("id").and_then(Value::as_str).map(str::to_owned);
            let summary = match evidence_template {
                Some(tmpl) => render_evidence_template(tmpl, item),
                None => format!(
                    "Matched App Store Connect record (id {})",
                    id.as_deref().unwrap_or("unknown")
                ),
            };
            return Ok((CheckEvaluation::pass(summary), id));
        }

        if expect_obj.get("pla_gate").and_then(Value::as_bool) == Some(true) {
            let summary = evidence_template.unwrap_or(
                "Provisioning & ASC API unblocked (HTTP 200; Paid Apps tax schedules not exposed by Apple API)",
            );
            return Ok((CheckEvaluation::pass(summary), None));
        }

        Ok((
            CheckEvaluation::fail_malformed("asc_api expect specifies no verifiable condition"),
            None,
        ))
    }
}

fn substitute_vars(input: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = input.to_owned();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

fn render_evidence_template(template: &str, item: &Value) -> String {
    let mut out = template.to_owned();
    if let Some(id) = item.get("id").and_then(Value::as_str) {
        out = out.replace("{{id}}", id);
    }
    if let Some(attrs) = item.get("attributes").and_then(Value::as_object) {
        for (k, v) in attrs {
            let rendered = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out = out.replace(&format!("{{{{{k}}}}}"), &rendered);
        }
    }
    out
}
