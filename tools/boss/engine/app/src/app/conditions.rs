//! Live engine "current conditions" aggregator and `GetConditions` RPC handler.
//!
//! Aggregates active operational conditions from signals the engine already
//! maintains in memory and `state.db`, expiring each entry automatically as
//! soon as its backing signal clears:
//! - `driver_quota_exhausted` — active driver quota holds (`WorkDb::driver_availability`).
//! - `driver_quota_near_limit` — dispatch-applicable provider quota windows at or above
//!   [`QUOTA_NEAR_LIMIT_USED_PERCENT`] (`QuotaCache::cached_snapshot`), while below 100%.
//! - `driver_credential_failure` — provider authentication / sign-in failures from
//!   quota probes (`DriverQuotaFailureKind::NotAuthenticated`), hard driver auth
//!   refusals, or auth-classified pre-start failure streaks.
//! - `driver_cli_admission_refused` — definite CLI refusals for allocated or pinned drivers.
//! - `driver_spawn_failure_streak` — non-auth consecutive pre-start spawn failure streaks
//!   (`PreStartStreakTracker::active_alerts`).
//! - `ci_infrastructure_failure` — infrastructure-classified CI failures (`verdict = 'infra'`)
//!   across currently open PRs (`WorkDb::list_active_ci_infra_classifications`).
//! - `ci_stalled` — fleet-wide CI stall detected by the merge poller when at least three open
//!   PRs have non-person-gated required CI checks pending with no check or job state change for
//!   the configured stall threshold after automatic retries (behind `ci_stall_detection`, default off).
//! - `driver_throttling_storm` — sustained Bedrock HTTP 429 retries seen in the workers' throttle
//!   telemetry (`BedrockThrottleMonitor`, behind `bedrock_throttle_telemetry`, default on). Visibility
//!   only: it never changes concurrency or dispatch, and clears after five quiet minutes.
//! - `kiro_concurrency_limited` — Kiro's adaptive credit-rate cap is active
//!   (`DriverAvailability::kiro_concurrency`). Kiro stays eligible; new allocated
//!   work overflows onto other drivers.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_bedrock_throttle::BedrockThrottleSnapshot;
use boss_engine_merge_poller::CiStallState;
use boss_feature_flags::{BEDROCK_THROTTLE_TELEMETRY_FLAG, CI_STALL_DETECTION_FLAG};
use boss_protocol::{
    CiFailureClassification, ConditionKind, ConditionScope, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO,
    DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaSnapshot, DriverTrafficSplit,
    EngineCondition, SpawnFailureStreak,
};
use boss_work_db::{DriverAvailability, DriverExhaustion};

use super::*;

/// Provider quota usage percentage at which a dispatch-applicable window
/// raises a `driver_quota_near_limit` condition (below 100% exhaustion).
pub(super) const QUOTA_NEAR_LIMIT_USED_PERCENT: f64 = 90.0;

/// Retains `since_epoch_s` across refreshes for conditions whose backing source
/// stamps only the latest observation time (e.g. `QuotaCache` snapshots). Keys
/// absent from a pass are pruned immediately so a cleared condition starts a
/// fresh `since_epoch_s` if it recurs later.
#[derive(Debug, Default)]
pub(super) struct ConditionSinceTracker {
    first_seen: StdMutex<HashMap<(ConditionKind, ConditionScope), i64>>,
}

fn is_fleet_review_kind(kind: ConditionKind) -> bool {
    matches!(
        kind,
        ConditionKind::InfrastructureUnreachable | ConditionKind::CiStalled | ConditionKind::MergeDetectionStalled
    )
}

fn resolved_since(kind: ConditionKind, prior: Option<i64>, observed: i64) -> i64 {
    match prior {
        Some(prior) if !matches!(kind, ConditionKind::CiStalled | ConditionKind::MergeDetectionStalled) => {
            prior.min(observed)
        }
        Some(_) => observed,
        None => observed,
    }
}

impl ConditionSinceTracker {
    fn resolve_and_prune(&self, conditions: &mut [EngineCondition]) {
        let mut map = self.first_seen.lock().expect("condition since tracker poisoned");
        let mut active_keys = HashMap::with_capacity(conditions.len());
        for cond in conditions.iter_mut() {
            let key = (cond.kind, cond.scope.clone());
            let since = resolved_since(cond.kind, map.get(&key).copied(), cond.since_epoch_s);
            cond.since_epoch_s = since;
            cond.last_seen_epoch_s = cond.last_seen_epoch_s.max(since);
            active_keys.insert(key, since);
        }
        *map = active_keys;
    }

    /// Update and prune only fleet-review keys so a 15s episode sweep cannot
    /// drop display keys.
    fn resolve_and_prune_fleet(&self, conditions: &mut [EngineCondition]) {
        let mut map = self.first_seen.lock().expect("condition since tracker poisoned");
        let mut active_keys = HashMap::with_capacity(conditions.len());
        for cond in conditions.iter_mut() {
            debug_assert!(is_fleet_review_kind(cond.kind));
            let key = (cond.kind, cond.scope.clone());
            let since = resolved_since(cond.kind, map.get(&key).copied(), cond.since_epoch_s);
            cond.since_epoch_s = since;
            cond.last_seen_epoch_s = cond.last_seen_epoch_s.max(since);
            active_keys.insert(key, since);
        }
        map.retain(|(kind, _), _| !is_fleet_review_kind(*kind));
        map.extend(active_keys);
    }

