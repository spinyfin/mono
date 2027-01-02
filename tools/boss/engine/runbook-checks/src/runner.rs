//! Orchestrates read-only runbook check evaluations with safety limits.
//!
//! Enforces:
//! - `RUNBOOK_SURFACE` shutoff before every external call, poll tick, and write.
//! - Cancellation-safe single-flighted execution per `(run_id, step_id, fingerprint)`
//!   via [`boss_single_flight::AsyncFlights`].
//! - Evaluation and persistence serialized per `(run_id, step_id)`, on state
//!   loaded after any wait; triggers that follow an action never join an older
//!   flight.
//! - Concurrency limit of at most 3 checks per run across every evaluation path.
//! - 15s default / 60s max per-check timeouts (with tighter per-kind bounds).
//! - 30s freshness cache strictly for `CheckTriggerReason::OnOpen`, fenced by fingerprint.
//! - Transient transport errors, timeouts, 429, and 5xx classified as `unavailable`
//!   without mutating step state or cancelling armed polls.
//! - Trigger-reason policy: only `Explicit` and `PostAction` turn
//!   `NotYetPresent` into `FAILED`, including when joining an in-flight passive check.
//! - Secret/token/PEM/base64 scrubbing before persistence.
//! - S7 two-stage direct build-number verification and persistence.
//! - Event-driven wake for `engine_state: paired_device_connected` (S8).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use boss_engine_storage_values::runbook::{
    CheckOutcome, CheckReason, LocalSigningFacts, RunbookCheckResult, RunbookRun, RunbookStepState, StepEvidenceDetail,
    VerifiedBuild,
};
use boss_runbook_format::{CheckKind, CheckSpec, Runbook, Step};
use boss_single_flight::AsyncFlights;
use boss_work_db::WorkDb;
use futures::stream::{self, StreamExt};
use serde_json::Value;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

