//! Orchestrates read-only runbook check evaluations with safety limits.
//!
//! Enforces:
//! - `RUNBOOK_SURFACE` shutoff before any external call or poll tick.
//! - Single-flighted execution per `(run_id, step_id)`.
//! - Concurrency limit of 3 checks per run.
//! - 15s default / 60s max per-check timeouts (with tighter per-kind bounds).
//! - 30s freshness cache strictly for `CheckTriggerReason::OnOpen`.
//! - Trigger-reason policy: only `Explicit` and `PostAction` turn
//!   `NotYetPresent` into `FAILED`.
//! - Secret/token/PEM/base64 scrubbing before persistence.
//! - S7 two-stage direct build-number verification and persistence.
//! - Event-driven wake for `engine_state: paired_device_connected` (S8).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use boss_engine_storage_values::runbook::{
    CheckOutcome, LocalSigningFacts, RunbookCheckResult, RunbookRun, RunbookStepState, StepEvidenceDetail,
    VerifiedBuild,
};
use boss_runbook_format::{CheckKind, CheckSpec, Runbook, Step};
use boss_work_db::WorkDb;
use serde_json::Value;
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio::time::Instant;

use crate::apple_signing::{AppleSigningEvaluator, DEFAULT_APPLE_SIGNING_TIMEOUT, MAX_APPLE_SIGNING_TIMEOUT};
use crate::asc_api::{AscApiAdapter, AscClient, DEFAULT_ASC_TIMEOUT, MAX_ASC_TIMEOUT};
use crate::buildkite_api::{BuildkiteApiAdapter, BuildkiteClient, DEFAULT_BUILDKITE_TIMEOUT, MAX_BUILDKITE_TIMEOUT};
use crate::engine_state::{DEFAULT_ENGINE_STATE_TIMEOUT, EngineStateAdapter, MAX_ENGINE_STATE_TIMEOUT};
use crate::poller::ActiveBuildPoller;
use crate::{CheckEvaluation, CheckTriggerReason, PollHint, clamp_timeout, extract_pinned_build_number, redact};

/// Default per-check timeout when a check spec omits an explicit limit.
pub const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// Hard upper bound on any check evaluation (including composite checks).
pub const MAX_CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// Freshness window applied only to [`CheckTriggerReason::OnOpen`] checks.
pub const DEFAULT_FRESHNESS_WINDOW: Duration = Duration::from_secs(30);
/// Maximum concurrent check evaluations allowed per runbook run.
pub const MAX_CONCURRENT_CHECKS_PER_RUN: usize = 3;

/// Configuration for [`CheckRunner`].
#[derive(Debug, Clone, bon::Builder)]
pub struct CheckRunnerConfig {
    #[builder(default = DEFAULT_CHECK_TIMEOUT)]
    pub default_timeout: Duration,
    #[builder(default = MAX_CHECK_TIMEOUT)]
    pub max_timeout: Duration,
    #[builder(default = DEFAULT_FRESHNESS_WINDOW)]
    pub freshness_window: Duration,
    #[builder(default = MAX_CONCURRENT_CHECKS_PER_RUN)]
    pub max_concurrent_per_run: usize,
}

impl Default for CheckRunnerConfig {
    fn default() -> Self {
        Self {
            default_timeout: DEFAULT_CHECK_TIMEOUT,
            max_timeout: MAX_CHECK_TIMEOUT,
            freshness_window: DEFAULT_FRESHNESS_WINDOW,
            max_concurrent_per_run: MAX_CONCURRENT_CHECKS_PER_RUN,
        }
    }
}

/// Request to evaluate one step (or all active checkable steps when `step_id` is `None`).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RunCheckRequest {
    pub work_item_id: String,
    pub step_id: Option<String>,
    pub reason: CheckTriggerReason,
    #[builder(default)]
    pub action_triggered: bool,
}

/// Outcome returned by [`CheckRunner::run_step`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RunCheckResponse {
    pub run_id: String,
    pub step_id: String,
    pub skipped_fresh: bool,
    pub skipped_disabled: bool,
    pub skipped_uncheckable: bool,
    pub outcome: Option<CheckOutcome>,
    pub summary: Option<String>,
    pub poll_hints: Vec<PollHint>,
}

impl RunCheckResponse {
    fn disabled(step_id: &str) -> Self {
        Self {
            run_id: String::new(),
            step_id: step_id.to_owned(),
            skipped_fresh: false,
            skipped_disabled: true,
            skipped_uncheckable: false,
            outcome: None,
            summary: None,
            poll_hints: Vec::new(),
        }
    }