    #[cfg(test)]
    fn tracked_kinds(&self) -> Vec<ConditionKind> {
        self.first_seen
            .lock()
            .expect("condition since tracker poisoned")
            .keys()
            .map(|(kind, _)| *kind)
            .collect()
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ConditionInputs<'a> {
    pub agy_credit_aware: bool,
    #[builder(default)]
    pub claude_credit_aware: bool,
    #[builder(default)]
    pub codex_credit_aware: bool,
    pub cli_refusals: &'a BTreeMap<String, String>,
    pub availability: Option<&'a DriverAvailability>,
    pub exhaustion_entries: &'a BTreeMap<String, DriverExhaustion>,
    pub quota_snapshot: &'a DriverQuotaSnapshot,
    pub spawn_streaks: &'a [SpawnFailureStreak],
    pub active_ci_infra: &'a [CiFailureClassification],
    pub ci_stall: Option<&'a CiStallState>,
    pub bedrock_throttle: Option<&'a BedrockThrottleSnapshot>,
}

pub(super) fn record_fleet_episodes(server_state: &ServerState) -> anyhow::Result<()> {
    let conditions = build_fleet_registry_conditions(server_state)?;
    boss_engine_runtime::fleet_condition_sweep::run_pass(
        &server_state.work_db,
        &conditions,
        &server_state.feature_flags,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
}

#[doc(alias = "fixture_control")]
pub(super) fn build_current_conditions(server_state: &ServerState) -> Vec<EngineCondition> {
    build_current_conditions_with_availability(server_state, None)
}

/// Build conditions from the availability snapshot a caller already read, so
/// one availability refresh does not re-run the Bedrock spend query.
pub(super) fn build_current_conditions_with_availability(
    server_state: &ServerState,
    availability: Option<&DriverAvailability>,
) -> Vec<EngineCondition> {
    let post_start = server_state
        .work_db
        .active_post_start_failure_streaks()
        .unwrap_or_else(|error| {
            tracing::warn!(?error, "conditions: could not load post-start failure streaks");
            Vec::new()
        });
    build_current_conditions_with_post_start_and_availability(server_state, &post_start, availability)
}

pub(super) fn build_current_conditions_with_post_start(
    server_state: &ServerState,
    post_start: &[SpawnFailureStreak],
) -> Vec<EngineCondition> {
    build_current_conditions_with_post_start_and_availability(server_state, post_start, None)
}

pub(super) fn build_current_conditions_with_post_start_and_availability(
    server_state: &ServerState,
    post_start: &[SpawnFailureStreak],
    availability: Option<&DriverAvailability>,
) -> Vec<EngineCondition> {
    build_registry_conditions_with_post_start(server_state, post_start, availability).unwrap_or_else(|error| {
        tracing::warn!(?error, "conditions: could not read fleet signals");
        Vec::new()
    })
}

/// The full registry, including display conditions.
/// A failed fleet read is an error, not evidence that an episode has cleared.
#[cfg(test)]
pub(super) fn build_registry_conditions(server_state: &ServerState) -> anyhow::Result<Vec<EngineCondition>> {
    let post_start = server_state.work_db.active_post_start_failure_streaks()?;
    build_registry_conditions_with_post_start(server_state, &post_start, None)
}

/// Fleet-review kinds only: network outages, CI stall, and merge-detection stall.
/// Skips display tables (quota, CLI refusals, spawn streaks, …) so the 15s
/// episode sweep neither queries them nor writes their keys into the since tracker.
fn build_fleet_registry_conditions(server_state: &ServerState) -> anyhow::Result<Vec<EngineCondition>> {
    let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut conditions = collect_fleet_conditions(server_state, now_epoch_s)?;
    conditions.sort_by_key(|condition| condition_priority(condition.kind));
    server_state
        .condition_since_tracker
        .resolve_and_prune_fleet(&mut conditions);
    Ok(conditions)
}

fn build_registry_conditions_with_post_start(
    server_state: &ServerState,
    post_start: &[SpawnFailureStreak],
    availability: Option<&DriverAvailability>,
) -> anyhow::Result<Vec<EngineCondition>> {
    let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let loaded_availability = if availability.is_none() {
        match server_state.work_db.driver_availability() {
            Ok(avail) => Some(avail),
            Err(error) => {
                tracing::warn!(?error, "conditions: could not load driver availability");
                None
            }
        }
    } else {
        None
    };
    let availability = availability.or(loaded_availability.as_ref());
    let exhaustion_entries = server_state.work_db.list_driver_exhaustion().unwrap_or_default();
    let mut quota_snapshot = server_state.driver_quota.cached_snapshot();
    // An in-flight probe does not retract what was last observed: conditions
    // keep reporting the previous figures until the new ones land.
    quota_snapshot.pending_drivers.clear();
    quota_snapshot
        .entries
        .retain(|entry| !matches!(entry.driver.as_str(), "agy" | "agy-3p"));
    quota_snapshot
        .entries
        .extend(server_state.work_db.recorded_credit_entries().unwrap_or_default());
    if let Err(error) = server_state.work_db.annotate_usage_credit_capacity(&mut quota_snapshot) {
        tracing::warn!(?error, "conditions: could not annotate usage credit capacity");
    }
    let mut spawn_streaks = server_state.execution_coordinator.pre_start_streaks().active_alerts();
    spawn_streaks.extend_from_slice(post_start);
    let active_ci_infra = match server_state.work_db.list_active_ci_infra_classifications() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                ?error,
                "conditions: could not load active CI infrastructure classifications"
            );
            Vec::new()
        }
    };
    let cli_refusals = match server_state.work_db.relevant_driver_cli_refusals() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(?error, "conditions: could not load CLI admission refusals");
            BTreeMap::new()
        }
    };
    let bedrock_throttle = server_state
        .feature_flags
        .is_enabled(BEDROCK_THROTTLE_TELEMETRY_FLAG)
        .then(|| server_state.bedrock_throttle.snapshot(now_epoch_s.saturating_mul(1000)));
    let github_paused_since = server_state.is_github_traffic_paused().then(|| {
        server_state
            .github_traffic_paused_since_epoch_s()
            .unwrap_or(now_epoch_s)
    });
    let mut conditions = aggregate_conditions_with_github_pause(
        ConditionInputs {
            claude_credit_aware: server_state
                .feature_flags
                .is_enabled(boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG),
            codex_credit_aware: server_state
                .feature_flags
                .is_enabled(boss_feature_flags::CODEX_CREDIT_AWARE_FLAG),
            agy_credit_aware: server_state
                .feature_flags
                .is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG),
            cli_refusals: &cli_refusals,
            availability,
            exhaustion_entries: &exhaustion_entries,
            quota_snapshot: &quota_snapshot,
            spawn_streaks: &spawn_streaks,
            active_ci_infra: &active_ci_infra,
            ci_stall: None,
            bedrock_throttle: bedrock_throttle.as_ref(),
        },
        github_paused_since,
        &ConditionSinceTracker::default(),
        now_epoch_s,
    );
    conditions.extend(collect_fleet_conditions(server_state, now_epoch_s)?);
    conditions.sort_by_key(|condition| condition_priority(condition.kind));
    server_state.condition_since_tracker.resolve_and_prune(&mut conditions);
    Ok(conditions)
}

