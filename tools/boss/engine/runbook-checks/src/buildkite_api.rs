//! Read-only Buildkite REST API (`GET`-only, no GraphQL) check adapter.
//!
//! Covers pipeline/schedule verification (S6), direct single-build and recent
//! `main` build lookups (S7), and REST cluster secret checks (S5):
//! `GET /v2/organizations/{org}/clusters` (`read_clusters`) and
//! `GET /v2/organizations/{org}/clusters/{cluster_id}/secrets`
//! (`read_secrets_details`), verifying that every listed secret exists **and**
//! its YAML `policy` admits `pipeline_slug: <slug>`. Secret values are never read.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use boss_runbook_format::CheckSpec;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    CheckEvaluation, CheckUnavailableError, PollHint, RunbookSurfaceDisabled, SurfaceGuard, is_unavailable_http_status,
    join_api_url,
};

/// Production Buildkite REST API base URL.
pub const DEFAULT_BUILDKITE_API_BASE: &str = "https://api.buildkite.com";
/// Default timeout for `buildkite_api` checks.
pub const DEFAULT_BUILDKITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum timeout for `buildkite_api` checks.
pub const MAX_BUILDKITE_TIMEOUT: Duration = Duration::from_secs(20);

/// Raw HTTP response returned by a [`BuildkiteClient`].
#[derive(Debug, Clone)]
pub struct BuildkiteResponse {
    pub status: u16,
    pub body: String,
}

/// Read-only Buildkite REST HTTP transport (strictly `GET`, never GraphQL).
#[async_trait]
pub trait BuildkiteClient: Send + Sync {
    async fn get(&self, path_and_query: &str) -> Result<BuildkiteResponse>;
}

/// Live `reqwest`-backed `GET`-only Buildkite REST client.
pub struct HttpBuildkiteClient {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

impl HttpBuildkiteClient {
    pub fn production(token: impl Into<String>) -> Result<Self> {
        Self::with_base_url(DEFAULT_BUILDKITE_API_BASE, token)
    }

    pub fn with_base_url(base_url: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        http_retry::ensure_rustls_provider();
        let http = reqwest::Client::builder()
            .timeout(MAX_BUILDKITE_TIMEOUT)
            .build()
            .context("failed to build Buildkite HTTP client")?;
        Ok(Self {
            base_url: base_url.into(),
            token: token.into(),
            http,
        })
    }
}

#[async_trait]
impl BuildkiteClient for HttpBuildkiteClient {
    async fn get(&self, path_and_query: &str) -> Result<BuildkiteResponse> {
        anyhow::ensure!(
            !path_and_query.to_ascii_lowercase().contains("graphql"),
            "runbook Buildkite checks must use REST endpoints only (no GraphQL)"
        );
        let url = join_api_url(&self.base_url, path_and_query)?;
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .header("User-Agent", "boss-runbook-checks")
            .send()
            .await
            .with_context(|| format!("Buildkite GET {path_and_query}"))?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        Ok(BuildkiteResponse { status, body })
    }
}

/// Summary of a Buildkite build returned by single-build or list GET endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BuildkiteBuildSummary {
    pub number: u64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub web_url: Option<String>,
}

impl BuildkiteBuildSummary {
    pub fn is_in_flight(&self) -> bool {
        matches!(
            self.state.as_str(),
            "creating" | "scheduled" | "running" | "waiting" | "waiting_failed"
        )
    }

    pub fn is_terminal_failure(&self) -> bool {
        matches!(
            self.state.as_str(),
            "failed" | "canceled" | "canceling" | "blocked_failed" | "skipped" | "not_run"
        )
    }
}

#[derive(Deserialize)]
struct ClusterSummary {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    default_queue_id: Option<String>,
}

/// Metadata returned by Buildkite's REST cluster secrets list endpoint.
/// Values are write-only in Buildkite and intentionally absent here.
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterSecretMetadata {
    pub key: String,
    #[serde(default)]
    pub policy: Option<String>,
}