    fn fresh(run_id: &str, step_id: &str, summary: Option<String>) -> Self {
        Self {
            run_id: run_id.to_owned(),
            step_id: step_id.to_owned(),
            skipped_fresh: true,
            skipped_disabled: false,
            skipped_uncheckable: false,
            outcome: None,
            summary,
            poll_hints: Vec::new(),
        }
    }

    fn uncheckable(run_id: &str, step_id: &str) -> Self {
        Self {
            run_id: run_id.to_owned(),
            step_id: step_id.to_owned(),
            skipped_fresh: false,
            skipped_disabled: false,
            skipped_uncheckable: true,
            outcome: None,
            summary: None,
            poll_hints: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StepKey {
    run_id: String,
    step_id: String,
}

struct InFlightSlot {
    notify: Arc<Notify>,
    result: Mutex<Option<RunCheckResponse>>,
}

struct RegisteredRun {
    work_item_id: String,
    definition: Arc<Runbook>,
}

/// Evaluates runbook checks against read-only adapters and persists results to `WorkDb`.
#[derive(bon::Builder)]
pub struct CheckRunner {
    work_db: WorkDb,
    #[builder(default)]
    config: CheckRunnerConfig,
    #[builder(skip)]
    engine_state: EngineStateAdapter,
    #[builder(skip)]
    apple_signing: AppleSigningEvaluator,
    asc: Option<AscApiAdapter>,
    buildkite: Option<BuildkiteApiAdapter>,
    #[builder(default)]
    poller: ActiveBuildPoller,
    #[builder(skip)]
    in_flight: Mutex<HashMap<StepKey, Arc<InFlightSlot>>>,
    #[builder(skip)]
    run_semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
    #[builder(skip)]
    last_checked: Mutex<HashMap<StepKey, Instant>>,
    #[builder(skip)]
    registered_runs: Mutex<HashMap<String, RegisteredRun>>,
}

impl CheckRunner {
    pub fn new(
        work_db: WorkDb,
        config: CheckRunnerConfig,
        asc_client: Option<Arc<dyn AscClient>>,
        buildkite_client: Option<Arc<dyn BuildkiteClient>>,
        poller: ActiveBuildPoller,
    ) -> Self {
        Self {
            work_db,
            config,
            engine_state: EngineStateAdapter,
            apple_signing: AppleSigningEvaluator,
            asc: asc_client.map(AscApiAdapter::new),
            buildkite: buildkite_client.map(BuildkiteApiAdapter::new),
            poller,
            in_flight: Mutex::new(HashMap::new()),
            run_semaphores: Mutex::new(HashMap::new()),
            last_checked: Mutex::new(HashMap::new()),
            registered_runs: Mutex::new(HashMap::new()),
        }
    }

    /// Access the runner's active-build poller.
    pub fn poller(&self) -> &ActiveBuildPoller {
        &self.poller
    }

    /// Register a parsed runbook definition for event-driven wakes (e.g. S8 handshake).
    pub async fn register_run(&self, work_item_id: impl Into<String>, definition: Runbook) {
        let work_item_id = work_item_id.into();
        let mut runs = self.registered_runs.lock().await;
        runs.insert(
            work_item_id.clone(),
            RegisteredRun {
                work_item_id,
                definition: Arc::new(definition),
            },
        );
    }

    /// Check whether `RUNBOOK_SURFACE` is currently enabled. Cancels all armed polls when off.
    async fn is_surface_enabled(&self) -> bool {
        let enabled = self.work_db.require_runbook_surface().is_ok();
        if !enabled {
            self.poller.cancel_all().await;
        }
        enabled
    }

    /// Event-driven wake called when `SessionService.Handshake` or
    /// `RedeemPairingToken` updates `paired_clients`.
    ///
    /// Evaluates every active `engine_state: paired_device_connected` step across
    /// registered runbooks with zero polling.
    pub async fn notify_paired_device_event(&self) -> Result<Vec<RunCheckResponse>> {
        if !self.is_surface_enabled().await {
            return Ok(Vec::new());
        }
        let targets: Vec<(String, Arc<Runbook>, String)> = {
            let runs = self.registered_runs.lock().await;
            let mut out = Vec::new();
            for reg in runs.values() {
                for step in &reg.definition.steps {
                    if let Some(check) = &step.check
                        && check.kind == CheckKind::EngineState
                        && check
                            .parameters
                            .get("query")
                            .or_else(|| check.parameters.get("check"))
                            .and_then(Value::as_str)
                            == Some("paired_device_connected")
                    {
                        out.push((reg.work_item_id.clone(), reg.definition.clone(), step.id.clone()));
                    }
                }
            }
            out
        };

        let mut responses = Vec::new();
        for (work_item_id, definition, step_id) in targets {
            // A paired-device handshake is a passive wake (bypasses the 30s on-open
            // freshness cache, keeps NotYetPresent in READY so cable-installed or
            // older builds leave S8 unticked with quiet diagnostic evidence).
            let resp = self
                .run_step(
                    &definition,
                    RunCheckRequest::builder()
                        .work_item_id(work_item_id)
                        .step_id(step_id)
                        .reason(CheckTriggerReason::Refocus)
                        .build(),
                )
                .await?;
            responses.push(resp);
        }
        Ok(responses)
    }

    /// Evaluate all active checkable steps in `definition` with bounded concurrency (max 3).
    pub async fn run_all(
        &self,
        definition: &Runbook,
        work_item_id: &str,
        reason: CheckTriggerReason,
    ) -> Result<Vec<RunCheckResponse>> {
        if !self.is_surface_enabled().await {
            return Ok(Vec::new());
        }
        let Some(run) = self.work_db.get_runbook(work_item_id)? else {
            return Ok(Vec::new());
        };
        let active_ids: HashSet<&str> = run
            .steps
            .iter()
            .filter(|s| s.active)
            .map(|s| s.step_id.as_str())
            .collect();
        let step_ids: Vec<String> = definition
            .steps
            .iter()
            .filter(|s| active_ids.contains(s.id.as_str()))
            .filter(|s| s.check.as_ref().is_some_and(|c| c.kind != CheckKind::None))
            .map(|s| s.id.clone())
            .collect();

        let semaphore = self.semaphore_for_run(&run.id).await;
        let mut handles = Vec::with_capacity(step_ids.len());
        let def = Arc::new(definition.clone());
        let runner_ref = self;
        for step_id in step_ids {
            let sem = semaphore.clone();
            let def = def.clone();
            let fut = async move {
                let _permit = sem.acquire_owned().await.context("semaphore closed")?;
                runner_ref
                    .run_step(
                        &def,
                        RunCheckRequest::builder()
                            .work_item_id(work_item_id)
                            .step_id(step_id)
                            .reason(reason)
                            .build(),
                    )
                    .await
            };
            handles.push(fut);
        }
        let mut results = Vec::with_capacity(handles.len());
        // Drive checks concurrently up to the per-run semaphore cap.
        let mut pending = futures_batch_exec(handles, self.config.max_concurrent_per_run).await?;
        results.append(&mut pending);
        Ok(results)
    }

    /// Evaluate a single step, enforcing `RUNBOOK_SURFACE`, freshness cache,
    /// single-flight deduplication, timeout clamping, scrubbing, and poller updates.
    pub async fn run_step(&self, definition: &Runbook, request: RunCheckRequest) -> Result<RunCheckResponse> {
        let allow_freshness = request.reason.uses_freshness_cache();
        self.run_step_with_freshness(definition, request, allow_freshness).await
    }

    async fn run_step_with_freshness(
        &self,
        definition: &Runbook,
        request: RunCheckRequest,
        allow_freshness_cache: bool,
    ) -> Result<RunCheckResponse> {
        let step_id = request.step_id.clone().context("run_step requires a step_id")?;

        if !self.is_surface_enabled().await {
            return Ok(RunCheckResponse::disabled(&step_id));
        }

        let Some(step_def) = definition.steps.iter().find(|s| s.id == step_id) else {
            anyhow::bail!("unknown runbook step `{step_id}`");
        };
        let Some(check_spec) = step_def.check.as_ref() else {
            anyhow::bail!("step `{step_id}` has no runbook-check specification");
        };

        let Some(run) = self.work_db.get_runbook(&request.work_item_id)? else {
            anyhow::bail!("runbook run not found for work item `{}`", request.work_item_id);
        };
        let Some(step_state) = run.steps.iter().find(|s| s.active && s.step_id == step_id) else {
            anyhow::bail!("step `{step_id}` is not active in run `{}`", run.id);
        };

        if check_spec.kind == CheckKind::None {
            return Ok(RunCheckResponse::uncheckable(&run.id, &step_id));
        }

        let key = StepKey {
            run_id: run.id.clone(),
            step_id: step_id.clone(),
        };

        // 30s freshness cache applies ONLY to OnOpen checks (and never to poll ticks).
        if allow_freshness_cache {
            let last = self.last_checked.lock().await.get(&key).copied();
            if let Some(last_at) = last
                && last_at.elapsed() < self.config.freshness_window
            {
                return Ok(RunCheckResponse::fresh(
                    &run.id,
                    &step_id,
                    step_state.evidence_summary.clone(),
                ));
            }
        }

        // Single-flight per (run_id, step_id): waiters share the owner's result.
        let (slot, is_owner) = {
            let mut map = self.in_flight.lock().await;
            if let Some(existing) = map.get(&key) {
                (existing.clone(), false)
            } else {
                let slot = Arc::new(InFlightSlot {
                    notify: Arc::new(Notify::new()),
                    result: Mutex::new(None),
                });
                map.insert(key.clone(), slot.clone());
                (slot, true)
            }
        };

        if !is_owner {
            loop {
                let notified = slot.notify.notified();
                if let Some(res) = slot.result.lock().await.clone() {
                    return Ok(res);
                }
                notified.await;
            }
        }

        let eval_result = self
            .execute_single_step(definition, step_def, check_spec, &run, step_state, &request)
            .await;

        if let Ok(ref resp) = eval_result
            && !resp.skipped_disabled
        {
            self.last_checked.lock().await.insert(key.clone(), Instant::now());
        }

        {
            let mut map = self.in_flight.lock().await;
            map.remove(&key);
        }
        if let Ok(ref resp) = eval_result {
            *slot.result.lock().await = Some(resp.clone());
        }
        slot.notify.notify_waiters();
        eval_result
    }

    /// Evaluate and persist newly extracted non-secret signing facts (Step S3).
    pub async fn record_local_signing_check(
        &self,
        definition: &Runbook,
        work_item_id: &str,
        step_id: &str,
        facts: LocalSigningFacts,
        now_ms: i64,
    ) -> Result<RunCheckResponse> {
        if !self.is_surface_enabled().await {
            return Ok(RunCheckResponse::disabled(step_id));
        }
        let Some(step_def) = definition.steps.iter().find(|s| s.id == step_id) else {
            anyhow::bail!("unknown runbook step `{step_id}`");
        };
        let Some(check_spec) = step_def.check.as_ref() else {
            anyhow::bail!("step `{step_id}` has no runbook-check specification");
        };
        anyhow::ensure!(
            check_spec.kind == CheckKind::AppleSigningFiles,
            "RecordLocalSigningCheck is only valid for apple_signing_files steps"
        );
        let Some(run) = self.work_db.get_runbook(work_item_id)? else {
            anyhow::bail!("runbook run not found for work item `{work_item_id}`");
        };
        let Some(step_state) = run.steps.iter().find(|s| s.active && s.step_id == step_id) else {
            anyhow::bail!("step `{step_id}` is not active in run `{}`", run.id);
        };
        let raw_eval = self.apple_signing.evaluate(check_spec, Some(&facts), now_ms);
        let scrubbed_summary = redact::scrub(&raw_eval.summary);
        let result = RunbookCheckResult::builder()
            .check_fingerprint_sha256(step_state.check_fingerprint_sha256.clone())
            .outcome(raw_eval.outcome)
            .reason(CheckTriggerReason::PostAction.storage_reason())
            .summary(scrubbed_summary.clone())
            .maybe_detail(raw_eval.detail)
            .build();
        self.work_db.record_runbook_check(&run.id, step_id, &result)?;
        self.last_checked.lock().await.insert(
            StepKey {
                run_id: run.id.clone(),
                step_id: step_id.to_owned(),
            },
            Instant::now(),
        );
        Ok(RunCheckResponse {
            run_id: run.id,
            step_id: step_id.to_owned(),
            skipped_fresh: false,
            skipped_disabled: false,
            skipped_uncheckable: false,
            outcome: Some(raw_eval.outcome),
            summary: Some(scrubbed_summary),
            poll_hints: Vec::new(),
        })
    }

    /// Execute one round of due active-build polls at `now`.
    pub async fn tick_poller(&self, now: Instant) -> Result<Vec<RunCheckResponse>> {
        if !self.is_surface_enabled().await {
            return Ok(Vec::new());
        }
        let due = self.poller.take_due(now).await;
        let mut responses = Vec::new();
        for target in due {
            let def = {
                let runs = self.registered_runs.lock().await;
                runs.get(&target.work_item_id).map(|r| r.definition.clone())
            };
            let Some(def) = def else {
                self.poller.cancel(&target.key.run_id, &target.key.step_id).await;
                continue;
            };
            let resp = self
                .run_step_with_freshness(
                    &def,
                    RunCheckRequest::builder()
                        .work_item_id(target.work_item_id.clone())
                        .step_id(target.key.step_id.clone())
                        .reason(CheckTriggerReason::OnOpen)
                        .action_triggered(target.action_triggered)
                        .build(),
                    false,
                )
                .await?;
            responses.push(resp);
        }
        Ok(responses)
    }

    async fn execute_single_step(
        &self,
        definition: &Runbook,
        step_def: &Step,
        check_spec: &CheckSpec,
        run: &RunbookRun,
        step_state: &RunbookStepState,
        request: &RunCheckRequest,
    ) -> Result<RunCheckResponse> {
        let _ = definition;
        let timeout = self.timeout_for_spec(check_spec);
        let eval_future = self.dispatch_check(run, step_def, step_state, check_spec);
        let raw_eval = match tokio::time::timeout(timeout, eval_future).await {
            Ok(Ok(eval)) => eval,
            Ok(Err(err)) => CheckEvaluation::fail_malformed(format!("Check error: {err}")),
            Err(_) => CheckEvaluation::fail_malformed(format!("Check timed out after {}s", timeout.as_secs())),
        };

        // Re-check RUNBOOK_SURFACE before writing results or arming polls.
        if !self.is_surface_enabled().await {
            return Ok(RunCheckResponse::disabled(&step_def.id));
        }

        let summary_text = if raw_eval.outcome == CheckOutcome::NotYetPresent
            && request.reason.storage_reason() == boss_engine_storage_values::runbook::CheckReason::Passive
        {
            format!("{} · {}", raw_eval.summary, request.reason.passive_suffix())
        } else {
            raw_eval.summary
        };
        let scrubbed_summary = redact::scrub(&summary_text);

        let check_result = RunbookCheckResult::builder()
            .check_fingerprint_sha256(step_state.check_fingerprint_sha256.clone())
            .outcome(raw_eval.outcome)
            .reason(request.reason.storage_reason())
            .summary(scrubbed_summary.clone())
            .maybe_detail(raw_eval.detail)
            .build();
        self.work_db
            .record_runbook_check(&run.id, &step_def.id, &check_result)?;

        if raw_eval.poll_hints.is_empty() {
            self.poller.cancel(&run.id, &step_def.id).await;
        } else {
            self.poller
                .arm(
                    &request.work_item_id,
                    &run.id,
                    &step_def.id,
                    request.action_triggered,
                    Instant::now(),
                )
                .await;
        }

        Ok(RunCheckResponse {
            run_id: run.id.clone(),
            step_id: step_def.id.clone(),
            skipped_fresh: false,
            skipped_disabled: false,
            skipped_uncheckable: false,
            outcome: Some(raw_eval.outcome),
            summary: Some(scrubbed_summary),
            poll_hints: raw_eval.poll_hints,
        })
    }

    async fn dispatch_check(
        &self,
        run: &RunbookRun,
        step_def: &Step,
        step_state: &RunbookStepState,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        let _ = step_def;
        match spec.kind {
            CheckKind::EngineState => self.engine_state.evaluate(&self.work_db, run, spec),
            CheckKind::AppleSigningFiles => {
                let existing_facts = step_state.evidence_detail.as_ref().and_then(|d| d.signing.as_ref());
                let now_ms = boss_engine_utils::epoch_time::now_epoch_ms() as i64;
                Ok(self.apple_signing.evaluate(spec, existing_facts, now_ms))
            }
            CheckKind::AscApi => {
                let Some(asc) = &self.asc else {
                    return Ok(CheckEvaluation::not_yet_present(
                        "App Store Connect credentials are not configured",
                    ));
                };
                asc.evaluate(spec).await
            }
            CheckKind::BuildkiteApi => {
                let Some(bk) = &self.buildkite else {
                    return Ok(CheckEvaluation::not_yet_present(
                        "Buildkite API token is not configured",
                    ));
                };
                bk.evaluate(spec).await
            }
            CheckKind::Composite => self.evaluate_composite(run, step_state, spec).await,
            CheckKind::None => Ok(CheckEvaluation::not_yet_present(
                spec.reason.as_deref().unwrap_or("No automatic check configured"),
            )),
        }
    }

    /// Evaluate `composite` checks, including S7's direct build-number verification
    /// and persistence across unlimited subsequent hourly no-op builds.
    async fn evaluate_composite(
        &self,
        run: &RunbookRun,
        step_state: &RunbookStepState,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        if spec.parameters.get("mode").and_then(Value::as_str) == Some("testflight_release")
            || spec.parameters.contains_key("bundle_id")
        {
            return self.evaluate_s7_release(step_state, spec).await;
        }

        let mut summaries = Vec::new();
        let mut poll_hints = Vec::new();
        let mut merged_detail: Option<StepEvidenceDetail> = None;

        for (idx, child) in spec.all_of.iter().enumerate() {
            let child_eval = Box::pin(self.dispatch_check_leaf(run, step_state, child)).await?;
            poll_hints.extend(child_eval.poll_hints);
            if let Some(detail) = child_eval.detail {
                merged_detail = Some(detail);
            }
            if child_eval.outcome != CheckOutcome::Pass {
                summaries.push(child_eval.summary);
                let total = spec.all_of.len();
                return Ok(CheckEvaluation {
                    outcome: child_eval.outcome,
                    summary: format!("{idx}/{total} passed: {}", summaries.join(" · ")),
                    detail: merged_detail,
                    poll_hints,
                });
            }
            summaries.push(child_eval.summary);
        }

        let total = spec.all_of.len();
        Ok(CheckEvaluation {
            outcome: CheckOutcome::Pass,
            summary: format!("{total}/{total} passed: {}", summaries.join(" · ")),
            detail: merged_detail,
            poll_hints,
        })
    }

    async fn dispatch_check_leaf(
        &self,
        run: &RunbookRun,
        step_state: &RunbookStepState,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        match spec.kind {
            CheckKind::Composite => Box::pin(self.evaluate_composite(run, step_state, spec)).await,
            CheckKind::EngineState => self.engine_state.evaluate(&self.work_db, run, spec),
            CheckKind::AppleSigningFiles => {
                let existing_facts = step_state.evidence_detail.as_ref().and_then(|d| d.signing.as_ref());
                let now_ms = boss_engine_utils::epoch_time::now_epoch_ms() as i64;
                Ok(self.apple_signing.evaluate(spec, existing_facts, now_ms))
            }
            CheckKind::AscApi => match &self.asc {
                Some(asc) => asc.evaluate(spec).await,
                None => Ok(CheckEvaluation::not_yet_present(
                    "App Store Connect credentials are not configured",
                )),
            },
            CheckKind::BuildkiteApi => match &self.buildkite {
                Some(bk) => bk.evaluate(spec).await,
                None => Ok(CheckEvaluation::not_yet_present(
                    "Buildkite API token is not configured",
                )),
            },
            CheckKind::None => Ok(CheckEvaluation::fail_malformed("composite cannot contain kind: none")),
        }
    }

    /// S7 composite check:
    /// 1. Require `env.<enabled_env_key> == "1"` on the Buildkite pipeline.
    /// 2. If `verified_build` already exists in `evidence_detail_json`, fetch build `N`
    ///    directly by number in Buildkite (`GET .../builds/{N}`) and App Store Connect
    ///    (`filter[version]={N}`) so >25 subsequent hourly no-op builds never evict `#N`.
    ///    Only if Apple's separate `expired` attribute is `true` do we run the
    ///    recent-builds search once to adopt any newer `passed + VALID + !expired` build.
    /// 3. Before `verified_build` exists:
    ///    - If action-started (`pinned_build_number` in claim), fetch `N` directly by number.
    ///    - If manually started, run the `per_page=25` recent-builds search only until
    ///      the first `passed + VALID + !expired` match `#N` is found.
    /// 4. Persist `VerifiedBuild { marketing_version, buildkite_build_number: N, ... }` on match.
    async fn evaluate_s7_release(&self, step_state: &RunbookStepState, spec: &CheckSpec) -> Result<CheckEvaluation> {
        let Some(bk) = &self.buildkite else {
            return Ok(CheckEvaluation::not_yet_present(
                "Buildkite API token is not configured",
            ));
        };
        let Some(asc) = &self.asc else {
            return Ok(CheckEvaluation::not_yet_present(
                "App Store Connect credentials are not configured",
            ));
        };

        let org = spec.parameters.get("org").and_then(Value::as_str).unwrap_or("flunge");
        let pipeline = spec
            .parameters
            .get("pipeline")
            .and_then(Value::as_str)
            .unwrap_or("mono-boss-ios-release");
        let branch = spec.parameters.get("branch").and_then(Value::as_str).unwrap_or("main");
        let enabled_env = spec
            .parameters
            .get("enabled_env")
            .and_then(Value::as_str)
            .unwrap_or("BOSS_IOS_TESTFLIGHT_ENABLED");
        let bundle_id = spec
            .parameters
            .get("bundle_id")
            .and_then(Value::as_str)
            .unwrap_or("dev.spinyfin.bossios");
        let marketing_version = spec
            .parameters
            .get("marketing_version")
            .and_then(Value::as_str)
            .unwrap_or("1.0.0");

        let Some(pipeline_json) = bk.get_pipeline(org, pipeline).await? else {
            return Ok(CheckEvaluation::not_yet_present(format!(
                "Pipeline {org}/{pipeline} does not exist yet"
            )));
        };
        if BuildkiteApiAdapter::pipeline_env_value(&pipeline_json, enabled_env).as_deref() != Some("1") {
            return Ok(CheckEvaluation::not_yet_present(format!(
                "Pipeline {org}/{pipeline} has {enabled_env} != \"1\""
            )));
        }

        let app_id = match spec.parameters.get("app_id").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => match asc.resolve_app_id(bundle_id).await? {
                Some(id) => id,
                None => {
                    return Ok(CheckEvaluation::not_yet_present(format!(
                        "App Store Connect app record for {bundle_id} not found yet"
                    )));
                }
            },
        };

        // Path (1): Once S7 has persisted verified_build_number N, re-check N directly.
        if let Some(verified) = step_state
            .evidence_detail
            .as_ref()
            .and_then(|d| d.verified_build.as_ref())
            .filter(|v| v.buildkite_build_number > 0)
        {
            let verified_num = verified.buildkite_build_number;
            let (eval, is_expired) = self
                .verify_direct_build(bk, asc, org, pipeline, &app_id, marketing_version, verified_num)
                .await?;
            if eval.outcome == CheckOutcome::Pass || !eval.poll_hints.is_empty() {
                return Ok(eval);
            }
            // If #N expired after TestFlight's 90-day window, try adopting a newer
            // passed + VALID + unexpired release build before reporting regression.
            if is_expired
                && let Some(replacement) = self
                    .find_recent_matching_build(
                        bk,
                        asc,
                        org,
                        pipeline,
                        branch,
                        &app_id,
                        marketing_version,
                        Some(verified_num),
                    )
                    .await?
            {
                return Ok(replacement);
            }
            return Ok(eval);
        }

        // Path (2a): Action-started build carries pinned_build_number in claim note.
        if let Some(pinned) = step_state
            .claim
            .as_ref()
            .and_then(|c| extract_pinned_build_number(&c.note))
        {
            let (eval, _) = self
                .verify_direct_build(bk, asc, org, pipeline, &app_id, marketing_version, pinned)
                .await?;
            return Ok(eval);
        }

        // Path (2b): Manually started build uses per_page=25 search only until first match.
        match self
            .find_recent_matching_build(bk, asc, org, pipeline, branch, &app_id, marketing_version, None)
            .await?
        {
            Some(found) => Ok(found),
            None => Ok(CheckEvaluation::not_yet_present(format!(
                "No passed {branch} build with a VALID unexpired App Store Connect build found yet"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_direct_build(
        &self,
        bk: &BuildkiteApiAdapter,
        asc: &AscApiAdapter,
        org: &str,
        pipeline: &str,
        app_id: &str,
        marketing_version: &str,
        build_number: u64,
    ) -> Result<(CheckEvaluation, bool)> {
        let Some(bk_build) = bk.get_build(org, pipeline, build_number).await? else {
            return Ok((
                CheckEvaluation::not_yet_present(format!(
                    "Buildkite build #{build_number} not found on {org}/{pipeline}"
                )),
                false,
            ));
        };
        if bk_build.is_in_flight() {
            return Ok((
                CheckEvaluation::not_yet_present(format!(
                    "1/2 pending: Buildkite build #{build_number} is {}",
                    bk_build.state
                ))
                .with_poll_hints(BuildkiteApiAdapter::poll_hint_for_build(org, pipeline, &bk_build)),
                false,
            ));
        }
        if bk_build.state != "passed" {
            return Ok((
                CheckEvaluation::fail_malformed(format!(
                    "Buildkite build #{build_number} finished with state \"{}\"",
                    bk_build.state
                )),
                false,
            ));
        }

        let Some(asc_build) = asc.lookup_build_by_number(app_id, build_number).await? else {
            return Ok((
                CheckEvaluation::not_yet_present(format!(
                    "1/2 passed: Buildkite #{build_number} passed · Waiting for build {build_number} in App Store Connect"
                ))
                .with_poll_hints(vec![PollHint::AscBuild {
                    app_id: app_id.to_owned(),
                    build_number,
                }]),
                false,
            ));
        };
        if asc_build.expired {
            return Ok((
                CheckEvaluation::fail_malformed(format!(
                    "App Store Connect build {build_number} has expired (processingState={})",
                    asc_build.processing_state
                )),
                true,
            ));
        }
        let eval = match asc_build.processing_state.as_str() {
            "VALID" => CheckEvaluation::pass_with_detail(
                format!(
                    "2/2 passed: Buildkite #{build_number} passed · ASC build {marketing_version} ({build_number}) VALID"
                ),
                StepEvidenceDetail {
                    signing: None,
                    verified_build: Some(VerifiedBuild {
                        marketing_version: marketing_version.to_owned(),
                        buildkite_build_number: build_number,
                        testflight_build_numbers: vec![build_number.to_string()],
                    }),
                },
            ),
            "PROCESSING" => CheckEvaluation::not_yet_present(format!(
                "1/2 passed: Buildkite #{build_number} passed · Waiting on ASC processingState=PROCESSING"
            ))
            .with_poll_hints(AscApiAdapter::poll_hint_for_build(app_id, build_number, &asc_build)),
            other => CheckEvaluation::fail_malformed(format!(
                "App Store Connect build {build_number} processingState={other}"
            )),
        };
        Ok((eval, false))
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_recent_matching_build(
        &self,
        bk: &BuildkiteApiAdapter,
        asc: &AscApiAdapter,
        org: &str,
        pipeline: &str,
        branch: &str,
        app_id: &str,
        marketing_version: &str,
        min_exclusive_build: Option<u64>,
    ) -> Result<Option<CheckEvaluation>> {
        let bk_builds = bk.list_recent_builds(org, pipeline, branch, 25).await?;
        let asc_builds = asc.list_recent_builds(app_id, 25).await?;

        let valid_asc: HashSet<&str> = asc_builds
            .iter()
            .filter(|b| b.processing_state == "VALID" && !b.expired)
            .map(|b| b.version.as_str())
            .collect();

        let matched = bk_builds
            .iter()
            .filter(|b| b.state == "passed")
            .filter(|b| min_exclusive_build.is_none_or(|min| b.number > min))
            .find(|b| valid_asc.contains(b.number.to_string().as_str()));

        if let Some(build) = matched {
            let n = build.number;
            return Ok(Some(CheckEvaluation::pass_with_detail(
                format!("2/2 passed: Buildkite #{n} passed · ASC build {marketing_version} ({n}) VALID"),
                StepEvidenceDetail {
                    signing: None,
                    verified_build: Some(VerifiedBuild {
                        marketing_version: marketing_version.to_owned(),
                        buildkite_build_number: n,
                        testflight_build_numbers: vec![n.to_string()],
                    }),
                },
            )));
        }

        // If any recent main build is still running or ASC build is PROCESSING, arm polling.
        if let Some(in_flight) = bk_builds.iter().find(|b| b.is_in_flight()) {
            return Ok(Some(
                CheckEvaluation::not_yet_present(format!(
                    "Buildkite build #{0} on {branch} is {1}",
                    in_flight.number, in_flight.state
                ))
                .with_poll_hints(BuildkiteApiAdapter::poll_hint_for_build(org, pipeline, in_flight)),
            ));
        }
        if let Some(processing) = asc_builds
            .iter()
            .find(|b| b.processing_state == "PROCESSING" && !b.expired)
            && let Ok(num) = processing.version.parse::<u64>()
        {
            return Ok(Some(
                CheckEvaluation::not_yet_present(format!("Waiting on ASC build {num} (processingState=PROCESSING)"))
                    .with_poll_hints(AscApiAdapter::poll_hint_for_build(app_id, num, processing)),
            ));
        }

        Ok(None)
    }

    fn timeout_for_spec(&self, spec: &CheckSpec) -> Duration {
        let requested = spec
            .parameters
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .map(Duration::from_secs);
        let (default, max) = match spec.kind {
            CheckKind::EngineState => (DEFAULT_ENGINE_STATE_TIMEOUT, MAX_ENGINE_STATE_TIMEOUT),
            CheckKind::AscApi => (DEFAULT_ASC_TIMEOUT, MAX_ASC_TIMEOUT),
            CheckKind::BuildkiteApi => (DEFAULT_BUILDKITE_TIMEOUT, MAX_BUILDKITE_TIMEOUT),
            CheckKind::AppleSigningFiles => (DEFAULT_APPLE_SIGNING_TIMEOUT, MAX_APPLE_SIGNING_TIMEOUT),
            CheckKind::Composite => {
                let sum: Duration = spec.all_of.iter().map(|child| self.timeout_for_spec(child)).sum();
                let default = if sum.is_zero() {
                    self.config.default_timeout
                } else {
                    sum.min(self.config.max_timeout)
                };
                (default, self.config.max_timeout)
            }
            CheckKind::None => (self.config.default_timeout, self.config.max_timeout),
        };
        clamp_timeout(requested, default, max.min(self.config.max_timeout))
    }

    async fn semaphore_for_run(&self, run_id: &str) -> Arc<Semaphore> {
        let mut map = self.run_semaphores.lock().await;
        map.entry(run_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(self.config.max_concurrent_per_run.max(1))))
            .clone()
    }
}

/// Drive a batch of futures concurrently (bounded by the per-run semaphore inside each future).
async fn futures_batch_exec<F>(futures: Vec<F>, _concurrency: usize) -> Result<Vec<RunCheckResponse>>
where
    F: std::future::Future<Output = Result<RunCheckResponse>>,
{
    let mut pending: Vec<std::pin::Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut out = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let mut ready_idx = None;
        std::future::poll_fn(|cx| {
            for (idx, fut) in pending.iter_mut().enumerate() {
                if let std::task::Poll::Ready(val) = fut.as_mut().poll(cx) {
                    ready_idx = Some((idx, val));
                    return std::task::Poll::Ready(());
                }
            }
            std::task::Poll::Pending
        })
        .await;
        if let Some((idx, val)) = ready_idx {
            pending.remove(idx);
            out.push(val?);
        }
    }
    Ok(out)
}