fn collect_fleet_conditions(server_state: &ServerState, now_epoch_s: i64) -> anyhow::Result<Vec<EngineCondition>> {
    let mut conditions = Vec::new();
    if server_state.feature_flags.is_enabled(CI_STALL_DETECTION_FLAG)
        && let Some(stall) = server_state.ci_stall.borrow().clone()
    {
        conditions.push(ci_stalled_condition(&stall));
    }
    for signal in server_state
        .work_db
        .progression_network_signals()?
        .into_iter()
        .filter(|signal| signal.kind == boss_work_db::NetworkSignalKind::EndpointOutage && signal.waiting_items > 0)
    {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::InfrastructureUnreachable)
                .scope(ConditionScope::Queue(format!(
                    "infrastructure:{}:{}",
                    signal.host_id, signal.endpoint
                )))
                .since_epoch_s(signal.since_epoch_s)
                .last_seen_epoch_s(now_epoch_s)
                .evidence(format!(
                    "{} work item(s) waiting on unreachable endpoint {} from host {}",
                    signal.waiting_items, signal.endpoint, signal.host_id
                ))
                .recommended_handling("Inspect engine network probes; waiting work resumes when the endpoint recovers.")
                .fleet_evidence(boss_protocol::FleetConditionEvidence::InfrastructureUnreachable {
                    host_id: signal.host_id,
                    endpoint: signal.endpoint,
                    waiting_items: signal.waiting_items,
                })
                .build(),
        );
    }
    if let Some(stall) = server_state.merge_detection_stall.borrow().as_ref() {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::MergeDetectionStalled)
                .scope(ConditionScope::Queue("merge_detection".into()))
                .since_epoch_s(stall.first_abandoned_epoch_s)
                .last_seen_epoch_s(stall.latest_abandoned_epoch_s)
                .evidence(format!(
                    "{} consecutive detection passes abandoned; {} unfinished items",
                    stall.consecutive_abandoned,
                    stall.timings.items_unfinished()
                ))
                .recommended_handling(
                    "Inspect merge-poller health and pass timings. The condition clears after a complete open-PR walk.",
                )
                .fleet_evidence(boss_protocol::FleetConditionEvidence::MergeDetectionStalled {
                    consecutive_abandoned: stall.consecutive_abandoned,
                    unfinished_items: stall.timings.items_unfinished(),
                })
                .build(),
        );
    }
    Ok(conditions)
}

fn ci_stalled_condition(stall: &CiStallState) -> EngineCondition {
    let prs: Vec<String> = stall
        .waiting_pr_urls
        .iter()
        .map(|url| boss_github::pr_url::compact_pr_label(url).unwrap_or_else(|| url.trim().to_owned()))
        .collect();
    let pr_list = if prs.is_empty() {
        String::new()
    } else if prs.len() <= 4 {
        format!(" ({})", prs.join(", "))
    } else {
        format!(" ({}, +{} more)", prs[..4].join(", "), prs.len() - 4)
    };
    let retry_suffix = if stall.auto_retried_prs > 0 {
        format!(
            "; {} waiting PR(s) already had automatic infra retries",
            stall.auto_retried_prs
        )
    } else {
        String::new()
    };
    let since_iso = boss_engine_utils::iso8601::format_epoch_iso8601(stall.since_epoch_s);
    let evidence = format!(
        "{} open PR(s) waiting on required CI checks with no check or job state change since {since_iso}{pr_list}{retry_suffix}",
        stall.waiting_prs,
    );
    EngineCondition::builder()
        .kind(ConditionKind::CiStalled)
        .fleet_evidence(boss_protocol::FleetConditionEvidence::CiStalled {
            waiting_pr_urls: stall.waiting_pr_urls.clone(),
            auto_retried_prs: stall.auto_retried_prs,
        })
        .scope(ConditionScope::Queue("ci".to_owned()))
        .since_epoch_s(stall.since_epoch_s)
        .last_seen_epoch_s(stall.last_seen_epoch_s.max(stall.since_epoch_s))
        .evidence(evidence)
        .recommended_handling(
            "CI checks across multiple open PRs have not changed state past the stall threshold. \
             Inspect CI provider/runner status and queued jobs; do not open code-fix revisions \
             for stalled pending checks. Condition clears automatically when any check moves.",
        )
        .build()
}

pub(super) async fn handle_get_conditions(ctx: Dispatch, req: rpc::GetConditions) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetConditions = req;
    let post_start = match server_state.read_post_start_streaks().await {
        Ok(streaks) => streaks,
        Err(error) => {
            tracing::warn!(?error, "conditions: could not load post-start failure streaks");
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: "Could not read engine conditions".into(),
                },
            );
            return;
        }
    };
    let conditions = build_current_conditions_with_post_start(&server_state, &post_start);
    send_response(
        &sink,
        &request_id,
        FrontendEvent::ConditionsResult {
            enabled: true,
            conditions,
        },
    );
}

#[derive(Default)]
struct CredentialFailureAccumulator {
    since_epoch_s: Option<i64>,
    last_seen_epoch_s: Option<i64>,
    reasons: Vec<String>,
}

impl CredentialFailureAccumulator {
    fn push(&mut self, since: i64, last_seen: i64, reason: String) {
        self.since_epoch_s = Some(self.since_epoch_s.map_or(since, |old| old.min(since)));
        self.last_seen_epoch_s = Some(self.last_seen_epoch_s.map_or(last_seen, |old| old.max(last_seen)));
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }
}