/// Whether a secret's YAML policy explicitly admits a pipeline slug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPolicyStatus {
    Admitted,
    NotAdmitted,
}

/// Evaluate whether a Buildkite cluster secret's YAML `policy` admits `pipeline_slug`.
///
/// Matches exact `pipeline_slug: <slug>` rules (string or list of strings,
/// ignoring surrounding whitespace). If a rule specifies `build_branch:`, it
/// must admit `main` (empty, `*`, or `main` as string or in a list). Empty or
/// missing policies are treated as [`SecretPolicyStatus::NotAdmitted`] so S5
/// verifies explicit scoping to `mono-boss-ios-release`.
pub fn secret_policy_admits_pipeline(policy_yaml: Option<&str>, pipeline_slug: &str) -> SecretPolicyStatus {
    let Some(raw) = policy_yaml.map(str::trim).filter(|s| !s.is_empty()) else {
        return SecretPolicyStatus::NotAdmitted;
    };
    let Ok(Value::Array(rules)) = serde_yaml::from_str::<Value>(raw) else {
        return SecretPolicyStatus::NotAdmitted;
    };
    for rule in rules {
        let Some(map) = rule.as_object() else {
            continue;
        };
        let Some(slug_claim) = map.get("pipeline_slug") else {
            continue;
        };
        if !claim_matches(slug_claim, |s| s == pipeline_slug) {
            continue;
        }
        if let Some(branch_claim) = map.get("build_branch")
            && !claim_matches(branch_claim, |b| b.is_empty() || b == "*" || b == "main")
        {
            continue;
        }
        return SecretPolicyStatus::Admitted;
    }
    SecretPolicyStatus::NotAdmitted
}

fn claim_matches(value: &Value, predicate: impl Fn(&str) -> bool) -> bool {
    match value {
        Value::String(s) => predicate(s.trim()),
        Value::Array(items) => items.iter().filter_map(Value::as_str).any(|s| predicate(s.trim())),
        _ => false,
    }
}

const BUILDKITE_LIST_PER_PAGE: usize = 100;
const BUILDKITE_MAX_PAGES: usize = 100;

/// Read-only adapter implementing `buildkite_api` checks and S7 build lookups.
#[derive(Clone)]
pub struct BuildkiteApiAdapter {
    client: Arc<dyn BuildkiteClient>,
    surface_guard: Option<SurfaceGuard>,
}

impl BuildkiteApiAdapter {
    pub fn new(client: Arc<dyn BuildkiteClient>) -> Self {
        Self {
            client,
            surface_guard: None,
        }
    }

    pub fn with_surface_guard(mut self, guard: SurfaceGuard) -> Self {
        self.surface_guard = Some(guard);
        self
    }

    async fn get_checked(&self, path_and_query: &str) -> Result<BuildkiteResponse> {
        if let Some(guard) = &self.surface_guard
            && !guard()
        {
            return Err(RunbookSurfaceDisabled.into());
        }
        let response =
            self.client.get(path_and_query).await.map_err(|err| {
                anyhow::Error::from(CheckUnavailableError(format!("Buildkite transport error: {err}")))
            })?;
        if matches!(response.status, 401 | 403) {
            return Err(CheckUnavailableError(format!(
                "Buildkite credential needs attention (HTTP {})",
                response.status
            ))
            .into());
        }
        Ok(response)
    }