use crate::apple_signing::{AppleSigningEvaluator, DEFAULT_APPLE_SIGNING_TIMEOUT, MAX_APPLE_SIGNING_TIMEOUT};
use crate::asc_api::{AscApiAdapter, AscClient, DEFAULT_ASC_TIMEOUT, MAX_ASC_TIMEOUT};
use crate::buildkite_api::{BuildkiteApiAdapter, BuildkiteClient, DEFAULT_BUILDKITE_TIMEOUT, MAX_BUILDKITE_TIMEOUT};
use crate::engine_state::{DEFAULT_ENGINE_STATE_TIMEOUT, EngineStateAdapter, MAX_ENGINE_STATE_TIMEOUT};
use crate::poller::ActiveBuildPoller;
use crate::step_locks::StepLocks;
use crate::{
    CheckEvaluation, CheckTriggerReason, CheckUnavailableError, PollHint, RunbookSurfaceDisabled, SurfaceGuard,
    clamp_timeout, extract_pinned_build_number, redact,
};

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
    #[builder(default)]
    pub unavailable: bool,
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
            unavailable: false,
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
            unavailable: false,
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
            unavailable: false,
            outcome: None,
            summary: None,
            poll_hints: Vec::new(),
        }
    }

    fn unavailable(run_id: &str, step_id: &str, summary: String) -> Self {
        Self {
            run_id: run_id.to_owned(),
            step_id: step_id.to_owned(),
            skipped_fresh: false,
            skipped_disabled: false,
            skipped_uncheckable: false,
            unavailable: true,
            outcome: None,
            summary: Some(summary),
            poll_hints: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StepKey {
    run_id: String,
    step_id: String,
    check_fingerprint_sha256: String,
}

#[derive(Debug, Clone)]
enum SharedEvalOutcome {
    Evaluated(Box<CheckEvaluation>),
    Unavailable(String),
    Disabled,
}

#[derive(Debug, Clone)]
struct SharedEvalRecord {
    outcome: SharedEvalOutcome,
    owner_reason: CheckTriggerReason,
    owner_summary: String,
    /// The step's write count once this observation was persisted.
    generation: u64,
}

struct RegisteredRun {
    work_item_id: String,
    definition: Arc<Runbook>,
}

fn step_definition_fingerprint<'a>(step_def: &'a Step, step_state: &'a RunbookStepState) -> &'a str {
    step_def
        .check_fingerprint_sha256
        .as_deref()
        .unwrap_or(&step_state.check_fingerprint_sha256)
}

fn is_stronger_reason(candidate: CheckReason, than: CheckReason) -> bool {
    matches!(
        (candidate, than),
        (CheckReason::Explicit | CheckReason::PostAction, CheckReason::Passive)
    )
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
    in_flight: AsyncFlights<StepKey, std::result::Result<SharedEvalRecord, String>>,
    #[builder(skip)]
    run_semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
    #[builder(skip)]
    step_locks: StepLocks,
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
        let guard: SurfaceGuard = {
            let db = work_db.clone();
            Arc::new(move || db.require_runbook_surface().is_ok())
        };
        Self {
            work_db,
            config,
            engine_state: EngineStateAdapter,
            apple_signing: AppleSigningEvaluator,
            asc: asc_client.map(|c| AscApiAdapter::new(c).with_surface_guard(guard.clone())),
            buildkite: buildkite_client.map(|c| BuildkiteApiAdapter::new(c).with_surface_guard(guard)),
            poller,
            in_flight: AsyncFlights::default(),
            run_semaphores: Mutex::new(HashMap::new()),
            step_locks: StepLocks::default(),
            last_checked: Mutex::new(HashMap::new()),
            registered_runs: Mutex::new(HashMap::new()),
        }
    }

    fn surface_guard(&self) -> SurfaceGuard {
        let db = self.work_db.clone();
        Arc::new(move || db.require_runbook_surface().is_ok())
    }

    fn asc_adapter(&self) -> Option<AscApiAdapter> {
        self.asc
            .as_ref()
            .map(|a| a.clone().with_surface_guard(self.surface_guard()))
    }

    fn buildkite_adapter(&self) -> Option<BuildkiteApiAdapter> {
        self.buildkite
            .as_ref()
            .map(|b| b.clone().with_surface_guard(self.surface_guard()))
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

    /// Remove a previously registered runbook definition (e.g. when a run is closed or deleted).
    pub async fn unregister_run(&self, work_item_id: &str) {
        self.registered_runs.lock().await.remove(work_item_id);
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
    /// registered runbooks with zero polling. Automatically drops stale registrations
    /// whose run no longer exists and isolates per-step errors.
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
        let mut stale_ids = Vec::new();
        for (work_item_id, definition, step_id) in targets {
            match self.work_db.get_runbook(&work_item_id) {
                Ok(None) => {
                    stale_ids.push(work_item_id);
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        step_id = %step_id,
                        error = %err,
                        "failed to load runbook during paired-device wake"
                    );
                    continue;
                }
                Ok(Some(_)) => {}
            }
            // A paired-device handshake is a passive wake (bypasses the 30s on-open
            // freshness cache, keeps NotYetPresent in READY so cable-installed or
            // older builds leave S8 unticked with quiet diagnostic evidence).
            match self
                .run_step(
                    &definition,
                    RunCheckRequest::builder()
                        .work_item_id(&work_item_id)
                        .step_id(&step_id)
                        .reason(CheckTriggerReason::Refocus)
                        .build(),
                )
                .await
            {
                Ok(resp) => responses.push(resp),
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        step_id = %step_id,
                        error = %err,
                        "paired-device wake check failed; continuing to remaining steps"
                    );
                }
            }
        }
        if !stale_ids.is_empty() {
            let mut runs = self.registered_runs.lock().await;
            for id in stale_ids {
                runs.remove(&id);
            }
        }
        Ok(responses)
    }

    /// Evaluate all active checkable steps in `definition` with bounded concurrency (max 3).
    /// Continues past individual step errors so sibling checks complete.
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

        let concurrency = self.effective_concurrency_limit();
        let def = Arc::new(definition.clone());
        let results: Vec<RunCheckResponse> = stream::iter(step_ids)
            .map(|step_id| {
                let def = def.clone();
                async move {
                    match self
                        .run_step(
                            &def,
                            RunCheckRequest::builder()
                                .work_item_id(work_item_id)
                                .step_id(&step_id)
                                .reason(reason)
                                .build(),
                        )
                        .await
                    {
                        Ok(resp) => Some(resp),
                        Err(err) => {
                            tracing::warn!(
                                work_item_id = %work_item_id,
                                step_id = %step_id,
                                error = %err,
                                "runbook check failed during run_all; continuing to remaining steps"
                            );
                            None
                        }
                    }
                }
            })
            .buffer_unordered(concurrency)
            .filter_map(|opt| async move { opt })
            .collect()
            .await;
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

        // Fence against stale in-memory definitions after a reconciliation.
        let eval_fp = step_definition_fingerprint(step_def, step_state).to_owned();
        if eval_fp != step_state.check_fingerprint_sha256 {
            anyhow::bail!(
                "check definition changed for step `{step_id}`: supplied definition fingerprint does not match active stored definition"
            );
        }

        let key = StepKey {
            run_id: run.id.clone(),
            step_id: step_id.clone(),
            check_fingerprint_sha256: eval_fp.clone(),
        };

        // 30s freshness cache applies ONLY to OnOpen checks (never to poll ticks or stale steps).
        if allow_freshness_cache && !step_state.check_stale {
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

        // A check that follows an action must never be satisfied by an observation
        // that started before it, so it does not join an existing flight. The step
        // lock makes its own observation wait for any older one to be written.
        let evaluate = || self.run_owned_evaluation(&run.id, &step_id, &eval_fp, check_spec, &request);
        let mut joined = false;
        let mut record = if request.reason.follows_action() {
            evaluate().await?
        } else {
            joined = true;
            self.in_flight
                .run(key.clone(), || {
                    joined = false;
                    let owned = evaluate();
                    async { owned.await.map_err(|err| err.to_string()) }
                })
                .await
                .map_err(|msg| anyhow::anyhow!("{msg}"))?
        };

        // A caller that joined another's flight applies its own persistence
        // policy and action_triggered flag. If a newer observation was written in
        // the meantime, the shared one is stale and must be taken again.
        if joined && let SharedEvalOutcome::Evaluated(eval) = &record.outcome {
            let stronger = is_stronger_reason(request.reason.storage_reason(), record.owner_reason.storage_reason());
            let arm = request.action_triggered && !eval.poll_hints.is_empty();
            if stronger || arm {
                let generation = self.step_locks.lock(&run.id, &step_id).await;
                if *generation != record.generation {
                    drop(generation);
                    record = evaluate().await?;
                } else {
                    if arm {
                        self.poller
                            .arm(&request.work_item_id, &run.id, &step_id, true, Instant::now())
                            .await;
                    }
                    if stronger {
                        // Re-record under the waiter's stronger reason (e.g. Explicit joining OnOpen).
                        record.owner_summary = self.persist_evaluation(&run.id, &step_id, &eval_fp, eval, &request)?;
                    }
                }
            }
        }

        match record.outcome {
            SharedEvalOutcome::Disabled => Ok(RunCheckResponse::disabled(&step_id)),
            SharedEvalOutcome::Unavailable(summary) => Ok(RunCheckResponse::unavailable(&run.id, &step_id, summary)),
            SharedEvalOutcome::Evaluated(eval) => Ok(RunCheckResponse {
                run_id: run.id,
                step_id,
                skipped_fresh: false,
                skipped_disabled: false,
                skipped_uncheckable: false,
                unavailable: false,
                outcome: Some(eval.outcome),
                summary: Some(record.owner_summary),
                poll_hints: eval.poll_hints,
            }),
        }
    }

    /// Observe and persist one step. The run and step state are loaded only after
    /// every wait, so the observation never starts from superseded facts.
    async fn run_owned_evaluation(
        &self,
        run_id: &str,
        step_id: &str,
        eval_fingerprint: &str,
        check_spec: &CheckSpec,
        request: &RunCheckRequest,
    ) -> Result<SharedEvalRecord> {
        // Permit before step lock: `record_local_signing_check` takes only the
        // step lock, so it never queues behind checks waiting for a permit.
        let semaphore = self.semaphore_for_run(run_id).await;
        let _permit = semaphore.acquire_owned().await.context("semaphore closed")?;
        let mut generation = self.step_locks.lock(run_id, step_id).await;

        let Some(run) = self.work_db.get_runbook(&request.work_item_id)? else {
            anyhow::bail!("runbook run not found for work item `{}`", request.work_item_id);
        };
        let Some(step_state) = run.steps.iter().find(|s| s.active && s.step_id == step_id) else {
            anyhow::bail!("step `{step_id}` is not active in run `{}`", run.id);
        };
        anyhow::ensure!(
            step_state.check_fingerprint_sha256 == eval_fingerprint,
            "check definition changed for step `{step_id}` while the check was waiting"
        );

        let outcome = if self.is_surface_enabled().await {
            self.execute_single_step(check_spec, &run, step_state).await?
        } else {
            SharedEvalOutcome::Disabled
        };
        let owner_summary = match &outcome {
            SharedEvalOutcome::Disabled => String::new(),
            SharedEvalOutcome::Unavailable(msg) => msg.clone(),
            SharedEvalOutcome::Evaluated(eval) => {
                let summary = self.persist_evaluation(&run.id, step_id, eval_fingerprint, eval, request)?;
                *generation += 1;
                self.update_poller_for_eval(
                    &request.work_item_id,
                    &run.id,
                    step_id,
                    &eval.poll_hints,
                    request.action_triggered,
                )
                .await;
                self.last_checked.lock().await.insert(
                    StepKey {
                        run_id: run.id.clone(),
                        step_id: step_id.to_owned(),
                        check_fingerprint_sha256: eval_fingerprint.to_owned(),
                    },
                    Instant::now(),
                );
                summary
            }
        };
        Ok(SharedEvalRecord {
            outcome,
            owner_reason: request.reason,
            owner_summary,
            generation: *generation,
        })
    }

    fn persist_evaluation(
        &self,
        run_id: &str,
        step_id: &str,
        eval_fingerprint: &str,
        eval: &CheckEvaluation,
        request: &RunCheckRequest,
    ) -> Result<String> {
        let summary_text =
            if eval.outcome == CheckOutcome::NotYetPresent && request.reason.storage_reason() == CheckReason::Passive {
                format!("{} · {}", eval.summary, request.reason.passive_suffix())
            } else {
                eval.summary.clone()
            };
        let scrubbed_summary = redact::scrub(&summary_text);

        let check_result = RunbookCheckResult::builder()
            .check_fingerprint_sha256(eval_fingerprint.to_owned())
            .outcome(eval.outcome)
            .reason(request.reason.storage_reason())
            .summary(scrubbed_summary.clone())
            .maybe_detail(eval.detail.clone())
            .build();
        self.work_db.record_runbook_check(run_id, step_id, &check_result)?;
        Ok(scrubbed_summary)
    }

    async fn update_poller_for_eval(
        &self,
        work_item_id: &str,
        run_id: &str,
        step_id: &str,
        poll_hints: &[PollHint],
        action_triggered: bool,
    ) {
        if poll_hints.is_empty() {
            self.poller.cancel(run_id, step_id).await;
        } else {
            self.poller
                .arm(work_item_id, run_id, step_id, action_triggered, Instant::now())
                .await;
        }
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
        let Some(run_id) = self.work_db.get_runbook(work_item_id)?.map(|run| run.id) else {
            anyhow::bail!("runbook run not found for work item `{work_item_id}`");
        };
        let mut generation = self.step_locks.lock(&run_id, step_id).await;
        if !self.is_surface_enabled().await {
            return Ok(RunCheckResponse::disabled(step_id));
        }
        let Some(run) = self.work_db.get_runbook(work_item_id)? else {
            anyhow::bail!("runbook run not found for work item `{work_item_id}`");
        };
        let Some(step_state) = run.steps.iter().find(|s| s.active && s.step_id == step_id) else {
            anyhow::bail!("step `{step_id}` is not active in run `{}`", run.id);
        };
        let eval_fp = step_definition_fingerprint(step_def, step_state).to_owned();
        if eval_fp != step_state.check_fingerprint_sha256 {
            anyhow::bail!(
                "check definition changed for step `{step_id}`: supplied definition fingerprint does not match active stored definition"
            );
        }
        let raw_eval = self.apple_signing.evaluate(check_spec, Some(&facts), now_ms);
        let scrubbed_summary = redact::scrub(&raw_eval.summary);
        let result = RunbookCheckResult::builder()
            .check_fingerprint_sha256(eval_fp.clone())
            .outcome(raw_eval.outcome)
            .reason(CheckTriggerReason::PostAction.storage_reason())
            .summary(scrubbed_summary.clone())
            .maybe_detail(raw_eval.detail)
            .build();
        self.work_db.record_runbook_check(&run.id, step_id, &result)?;
        *generation += 1;
        self.last_checked.lock().await.insert(
            StepKey {
                run_id: run.id.clone(),
                step_id: step_id.to_owned(),
                check_fingerprint_sha256: eval_fp,
            },
            Instant::now(),
        );
        Ok(RunCheckResponse {
            run_id: run.id,
            step_id: step_id.to_owned(),
            skipped_fresh: false,
            skipped_disabled: false,
            skipped_uncheckable: false,
            unavailable: false,
            outcome: Some(raw_eval.outcome),
            summary: Some(scrubbed_summary),
            poll_hints: Vec::new(),
        })
    }

    /// Execute one round of due active-build polls at `now`.
    /// Continues past individual target errors so remaining polls still execute.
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
            match self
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
                .await
            {
                Ok(resp) => responses.push(resp),
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %target.work_item_id,
                        step_id = %target.key.step_id,
                        error = %err,
                        "active-build poll tick failed; continuing to remaining targets"
                    );
                }
            }
        }
        Ok(responses)
    }

    async fn execute_single_step(
        &self,
        check_spec: &CheckSpec,
        run: &RunbookRun,
        step_state: &RunbookStepState,
    ) -> Result<SharedEvalOutcome> {
        let timeout = self.timeout_for_spec(check_spec);
        let eval_future = self.dispatch_check(run, step_state, check_spec);
        let raw_eval = match tokio::time::timeout(timeout, eval_future).await {
            Ok(Ok(eval)) => eval,
            Ok(Err(err)) if err.downcast_ref::<RunbookSurfaceDisabled>().is_some() => {
                self.poller.cancel_all().await;
                return Ok(SharedEvalOutcome::Disabled);
            }
            Ok(Err(err)) if err.downcast_ref::<CheckUnavailableError>().is_some() => {
                if !self.is_surface_enabled().await {
                    return Ok(SharedEvalOutcome::Disabled);
                }
                return Ok(SharedEvalOutcome::Unavailable(redact::scrub(&err.to_string())));
            }
            Ok(Err(err)) => CheckEvaluation::fail_malformed(format!("Check error: {err}")),
            Err(_) => {
                if !self.is_surface_enabled().await {
                    return Ok(SharedEvalOutcome::Disabled);
                }
                return Ok(SharedEvalOutcome::Unavailable(format!(
                    "Check timed out after {}s",
                    timeout.as_secs()
                )));
            }
        };

        // Re-check RUNBOOK_SURFACE before writing results or arming polls.
        if !self.is_surface_enabled().await {
            return Ok(SharedEvalOutcome::Disabled);
        }

        Ok(SharedEvalOutcome::Evaluated(Box::new(raw_eval)))
    }

    async fn dispatch_check(
        &self,
        run: &RunbookRun,
        step_state: &RunbookStepState,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        if spec.kind == CheckKind::None {
            return Ok(CheckEvaluation::not_yet_present(
                spec.reason.as_deref().unwrap_or("No automatic check configured"),
            ));
        }
        self.dispatch_check_leaf(run, step_state, spec).await
    }

    /// Evaluate `composite` checks, including S7's direct build-number verification
    /// and persistence across unlimited subsequent hourly no-op builds.
    async fn evaluate_composite(
        &self,
        run: &RunbookRun,
        step_state: &RunbookStepState,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        if !self.is_surface_enabled().await {
            return Err(RunbookSurfaceDisabled.into());
        }
        if let Err(message) = spec.validate_composite() {
            return Ok(CheckEvaluation::fail_malformed(message));
        }
        if spec.parameters.get("mode").and_then(Value::as_str) == Some("testflight_release") {
            return self.evaluate_s7_release(step_state, spec).await;
        }

        let mut summaries = Vec::new();
        let mut poll_hints = Vec::new();
        let mut merged_detail: Option<StepEvidenceDetail> = None;

        for (idx, child) in spec.all_of.iter().enumerate() {
            if !self.is_surface_enabled().await {
                return Err(RunbookSurfaceDisabled.into());
            }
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
            CheckKind::AscApi => match self.asc_adapter() {
                Some(asc) => asc.evaluate(spec).await,
                None => Ok(CheckEvaluation::not_yet_present(
                    "App Store Connect credentials are not configured",
                )),
            },
            CheckKind::BuildkiteApi => match self.buildkite_adapter() {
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
        let Some(bk) = self.buildkite_adapter() else {
            return Ok(CheckEvaluation::not_yet_present(
                "Buildkite API token is not configured",
            ));
        };
        let Some(asc) = self.asc_adapter() else {
            return Ok(CheckEvaluation::not_yet_present(
                "App Store Connect credentials are not configured",
            ));
        };

        let org = spec.parameters["org"].as_str().expect("validated release spec");
        let pipeline = spec.parameters["pipeline"].as_str().expect("validated release spec");
        let branch = spec.parameters["branch"].as_str().expect("validated release spec");
        let enabled_env = spec.parameters["enabled_env"].as_str().expect("validated release spec");
        let bundle_id = spec.parameters["bundle_id"].as_str().expect("validated release spec");
        let marketing_version = spec.parameters["marketing_version"]
            .as_str()
            .expect("validated release spec");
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

        let context = ReleaseCheckContext::builder()
            .bk(&bk)
            .asc(&asc)
            .org(org)
            .pipeline(pipeline)
            .app_id(&app_id)
            .marketing_version(marketing_version)
            .build();

        // Path (1): Once S7 has persisted verified_build_number N, re-check N directly.
        if let Some(verified) = step_state
            .evidence_detail
            .as_ref()
            .and_then(|d| d.verified_build.as_ref())
            .filter(|v| v.buildkite_build_number > 0)
        {
            let verified_num = verified.buildkite_build_number;
            let (eval, is_expired) = self.verify_direct_build(&context, verified_num).await?;
            if eval.outcome == CheckOutcome::Pass || !eval.poll_hints.is_empty() {
                return Ok(eval);
            }
            // If #N expired after TestFlight's 90-day window, try adopting a newer
            // passed + VALID + unexpired release build before reporting regression.
            // While a replacement is still building, keep reporting the expired build
            // as a failure but carry its poll hints so polling continues.
            if is_expired
                && let Some(replacement) = self
                    .find_recent_matching_build(&context, branch, Some(verified_num))
                    .await?
            {
                if replacement.outcome == CheckOutcome::Pass {
                    return Ok(replacement);
                }
                if replacement.outcome == CheckOutcome::InProgress {
                    return Ok(eval.with_poll_hints(replacement.poll_hints));
                }
            }
            return Ok(eval);
        }

        // Path (2a): Action-started build carries pinned_build_number in claim note.
        if let Some(pinned) = step_state
            .claim
            .as_ref()
            .and_then(|c| extract_pinned_build_number(&c.note))
        {
            let (eval, _) = self.verify_direct_build(&context, pinned).await?;
            return Ok(eval);
        }

        // Path (2b): Manually started build uses per_page=25 search only until first match.
        match self.find_recent_matching_build(&context, branch, None).await? {
            Some(found) => Ok(found),
            None => Ok(CheckEvaluation::not_yet_present(format!(
                "No passed {branch} build with a VALID unexpired App Store Connect build found yet"
            ))),
        }
    }

    async fn verify_direct_build(
        &self,
        context: &ReleaseCheckContext<'_>,
        build_number: u64,
    ) -> Result<(CheckEvaluation, bool)> {
        let ReleaseCheckContext {
            bk,
            asc,
            org,
            pipeline,
            app_id,
            marketing_version,
        } = *context;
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
                CheckEvaluation::in_progress(format!(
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
                CheckEvaluation::in_progress(format!(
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
            "PROCESSING" => CheckEvaluation::in_progress(format!(
                "1/2 passed: Buildkite #{build_number} passed · Waiting on ASC processingState=PROCESSING"
            ))
            .with_poll_hints(AscApiAdapter::poll_hint_for_build(app_id, build_number, &asc_build)),
            other => CheckEvaluation::fail_malformed(format!(
                "App Store Connect build {build_number} processingState={other}"
            )),
        };
        Ok((eval, false))
    }

    async fn find_recent_matching_build(
        &self,
        context: &ReleaseCheckContext<'_>,
        branch: &str,
        min_exclusive_build: Option<u64>,
    ) -> Result<Option<CheckEvaluation>> {
        let ReleaseCheckContext {
            bk,
            asc,
            org,
            pipeline,
            app_id,
            marketing_version,
        } = *context;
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
                CheckEvaluation::in_progress(format!(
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
                CheckEvaluation::in_progress(format!("Waiting on ASC build {num} (processingState=PROCESSING)"))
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
                let release_form = spec.parameters.get("mode").and_then(Value::as_str) == Some("testflight_release");
                let sum: Duration = spec.all_of.iter().map(|child| self.timeout_for_spec(child)).sum();
                let default = if release_form {
                    (DEFAULT_BUILDKITE_TIMEOUT + DEFAULT_ASC_TIMEOUT).min(self.config.max_timeout)
                } else if sum.is_zero() {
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

    fn effective_concurrency_limit(&self) -> usize {
        self.config
            .max_concurrent_per_run
            .clamp(1, MAX_CONCURRENT_CHECKS_PER_RUN)
    }

    async fn semaphore_for_run(&self, run_id: &str) -> Arc<Semaphore> {
        let limit = self.effective_concurrency_limit();
        let mut map = self.run_semaphores.lock().await;
        map.entry(run_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(limit)))
            .clone()
    }
}

// Shared service and release identity for direct and recent-build verification.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ReleaseCheckContext<'a> {
    bk: &'a BuildkiteApiAdapter,
    asc: &'a AscApiAdapter,
    org: &'a str,
    pipeline: &'a str,
    app_id: &'a str,
    marketing_version: &'a str,
}