#[cfg(test)]
pub(super) fn aggregate_conditions(
    inputs: ConditionInputs<'_>,
    tracker: &ConditionSinceTracker,
    now_epoch_s: i64,
) -> Vec<EngineCondition> {
    aggregate_conditions_with_github_pause(inputs, None, tracker, now_epoch_s)
}

pub(super) fn aggregate_conditions_with_github_pause(
    inputs: ConditionInputs<'_>,
    github_paused_since_epoch_s: Option<i64>,
    tracker: &ConditionSinceTracker,
    now_epoch_s: i64,
) -> Vec<EngineCondition> {
    let mut conditions = Vec::new();
    if let Some(paused_since) = github_paused_since_epoch_s {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::GithubTrafficPaused)
                .scope(ConditionScope::Queue("github".to_owned()))
                .since_epoch_s(paused_since)
                .last_seen_epoch_s(now_epoch_s.max(paused_since))
                .evidence(
                    "Feature flag `github_api_traffic` is disabled; all engine-originated GitHub API and gh CLI \
                     calls fail fast without network traffic.",
                )
                .recommended_handling(
                    "Do not retry GitHub-dependent engine actions or escalate paused PR checks/merges while GitHub \
                     traffic is paused. Pending merges, polling, and captures resume automatically when \
                     `bossctl github resume` (or `github_api_traffic = true`) re-enables traffic.",
                )
                .build(),
        );
    }
    for (driver, reason) in inputs.cli_refusals {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::DriverCliAdmissionRefused)
                .scope(ConditionScope::Driver(driver.clone()))
                .since_epoch_s(now_epoch_s)
                .last_seen_epoch_s(now_epoch_s)
                .evidence(reason.clone())
                .recommended_handling(format!(
                    "Repair the reported precondition: {reason}. Admission is rechecked automatically."
                ))
                .build(),
        );
    }

    let mut exhausted_drivers = BTreeSet::new();
    let mut credential_failures: BTreeMap<String, CredentialFailureAccumulator> = BTreeMap::new();

    // 1. Active driver quota exhaustion holds vs auth-refusal holds.
    if let Some(availability) = inputs.availability {
        let routing_note = if availability.all_unavailable {
            "No allocated driver remains available; new work waits for availability to recover.".to_owned()
        } else {
            format!(
                "Allocated work routes to {}.",
                format_effective_split(availability.effective.as_ref())
            )
        };
        for block in &availability.blocked {
            let stored = inputs.exhaustion_entries.get(&block.driver);
            let since = stored.and_then(|entry| entry.first_seen_epoch_s).unwrap_or(now_epoch_s);
            let last_seen = stored
                .and_then(|entry| entry.last_seen_epoch_s)
                .unwrap_or(now_epoch_s)
                .max(since);
            if boss_engine_driver::provider_limit::is_auth_refusal_text(&block.provider_message) {
                credential_failures.entry(block.driver.clone()).or_default().push(
                    since,
                    last_seen,
                    format!("driver refusal: {}", block.provider_message.trim()),
                );
                continue;
            }
            exhausted_drivers.insert(block.driver.clone());
            let reset_note = if block.probing {
                format!(
                    "re-probe held {}",
                    boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s)
                )
            } else if block.reset_reported {
                format!(
                    "resets {}",
                    boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s)
                )
            } else {
                format!(
                    "re-checked {}",
                    boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s)
                )
            };
            let handling = if availability.all_unavailable {
                "No allocated driver is available. Let queued work wait for the next reset or \
                 re-probe; do not force-retry quota-failed runs, do not override driver pins to bypass \
                 holds, and do not escalate routine quota waits unless the human asked why work is waiting."
            } else {
                "Dispatch already routes allocated work around this driver until its quota resets or \
                 re-probes. Do not pin new work to this driver, do not retry quota-held items by hand, \
                 and do not escalate routine quota waits unless an item is explicitly pinned here and urgent."
            };
            let credit_evidence = inputs
                .quota_snapshot
                .entries
                .iter()
                .find(|entry| entry.driver == block.driver)
                .and_then(|entry| match &entry.outcome {
                    DriverQuotaOutcome::Reading(reading) => reading.credits,
                    _ => None,
                })
                .filter(|_| block.driver == "claude")
                .map(|credits| format!(" {}.", credits.claude_evidence()))
                .unwrap_or_default();
            conditions.push(
                EngineCondition::builder()
                    .kind(ConditionKind::DriverQuotaExhausted)
                    .scope(ConditionScope::Driver(block.driver.clone()))
                    .since_epoch_s(since)
                    .last_seen_epoch_s(last_seen)
                    .evidence(format!(
                        "{} ({reset_note}). {routing_note}{credit_evidence}",
                        block.provider_message.trim()
                    ))
                    .recommended_handling(handling)
                    .build(),
            );
        }
    }

    if let Some(availability) = inputs.availability
        && let Some(cap) = &availability.kiro_concurrency
    {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::KiroConcurrencyLimited)
                .scope(ConditionScope::Driver(DRIVER_SLUG_KIRO.to_owned()))
                .since_epoch_s(cap.last_signal_epoch_s)
                .last_seen_epoch_s(cap.last_signal_epoch_s.max(now_epoch_s))
                .evidence(format!(
                    "Kiro concurrency limited to {} (occupancy {}). Last signal {}: {}. Next increase {}.",
                    cap.limit,
                    cap.occupancy,
                    boss_engine_utils::iso8601::format_epoch_iso8601(cap.last_signal_epoch_s),
                    cap.last_signal,
                    boss_engine_utils::epoch_time::due_phrase(cap.next_increase_epoch_s, now_epoch_s),
                ))
                .recommended_handling(
                    "Dispatch overflows new allocated work onto other eligible drivers until the cap \
                     steps up. Do not cancel running Kiro workers, do not lower Kiro's traffic share, \
                     and do not pin work off Kiro by hand.",
                )
                .build(),
        );
    }

    if let Some(availability) = inputs.availability
        && let Some(budget) = &availability.bedrock_budget
    {
        match budget.state {
            boss_protocol::BedrockBudgetState::Ok => {}
            boss_protocol::BedrockBudgetState::NearLimit => {
                conditions.push(
                    EngineCondition::builder()
                        .kind(ConditionKind::BedrockBudgetNearLimit)
                        .scope(ConditionScope::Driver(boss_protocol::DRIVER_SLUG_BEDROCK.to_owned()))
                        .since_epoch_s(now_epoch_s)
                        .last_seen_epoch_s(now_epoch_s)
                        .evidence(
                            budget
                                .reason
                                .clone()
                                .unwrap_or_else(|| budget.summary()),
                        )
                        .recommended_handling(
                            "Bedrock is nearing its monthly dollar limit (estimate at list price, not the AWS bill). \
                             Raise the limit in Settings → Engine → Driver Traffic or `bossctl dispatch bedrock-budget --set <USD>` \
                             if you want more Bedrock runs this month; in-flight runs finish and can overshoot the limit.",
                        )
                        .build(),
                );
            }
            boss_protocol::BedrockBudgetState::LimitReached | boss_protocol::BedrockBudgetState::Unavailable => {
                let handling = if budget.state == boss_protocol::BedrockBudgetState::LimitReached {
                    "New Bedrock launches are stopped across split, redistribution, trial, pins, retries, and resumes. \
                     Eligible unpinned work routes to other drivers and pinned work waits until the 1st of next month \
                     (host local time) or until the limit is raised via Settings → Engine → Driver Traffic or \
                     `bossctl dispatch bedrock-budget --set <USD>`."
                } else {
                    "New Bedrock launches fail closed because monthly spend cannot be established. Inspect the reason \
                     (usage capture setting, unpriced model, unreadable data, or launched run missing token usage) and \
                     fix it before Bedrock can resume."
                };
                conditions.push(
                    EngineCondition::builder()
                        .kind(ConditionKind::BedrockBudgetHeld)
                        .scope(ConditionScope::Driver(boss_protocol::DRIVER_SLUG_BEDROCK.to_owned()))
                        .since_epoch_s(now_epoch_s)
                        .last_seen_epoch_s(now_epoch_s)
                        .evidence(budget.reason.clone().unwrap_or_else(|| budget.summary()))
                        .recommended_handling(handling)
                        .build(),
                );
            }
        }
    }

    if let Some(availability) = inputs.availability
        && let Some(budget) = &availability.openrouter_budget
    {
        match budget.state {
            boss_protocol::OpenRouterBudgetState::Ok => {}
            boss_protocol::OpenRouterBudgetState::NearLimit => {
                conditions.push(
                    EngineCondition::builder()
                        .kind(ConditionKind::OpenRouterBudgetNearLimit)
                        .scope(ConditionScope::Driver(boss_protocol::DRIVER_SLUG_OPENROUTER.to_owned()))
                        .since_epoch_s(now_epoch_s)
                        .last_seen_epoch_s(now_epoch_s)
                        .evidence(budget.reason.clone().unwrap_or_else(|| budget.summary()))
                        .recommended_handling(
                            "OpenRouter is nearing its weekly dollar limit. Raise the limit with \
                             `bossctl dispatch openrouter-budget --set <USD>` if you want more \
                             OpenRouter runs this week; in-flight runs finish and can overshoot \
                             the limit. The figure is OpenRouter-reported usage and excludes its \
                             5.5% card-purchase fee.",
                        )
                        .build(),
                );
            }
            boss_protocol::OpenRouterBudgetState::LimitReached | boss_protocol::OpenRouterBudgetState::Unavailable => {
                let handling = if budget.state == boss_protocol::OpenRouterBudgetState::LimitReached {
                    "New OpenRouter launches are stopped across pins, retries and resumes. \
                     Pinned work waits until Monday 00:00 (host local time) or until the limit \
                     is raised with `bossctl dispatch openrouter-budget --set <USD>`. \
                     In-flight runs finish and can overshoot the limit."
                } else {
                    "New OpenRouter launches fail closed because weekly spend cannot be \
                     established. Inspect the reason (an unreadable \
                     `openrouter_weekly_budget_usd` setting or a database error) and fix it \
                     before OpenRouter can resume."
                };
                conditions.push(
                    EngineCondition::builder()
                        .kind(ConditionKind::OpenRouterBudgetHeld)
                        .scope(ConditionScope::Driver(boss_protocol::DRIVER_SLUG_OPENROUTER.to_owned()))
                        .since_epoch_s(now_epoch_s)
                        .last_seen_epoch_s(now_epoch_s)
                        .evidence(budget.reason.clone().unwrap_or_else(|| budget.summary()))
                        .recommended_handling(handling)
                        .build(),
                );
            }
        }
    }

    // 2. Provider quota snapshot: credential failures (`NotAuthenticated`) and near-limit windows.
    let mut near_limit_by_driver: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for entry in &inputs.quota_snapshot.entries {
        if inputs.quota_snapshot.pending_drivers.contains(&entry.driver) || entry.observed_at_epoch_s > now_epoch_s {
            continue;
        }
        let observation_fresh =
            now_epoch_s.saturating_sub(entry.observed_at_epoch_s) <= boss_work_db::DRIVER_REPROBE_SECS;
        if let DriverQuotaOutcome::Unavailable { kind, reason } = &entry.outcome {
            conditions.push(
                EngineCondition::builder()
                    .kind(ConditionKind::DriverQuotaProbeFailure)
                    .scope(ConditionScope::Driver(entry.driver.clone()))
                    .since_epoch_s(entry.observed_at_epoch_s)
                    .last_seen_epoch_s(entry.observed_at_epoch_s)
                    .evidence(format!("Quota probe failed ({}): {}", kind.as_str(), reason.trim()))
                    .recommended_handling("Quota could not be checked. Inspect the probe failure; a failed check does not extend a recorded quota reset or prevent routing after that reset.")
                    .build(),
            );
        }
        match &entry.outcome {
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::NotAuthenticated,
                reason,
            } if observation_fresh => {
                credential_failures.entry(entry.driver.clone()).or_default().push(
                    entry.observed_at_epoch_s,
                    entry.observed_at_epoch_s,
                    format!(
                        "quota check unauthenticated (client-triggered observation {}s ago): {}",
                        now_epoch_s.saturating_sub(entry.observed_at_epoch_s),
                        reason.trim()
                    ),
                );
            }
            DriverQuotaOutcome::Reading(reading) => {
                let (credit_aware, freshness) = match entry.driver.as_str() {
                    "claude" => (inputs.claude_credit_aware, boss_work_db::CLAUDE_CREDIT_FRESH_SECS),
                    "codex" => (inputs.codex_credit_aware, boss_work_db::CLAUDE_CREDIT_FRESH_SECS),
                    _ => (inputs.agy_credit_aware, boss_work_db::AGY_CREDIT_FRESHNESS_SECS),
                };
                if credits::collect(
                    &mut conditions,
                    entry,
                    reading,
                    credit_aware,
                    now_epoch_s.saturating_sub(entry.observed_at_epoch_s) <= freshness,
                    exhausted_drivers.contains(&entry.driver),
                ) {
                    continue;
                }
                if reading.display_only_reason.is_some() {
                    continue;
                }
                collect_near_limit_window(
                    &mut near_limit_by_driver,
                    &exhausted_drivers,
                    NearLimitSample {
                        driver: &entry.driver,
                        observed_at_epoch_s: entry.observed_at_epoch_s,
                        now_epoch_s,
                        source: &reading.source,
                        fallback: reading
                            .windows
                            .is_empty()
                            .then_some((reading.used_percent, reading.resets_at_epoch_s)),
                    },
                    reading.windows.iter().filter(|w| w.applies_to_dispatch),
                );
            }
            _ => {}
        }
    }
    for (driver, (observed_at, evidence)) in near_limit_by_driver {
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::DriverQuotaNearLimit)
                .scope(ConditionScope::Driver(driver))
                .since_epoch_s(observed_at)
                .last_seen_epoch_s(observed_at)
                .evidence(evidence)
                .recommended_handling(
                    "Prefer lightweight or essential work on this driver until its quota window resets; \
                     avoid pinning large discretionary batches to it, and do not escalate unless quota \
                     exhaustion blocks required work.",
                )
                .build(),
        );
    }

    // 3. Pre-start spawn-failure streaks (partitioning auth failures from non-auth spawn streaks).
    conditions.extend(failures::post_start_conditions(inputs.spawn_streaks, now_epoch_s));
    conditions.extend(failures::kiro_rate_condition(inputs.exhaustion_entries, now_epoch_s));
    let mut spawn_by_driver: BTreeMap<String, Vec<&SpawnFailureStreak>> = BTreeMap::new();
    for streak in inputs.spawn_streaks {
        if streak.phase == boss_protocol::FailureStreakPhase::PostStart {
            continue;
        }
        if boss_engine_driver::provider_limit::is_auth_refusal_text(&streak.latest_error) {
            credential_failures.entry(streak.driver.clone()).or_default().push(
                streak.first_failure_epoch_s,
                streak.latest_failure_epoch_s,
                format!(
                    "{} worker streak ({} consecutive failures, latest {}): {}",
                    streak.worker_kind,
                    streak.consecutive_failures,
                    streak.latest_execution_id,
                    single_line_excerpt(&streak.latest_error, 200),
                ),
            );
        } else {
            spawn_by_driver.entry(streak.driver.clone()).or_default().push(streak);
        }
    }

    for (driver, acc) in credential_failures {
        let since = acc.since_epoch_s.unwrap_or(now_epoch_s);
        let last_seen = acc.last_seen_epoch_s.unwrap_or(since).max(since);
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::DriverCredentialFailure)
                .scope(ConditionScope::Driver(driver))
                .since_epoch_s(since)
                .last_seen_epoch_s(last_seen)
                .evidence(acc.reasons.join("; "))
                .recommended_handling(
                    "Driver credentials are invalid, expired, or signed out. Do not retry work pinned to \
                     this driver in a loop; let unpinned work route to healthy drivers, and escalate once \
                     to the human to re-authenticate the driver CLI if pinned work is blocked.",
                )
                .build(),
        );
    }

    for (driver, streaks) in spawn_by_driver {
        let since = streaks
            .iter()
            .map(|s| s.first_failure_epoch_s)
            .min()
            .unwrap_or(now_epoch_s);
        let last_seen = streaks
            .iter()
            .map(|s| s.latest_failure_epoch_s)
            .max()
            .unwrap_or(since)
            .max(since);
        let details: Vec<String> = streaks
            .iter()
            .map(|s| {
                format!(
                    "{}: {} consecutive pre-start failures (latest {}): {}",
                    s.worker_kind,
                    s.consecutive_failures,
                    s.latest_execution_id,
                    single_line_excerpt(&s.latest_error, 200),
                )
            })
            .collect();
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::DriverSpawnFailureStreak)
                .scope(ConditionScope::Driver(driver))
                .since_epoch_s(since)
                .last_seen_epoch_s(last_seen)
                .evidence(details.join("; "))
                .recommended_handling(
                    "Workers on this driver are failing before their first turn. Do not repeatedly restart \
                     or re-dispatch items onto the failing spawn path; hold affected items until a spawn \
                     succeeds, and escalate once if host or CLI repair is needed.",
                )
                .build(),
        );
    }

    // 4. Infrastructure-classified CI failures across open PRs.
    let mut ci_by_scope: BTreeMap<ConditionScope, Vec<&CiFailureClassification>> = BTreeMap::new();
    for row in inputs.active_ci_infra {
        let scope = ci_scope_for_row(row);
        ci_by_scope.entry(scope).or_default().push(row);
    }
    for (scope, rows) in ci_by_scope {
        let mut since = i64::MAX;
        let mut last_seen = i64::MIN;
        let mut signals = Vec::new();
        let mut prs = Vec::new();
        let mut checks = Vec::new();
        let mut same_host_count = 0usize;
        for row in &rows {
            let ts = row.created_at.parse::<i64>().unwrap_or(now_epoch_s);
            since = since.min(ts);
            last_seen = last_seen.max(ts);
            let sig = match (row.signal_label.as_deref(), row.matched_signature.as_deref()) {
                (Some(label), Some(code)) if !label.is_empty() && !code.is_empty() => format!("{label} ({code})"),
                (Some(label), _) if !label.is_empty() => label.to_owned(),
                (_, Some(code)) if !code.is_empty() => code.to_owned(),
                _ => "infrastructure failure".to_owned(),
            };
            if !signals.contains(&sig) {
                signals.push(sig);
            }
            let pr_ref =
                boss_github::pr_url::compact_pr_label(&row.pr_url).unwrap_or_else(|| row.pr_url.trim().to_owned());
            if !prs.contains(&pr_ref) {
                prs.push(pr_ref);
            }
            if !checks.contains(&row.check_name) {
                checks.push(row.check_name.clone());
            }
            if row.same_host_retry {
                same_host_count += 1;
            }
        }
        if since == i64::MAX {
            since = now_epoch_s;
        }
        if last_seen == i64::MIN {
            last_seen = since;
        }
        let pr_list = if prs.len() <= 4 {
            prs.join(", ")
        } else {
            format!("{}, +{} more", prs[..4].join(", "), prs.len() - 4)
        };
        let excerpt_suffix = rows
            .first()
            .and_then(|r| r.log_excerpt.as_deref())
            .map(|excerpt| single_line_excerpt(excerpt, 180))
            .filter(|s| !s.is_empty())
            .map(|s| format!("; latest log: {s}"))
            .unwrap_or_default();
        let same_host_suffix = if same_host_count > 0 {
            format!("; {same_host_count} same-host retry failure(s)")
        } else {
            String::new()
        };
        let decisions = rows
            .iter()
            .map(|row| format!("{}: {}", row.job_id, row.decision))
            .collect::<Vec<_>>()
            .join(", ");
        let retry_exhausted = rows
            .iter()
            .any(|row| matches!(row.decision.as_str(), "fallback_retry_failed" | "fallback_retry_limit"));
        let evidence = format!(
            "{} across {} open PR(s) ({pr_list}) on check(s) {}; decisions: {decisions}{same_host_suffix}{excerpt_suffix}",
            signals.join(", "),
            prs.len(),
            checks.join(", "),
        );
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::CiInfrastructureFailure)
                .scope(scope)
                .since_epoch_s(since)
                .last_seen_epoch_s(last_seen.max(since))
                .evidence(evidence)
                .recommended_handling(if retry_exhausted {
                    "The automatic infrastructure retry failed or its limit is exhausted; no further automatic retry is promised. Inspect the latest job result and allow the engine CI-fix fallback to proceed where appropriate. A manual retry is allowed; escalate for host repair when needed."
                } else {
                    "CI failure was classified as infrastructure rather than a code defect. Retry or wait \
                     for the Buildkite job retry — do not fix code, do not dispatch a CI-fix revision for \
                     this check, and do not escalate a retry request to the human unless retries fail \
                     across hosts and host-level repair is required."
                })
                .build(),
        );
    }

    // 5. Fleet-wide CI stall (required checks pending on >= 3 open PRs with no movement).
    if let Some(stall) = inputs.ci_stall {
        conditions.push(ci_stalled_condition(stall));
    }

    // 6. Sustained Bedrock HTTP 429 retries. The throttle sweep feeds storm
    // transitions into Bedrock's adaptive concurrency cap (stepping down toward
    // 1) while unpinned launches overflow onto remaining eligible drivers.
    if let Some(snapshot) = inputs.bedrock_throttle
        && let Some(storm) = &snapshot.storm
    {
        let request_id = snapshot
            .latest_request_id
            .as_deref()
            .map_or_else(String::new, |id| format!("; latest x-amzn-requestid {id}"));
        let evidence = format!(
            "{}; rolling 120s window: {} of {} attempts were 429 ({:.0}%), longest streak {}{request_id}; \
             {} Bedrock run(s) live",
            storm.reason.describe(),
            snapshot.throttled_in_window,
            snapshot.attempts_in_window,
            snapshot.throttled_share() * 100.0,
            snapshot.max_streak_in_window.max(storm.peak_streak),
            snapshot.occupancy,
        );
        conditions.push(
            EngineCondition::builder()
                .kind(ConditionKind::DriverThrottlingStorm)
                .scope(ConditionScope::Driver(DRIVER_SLUG_BEDROCK.to_owned()))
                .since_epoch_s(storm.since_epoch_s)
                .last_seen_epoch_s(storm.last_breach_epoch_s.max(storm.since_epoch_s))
                .evidence(evidence)
                .recommended_handling(
                    "Bedrock is throttling requests (HTTP 429) and the workers are retrying with backoff. \
                     Boss steps Bedrock's adaptive concurrency cap down toward 1 on storms and overflows \
                     unpinned work onto remaining eligible drivers. Let retries run and do not cancel or \
                     restart Bedrock workers. The condition clears automatically after five quiet minutes.",
                )
                .build(),
        );
    }

    conditions.sort_by(|a, b| {
        condition_priority(a.kind)
            .cmp(&condition_priority(b.kind))
            .then_with(|| a.scope.cmp(&b.scope))
    });
    tracker.resolve_and_prune(&mut conditions);
    conditions
}