    pub async fn evaluate(&self, spec: &CheckSpec) -> Result<CheckEvaluation> {
        if let Err(message) = validate_parameters(spec) {
            return Ok(CheckEvaluation::fail_malformed(message));
        }
        let org = spec.parameters.get("org").and_then(Value::as_str).unwrap_or("flunge");

        if let Some(secrets) = spec.parameters.get("required_secrets").and_then(Value::as_array) {
            let keys: Vec<String> = secrets.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            let pipeline_slug = spec
                .parameters
                .get("pipeline_slug")
                .or_else(|| spec.parameters.get("pipeline"))
                .and_then(Value::as_str)
                .unwrap_or("mono-boss-ios-release");
            let cluster_name = spec.parameters.get("cluster").and_then(Value::as_str);
            return self
                .check_cluster_secrets(org, cluster_name, pipeline_slug, &keys)
                .await;
        }

        if let Some(pipeline) = spec.parameters.get("pipeline").and_then(Value::as_str) {
            return self.check_pipeline(org, pipeline, spec).await;
        }

        Ok(CheckEvaluation::fail_malformed(
            "buildkite_api check requires either 'required_secrets' or 'pipeline'",
        ))
    }

    /// Resolve a cluster id via REST `GET /v2/organizations/{org}/clusters` (paginated).
    pub async fn resolve_cluster_id(&self, org: &str, preferred_name: Option<&str>) -> Result<Option<String>> {
        let mut clusters: Vec<ClusterSummary> = Vec::new();
        for page in 1..=BUILDKITE_MAX_PAGES {
            let path = format!("/v2/organizations/{org}/clusters?per_page={BUILDKITE_LIST_PER_PAGE}&page={page}");
            let resp = self.get_checked(&path).await?;
            if resp.status == 404 {
                if page == 1 {
                    return Ok(None);
                }
                break;
            }
            if is_unavailable_http_status(resp.status) {
                return Err(CheckUnavailableError(format!(
                    "Buildkite HTTP {} reading clusters for {org}",
                    resp.status
                ))
                .into());
            }
            if resp.status >= 400 {
                bail!("Buildkite HTTP {} reading clusters for {org}", resp.status);
            }
            let page_items: Vec<ClusterSummary> =
                serde_json::from_str(&resp.body).context("invalid Buildkite clusters response")?;
            let count = page_items.len();
            clusters.extend(page_items);
            if count < BUILDKITE_LIST_PER_PAGE {
                break;
            }
        }
        if let Some(want) = preferred_name {
            return Ok(clusters
                .into_iter()
                .find(|c| c.name.eq_ignore_ascii_case(want) || c.id == want)
                .map(|c| c.id));
        }
        Ok(clusters
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("default"))
            .or_else(|| clusters.iter().find(|c| c.default_queue_id.is_some()))
            .or_else(|| clusters.first())
            .map(|c| c.id.clone()))
    }

    /// Check that every secret in `required_keys` exists **and** admits `pipeline_slug`.
    ///
    /// A missing secret OR an existing secret whose policy does not admit
    /// `pipeline_slug` returns [`CheckEvaluation::not_yet_present`], so passive
    /// checks keep S5 `READY` with quiet evidence and only explicit **Check now**
    /// or post-action checks turn it `FAILED`.
    pub async fn check_cluster_secrets(
        &self,
        org: &str,
        cluster_name: Option<&str>,
        pipeline_slug: &str,
        required_keys: &[String],
    ) -> Result<CheckEvaluation> {
        let Some(cluster_id) = self.resolve_cluster_id(org, cluster_name).await? else {
            return Ok(CheckEvaluation::not_yet_present(format!(
                "No Buildkite cluster found in organization {org}"
            )));
        };
        let mut secrets: Vec<ClusterSecretMetadata> = Vec::new();
        for page in 1..=BUILDKITE_MAX_PAGES {
            let path = format!(
                "/v2/organizations/{org}/clusters/{cluster_id}/secrets?per_page={BUILDKITE_LIST_PER_PAGE}&page={page}"
            );
            let resp = self.get_checked(&path).await?;
            if resp.status == 404 {
                if page == 1 {
                    return Ok(CheckEvaluation::not_yet_present(format!(
                        "Cluster secrets endpoint not found for cluster {cluster_id}"
                    )));
                }
                break;
            }
            if is_unavailable_http_status(resp.status) {
                return Err(
                    CheckUnavailableError(format!("Buildkite HTTP {} listing cluster secrets", resp.status)).into(),
                );
            }
            if resp.status >= 400 {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Buildkite HTTP {} listing cluster secrets (check read_secrets_details scope)",
                    resp.status
                )));
            }
            let page_items: Vec<ClusterSecretMetadata> =
                serde_json::from_str(&resp.body).context("invalid Buildkite cluster secrets response")?;
            let count = page_items.len();
            secrets.extend(page_items);
            if count < BUILDKITE_LIST_PER_PAGE {
                break;
            }
        }
        let by_key: BTreeMap<&str, Option<&str>> =
            secrets.iter().map(|s| (s.key.as_str(), s.policy.as_deref())).collect();

        let mut missing = Vec::new();
        let mut unshared = Vec::new();
        for key in required_keys {
            match by_key.get(key.as_str()) {
                None => missing.push(key.as_str()),
                Some(policy) => {
                    if secret_policy_admits_pipeline(*policy, pipeline_slug) != SecretPolicyStatus::Admitted {
                        unshared.push(key.as_str());
                    }
                }
            }
        }

        if !missing.is_empty() || !unshared.is_empty() {
            let mut parts = Vec::new();
            if !missing.is_empty() {
                parts.push(format!("missing: {}", missing.join(", ")));
            }
            if !unshared.is_empty() {
                parts.push(format!(
                    "exists, not yet shared with {pipeline_slug}: {}",
                    unshared.join(", ")
                ));
            }
            let admitted_count = required_keys.len() - missing.len() - unshared.len();
            return Ok(CheckEvaluation::not_yet_present(format!(
                "{admitted_count}/{} secrets ready for {pipeline_slug} ({})",
                required_keys.len(),
                parts.join("; ")
            )));
        }

        Ok(CheckEvaluation::pass(format!(
            "{}/{} cluster secret names present and admit {pipeline_slug} (values never read)",
            required_keys.len(),
            required_keys.len()
        )))
    }

    /// Fetch a pipeline's JSON metadata (`GET /v2/organizations/{org}/pipelines/{pipeline}`).
    pub async fn get_pipeline(&self, org: &str, pipeline: &str) -> Result<Option<Value>> {
        let path = format!("/v2/organizations/{org}/pipelines/{pipeline}");
        let resp = self.get_checked(&path).await?;
        if resp.status == 404 {
            return Ok(None);
        }
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format!(
                "Buildkite HTTP {} reading pipeline {org}/{pipeline}",
                resp.status
            ))
            .into());
        }
        if resp.status >= 400 {
            bail!("Buildkite HTTP {} reading pipeline {org}/{pipeline}", resp.status);
        }
        let value: Value = serde_json::from_str(&resp.body).context("invalid Buildkite pipeline response")?;
        Ok(Some(value))
    }

    /// Fetch a single build directly by number (`GET .../builds/{number}`).
    pub async fn get_build(&self, org: &str, pipeline: &str, number: u64) -> Result<Option<BuildkiteBuildSummary>> {
        let path = format!("/v2/organizations/{org}/pipelines/{pipeline}/builds/{number}");
        let resp = self.get_checked(&path).await?;
        if resp.status == 404 {
            return Ok(None);
        }
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format!(
                "Buildkite HTTP {} reading build #{number} of {org}/{pipeline}",
                resp.status
            ))
            .into());
        }
        if resp.status >= 400 {
            bail!(
                "Buildkite HTTP {} reading build #{number} of {org}/{pipeline}",
                resp.status
            );
        }
        let build: BuildkiteBuildSummary =
            serde_json::from_str(&resp.body).context("invalid Buildkite build response")?;
        Ok(Some(build))
    }

    /// Fetch the 25 most recent builds on `branch` for initial manual-start matching.
    pub async fn list_recent_builds(
        &self,
        org: &str,
        pipeline: &str,
        branch: &str,
        per_page: usize,
    ) -> Result<Vec<BuildkiteBuildSummary>> {
        let per_page = per_page.clamp(1, 25);
        let path = format!("/v2/organizations/{org}/pipelines/{pipeline}/builds?branch={branch}&per_page={per_page}");
        let resp = self.get_checked(&path).await?;
        if resp.status == 404 {
            return Ok(Vec::new());
        }
        if is_unavailable_http_status(resp.status) {
            return Err(CheckUnavailableError(format!(
                "Buildkite HTTP {} listing builds of {org}/{pipeline}",
                resp.status
            ))
            .into());
        }
        if resp.status >= 400 {
            bail!("Buildkite HTTP {} listing builds of {org}/{pipeline}", resp.status);
        }
        let builds: Vec<BuildkiteBuildSummary> =
            serde_json::from_str(&resp.body).context("invalid Buildkite builds list response")?;
        Ok(builds)
    }

    /// Convert an in-flight Buildkite build into a [`PollHint`].
    pub fn poll_hint_for_build(org: &str, pipeline: &str, build: &BuildkiteBuildSummary) -> Vec<PollHint> {
        if build.is_in_flight() {
            vec![PollHint::BuildkiteBuild {
                org: org.to_owned(),
                pipeline: pipeline.to_owned(),
                build_number: build.number,
            }]
        } else {
            Vec::new()
        }
    }

    /// Read an environment variable from a pipeline JSON object (either top-level
    /// `env` map or the `command` step's `env` map).
    pub fn pipeline_env_value(pipeline_json: &Value, key: &str) -> Option<String> {
        pipeline_json
            .get("env")
            .and_then(|e| e.get(key))
            .and_then(value_to_string)
            .or_else(|| {
                pipeline_json.get("steps").and_then(Value::as_array).and_then(|steps| {
                    steps
                        .iter()
                        .find_map(|s| s.get("env").and_then(|e| e.get(key)).and_then(value_to_string))
                })
            })
    }

    async fn check_pipeline(&self, org: &str, pipeline: &str, spec: &CheckSpec) -> Result<CheckEvaluation> {
        let Some(pipeline_json) = self.get_pipeline(org, pipeline).await? else {
            return Ok(CheckEvaluation::not_yet_present(format!(
                "Pipeline {org}/{pipeline} does not exist yet"
            )));
        };

        if let Some(want_repo) = spec.parameters.get("repository").and_then(Value::as_str) {
            let repo = pipeline_json.get("repository").and_then(Value::as_str).unwrap_or("");
            let expected = git_utils::repo_slug::canonical_slug(want_repo);
            if expected.is_none() || git_utils::repo_slug::canonical_slug(repo) != expected {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Pipeline {org}/{pipeline} repository \"{repo}\" does not match \"{want_repo}\""
                )));
            }
        }
        if let Some(file) = spec.parameters.get("expect_pipeline_file").and_then(Value::as_str) {
            let configuration = match pipeline_json.get("configuration").and_then(Value::as_str) {
                Some(yaml) => {
                    serde_yaml::from_str::<Value>(yaml).context("invalid Buildkite pipeline configuration")?
                }
                None => pipeline_json.clone(),
            };
            let command = format!("buildkite-agent pipeline upload {file}");
            let uploads_file = configuration
                .get("steps")
                .and_then(Value::as_array)
                .is_some_and(|steps| {
                    steps.iter().any(|step| {
                        let value = step.get("command").or_else(|| step.get("commands"));
                        match value {
                            Some(Value::String(value)) => value.trim() == command,
                            Some(Value::Array(values)) => {
                                values.iter().any(|v| v.as_str().is_some_and(|v| v.trim() == command))
                            }
                            _ => false,
                        }
                    })
                });
            if !uploads_file {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Pipeline {org}/{pipeline} must upload {file}"
                )));
            }
        }
        if let Some(want_branch) = spec.parameters.get("default_branch").and_then(Value::as_str) {
            let branch = pipeline_json
                .get("default_branch")
                .and_then(Value::as_str)
                .unwrap_or("");
            if branch != want_branch {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Pipeline {org}/{pipeline} default_branch is \"{branch}\", expected \"{want_branch}\""
                )));
            }
        }
        if let Some(expect_env) = spec.parameters.get("expect_env").and_then(Value::as_object) {
            for (k, expected) in expect_env {
                let want = value_to_string(expected).unwrap_or_default();
                let actual = Self::pipeline_env_value(&pipeline_json, k);
                if actual.as_deref() != Some(want.as_str()) {
                    return Ok(CheckEvaluation::not_yet_present(format!(
                        "Pipeline {org}/{pipeline} env {k} is {:?}, expected \"{want}\"",
                        actual
                    )));
                }
            }
        }
        if spec
            .parameters
            .get("expect_push_pr_disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let provider_settings = pipeline_json.get("provider").and_then(|p| p.get("settings"));
            let build_branches = provider_settings
                .and_then(|s| s.get("build_branches"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let build_prs = provider_settings
                .and_then(|s| s.get("build_pull_requests"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if build_branches || build_prs {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Pipeline {org}/{pipeline} must disable push and PR builds (build_branches={build_branches}, build_pull_requests={build_prs})"
                )));
            }
        }
        if let Some(want_cron) = spec.parameters.get("expect_schedule_cron").and_then(Value::as_str) {
            let path = format!("/v2/organizations/{org}/pipelines/{pipeline}/schedules");
            let resp = self.get_checked(&path).await?;
            if is_unavailable_http_status(resp.status) {
                return Err(CheckUnavailableError(format!(
                    "Buildkite HTTP {} reading schedules for {org}/{pipeline}",
                    resp.status
                ))
                .into());
            }
            if resp.status >= 400 {
                return Ok(CheckEvaluation::fail_malformed(format!(
                    "Buildkite HTTP {} reading schedules for {org}/{pipeline}",
                    resp.status
                )));
            }
            let schedules: Vec<Value> =
                serde_json::from_str(&resp.body).context("invalid Buildkite schedules response")?;
            let found = schedules.iter().any(|s| {
                s.get("cronline").and_then(Value::as_str) == Some(want_cron)
                    && s.get("enabled").and_then(Value::as_bool).unwrap_or(true)
            });
            if !found {
                return Ok(CheckEvaluation::not_yet_present(format!(
                    "Pipeline {org}/{pipeline} has no enabled schedule matching \"{want_cron}\" yet"
                )));
            }
        }

        Ok(CheckEvaluation::pass(format!(
            "Pipeline {org}/{pipeline} matches expected configuration"
        )))
    }
}