fn condition_priority(kind: ConditionKind) -> u8 {
    match kind {
        ConditionKind::GithubTrafficPaused
        | ConditionKind::CiInfrastructureFailure
        | ConditionKind::CiStalled
        | ConditionKind::InfrastructureUnreachable
        | ConditionKind::MergeDetectionStalled => 0,
        ConditionKind::DriverCredentialFailure | ConditionKind::DriverCliAdmissionRefused => 1,
        ConditionKind::DriverSpawnFailureStreak | ConditionKind::DriverRunFailureStreak => 2,
        ConditionKind::HostDiskHeadroom => 3,
        ConditionKind::DriverQuotaExhausted
        | ConditionKind::KiroConcurrencyLimited
        | ConditionKind::BedrockBudgetHeld
        | ConditionKind::OpenRouterBudgetHeld
        | ConditionKind::DriverRateLimited
        | ConditionKind::DriverThrottlingStorm => 4,
        ConditionKind::DriverQuotaNearLimit
        | ConditionKind::DriverCreditState
        | ConditionKind::BedrockBudgetNearLimit
        | ConditionKind::OpenRouterBudgetNearLimit => 5,
        ConditionKind::DriverQuotaProbeFailure => 2,
    }
}

struct NearLimitSample<'a> {
    driver: &'a str,
    observed_at_epoch_s: i64,
    now_epoch_s: i64,
    source: &'a str,
    fallback: Option<(f64, Option<i64>)>,
}

fn collect_near_limit_window<'a>(
    out: &mut BTreeMap<String, (i64, String)>,
    exhausted_drivers: &BTreeSet<String>,
    sample: NearLimitSample<'_>,
    windows: impl Iterator<Item = &'a DriverQuotaLimit>,
) {
    if exhausted_drivers.contains(sample.driver) {
        return;
    }
    let observation_fresh =
        sample.now_epoch_s.saturating_sub(sample.observed_at_epoch_s) <= boss_work_db::DRIVER_REPROBE_SECS;
    let mut best: Option<(f64, String, Option<i64>)> = None;
    for window in windows {
        if !window.used_percent.is_finite()
            || window.used_percent < QUOTA_NEAR_LIMIT_USED_PERCENT
            || window.used_percent >= 100.0
        {
            continue;
        }
        let still_active = match window.resets_at_epoch_s {
            Some(reset) => reset > sample.now_epoch_s,
            None => observation_fresh,
        };
        if !still_active {
            continue;
        }
        let label = window
            .model_group
            .as_ref()
            .map_or_else(|| window.label.clone(), |group| format!("{group}: {}", window.label));
        if best.as_ref().is_none_or(|(prev, _, _)| window.used_percent > *prev) {
            best = Some((window.used_percent, label, window.resets_at_epoch_s));
        }
    }
    if best.is_none()
        && let Some((used, resets_at)) = sample.fallback
        && used.is_finite()
        && (QUOTA_NEAR_LIMIT_USED_PERCENT..100.0).contains(&used)
        && resets_at.map_or(observation_fresh, |reset| reset > sample.now_epoch_s)
    {
        best = Some((used, "current window".to_owned(), resets_at));
    }
    if let Some((used, label, resets_at)) = best {
        let reset_note = match resets_at {
            Some(reset) => format!(
                "resets {}",
                boss_engine_utils::epoch_time::due_phrase(reset, sample.now_epoch_s)
            ),
            None => "reset time not reported".to_owned(),
        };
        let evidence = format!(
            "{label} quota near limit ({used:.1}% used, {reset_note}; client-triggered observation {}s ago; source: {})",
            sample.now_epoch_s.saturating_sub(sample.observed_at_epoch_s),
            sample.source
        );
        out.insert(sample.driver.to_owned(), (sample.observed_at_epoch_s, evidence));
    }
}