fn validate_parameters(spec: &CheckSpec) -> Result<(), String> {
    let secrets = spec.parameters.contains_key("required_secrets");
    for (key, value) in &spec.parameters {
        let valid = match key.as_str() {
            "org" | "pipeline" => value.as_str().is_some_and(|v| !v.trim().is_empty()),
            "timeout_seconds" => value.as_u64().is_some(),
            "cluster" | "pipeline_slug" if secrets => value.as_str().is_some_and(|v| !v.trim().is_empty()),
            "required_secrets" => value.as_array().is_some_and(|items| {
                !items.is_empty() && items.iter().all(|v| v.as_str().is_some_and(|v| !v.trim().is_empty()))
            }),
            "repository" | "default_branch" | "expect_schedule_cron" | "expect_pipeline_file" if !secrets => {
                value.as_str().is_some_and(|v| !v.trim().is_empty())
            }
            "expect_push_pr_disabled" if !secrets => value.is_boolean(),
            "expect_env" if !secrets => value
                .as_object()
                .is_some_and(|env| !env.is_empty() && env.values().all(|v| value_to_string(v).is_some())),
            _ => return Err(format!("unsupported buildkite_api parameter: {key}")),
        };
        if !valid {
            return Err(format!("invalid buildkite_api parameter: {key}"));
        }
    }
    Ok(())
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