fn ci_scope_for_row(row: &CiFailureClassification) -> ConditionScope {
    if let Some(host) = row.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
        return ConditionScope::Host(host.to_owned());
    }
    if let Some(repo) = boss_github::pr_url::repo_from_pr_url_lenient(&row.pr_url) {
        return ConditionScope::Repo(repo.to_owned());
    }
    ConditionScope::Queue("ci".to_owned())
}

fn single_line_excerpt(raw: &str, max_chars: usize) -> String {
    let joined = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    if joined.chars().count() <= max_chars {
        joined
    } else {
        let mut clipped: String = joined.chars().take(max_chars).collect();
        clipped.push('…');
        clipped
    }
}

fn format_effective_split(split: Option<&DriverTrafficSplit>) -> String {
    let Some(split) = split else {
        return "no remaining drivers".to_owned();
    };
    let parts: Vec<String> = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .into_iter()
        .filter_map(|driver| {
            let share = split.share_for(driver)?;
            (share > 0).then(|| format!("{driver} ({share}%)"))
        })
        .collect();
    if parts.is_empty() {
        "no remaining drivers".to_owned()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
#[path = "conditions_tests.rs"]
mod tests;

#[path = "conditions_failures.rs"]
mod failures;

#[cfg(test)]
#[path = "conditions_throttle_tests.rs"]
mod throttle_tests;

/// Observe drivers concurrently, without letting a late blocking probe mutate state.
/// The caller owns the startup dispatch hold; the frontend never awaits this work.
pub(super) async fn observe_cli_admission(state: &super::ServerState) {
    let flag = boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG;
    if !state.feature_flags.is_enabled(flag) {
        return;
    }
    let relevant = match state.work_db.relevant_cli_admission_drivers() {
        Ok(drivers) => drivers,
        Err(error) => {
            tracing::warn!(?error, "CLI admission relevance query failed");
            return;
        }
    };
    let registry = boss_engine_driver::DriverRegistry::shared();
    let probes: Vec<_> = registry
        .slugs()
        .filter(|driver| relevant.contains(*driver))
        .map(|driver| {
            let probe = tokio::task::spawn_blocking(move || registry.require(driver)?.check_cli_admission());
            (driver, probe)
        })
        .collect();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    for (driver, probe) in probes {
        match tokio::time::timeout_at(deadline, probe).await {
            Ok(Ok(observation)) => {
                if !state.feature_flags.is_enabled(flag) {
                    return;
                }
                if let Err(error) = state.work_db.record_cli_admission_observation(driver, observation) {
                    tracing::warn!(driver, ?error, "CLI admission observation could not be stored");
                }
            }
            Ok(Err(error)) => tracing::warn!(driver, ?error, "CLI admission probe task failed"),
            Err(error) => tracing::warn!(
                driver,
                ?error,
                "CLI admission probe timed out; retaining previous state"
            ),
        }
    }
}

#[path = "conditions_credits.rs"]
mod credits;
