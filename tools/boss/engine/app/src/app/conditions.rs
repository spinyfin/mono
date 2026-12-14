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
//! - `kiro_concurrency_limited` — Kiro's adaptive credit-rate cap is active
//!   (`DriverAvailability::kiro_concurrency`). Kiro stays eligible; new allocated
//!   work overflows onto other drivers.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_feature_flags::CURRENT_CONDITIONS_FEED_FLAG;
use boss_protocol::{
    CiFailureClassification, CiOperationalNotice, ConditionKind, ConditionScope, DRIVER_SLUG_KIRO,
    DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaSnapshot, DriverTrafficSplit,
    EngineCondition, EngineHealthIssue, SpawnFailureStreak,
};
use boss_work_db::{DriverAvailability, DriverExhaustion};

/// Human-attention design §13 ("Urgent escalation to the interactive
/// coordinator"), "CI not moving" row: escalation is allowed once at least
/// three PRs have required checks pending/blocked after automatic retries with
/// no state change for 45 minutes. Retry exhaustion is an independent
/// immediate owner-notice trigger (automatic remedies are exhausted).
const SUSTAINED_MULTI_PR_MIN_PRS: usize = 3;
const SUSTAINED_MULTI_PR_AFTER_SECS: i64 = 45 * 60;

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

impl ConditionSinceTracker {
    pub(super) fn clear(&self) {
        self.first_seen
            .lock()
            .expect("condition since tracker poisoned")
            .clear();
    }

    fn resolve_and_prune(&self, conditions: &mut [EngineCondition]) {
        let mut map = self.first_seen.lock().expect("condition since tracker poisoned");
        let mut active_keys = HashMap::with_capacity(conditions.len());
        for cond in conditions.iter_mut() {
            let key = (cond.kind, cond.scope.clone());
            let since = match map.get(&key).copied() {
                Some(prior) => prior.min(cond.since_epoch_s),
                None => cond.since_epoch_s,
            };
            cond.since_epoch_s = since;
            cond.last_seen_epoch_s = cond.last_seen_epoch_s.max(since);
            active_keys.insert(key, since);
        }
        *map = active_keys;
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ConditionInputs<'a> {
    pub cli_refusals: &'a BTreeMap<String, String>,
    pub availability: Option<&'a DriverAvailability>,
    pub exhaustion_entries: &'a BTreeMap<String, DriverExhaustion>,
    pub quota_snapshot: &'a DriverQuotaSnapshot,
    pub spawn_streaks: &'a [SpawnFailureStreak],
    pub active_ci_infra: &'a [CiFailureClassification],
}

pub(super) fn conditions_feed_enabled(server_state: &ServerState) -> bool {
    server_state.feature_flags.is_enabled(CURRENT_CONDITIONS_FEED_FLAG)
}

pub(super) fn build_current_conditions(server_state: &ServerState) -> Vec<EngineCondition> {
    if !conditions_feed_enabled(server_state) {
        server_state.condition_since_tracker.clear();
        return Vec::new();
    }
    let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    let availability = match server_state.work_db.driver_availability() {
        Ok(avail) => Some(avail),
        Err(error) => {
            tracing::warn!(?error, "conditions: could not load driver availability");
            None
        }
    };
    let exhaustion_entries = server_state.work_db.list_driver_exhaustion().unwrap_or_default();
    let quota_snapshot = server_state.driver_quota.cached_snapshot();
    let spawn_streaks = server_state.execution_coordinator.pre_start_streaks().active_alerts();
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
    aggregate_conditions(
        ConditionInputs {
            cli_refusals: &cli_refusals,
            availability: availability.as_ref(),
            exhaustion_entries: &exhaustion_entries,
            quota_snapshot: &quota_snapshot,
            spawn_streaks: &spawn_streaks,
            active_ci_infra: &active_ci_infra,
        },
        &server_state.condition_since_tracker,
        now_epoch_s,
    )
}

/// Owner-facing health notices for the subset of conditions that meets the
/// human-attention interruption bar. Retry/wait conditions deliberately do
/// not appear here: they remain available in the condition feed and on the
/// affected cards, but they do not interrupt the owner.
pub(super) fn owner_notice_health_issues(conditions: &[EngineCondition], now_epoch_s: i64) -> Vec<EngineHealthIssue> {
    conditions
        .iter()
        .filter(|condition| condition.kind == ConditionKind::CiInfrastructureFailure && condition.owner_action_required)
        .map(|condition| {
            let since = boss_engine_utils::iso8601::format_paused_since_phrase(condition.since_epoch_s, now_epoch_s);
            let title = if since.is_empty() {
                condition.summary.clone()
            } else {
                format!("{} since {since}", condition.summary)
            };
            let mut body = condition.evidence.clone();
            if let Some(explanation) = condition.explanation.as_deref().filter(|text| !text.is_empty()) {
                body.push_str("\n\n");
                body.push_str(explanation);
            }
            body.push_str("\n\nRecommended: ");
            body.push_str(&condition.recommended_handling);
            EngineHealthIssue {
                kind: condition.kind.as_str().to_owned(),
                severity: "error".to_owned(),
                title,
                body,
            }
        })
        .collect()
}

pub(super) async fn handle_get_conditions(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetConditions = req else {
        unreachable!()
    };
    let enabled = conditions_feed_enabled(&server_state);
    let conditions = build_current_conditions(&server_state);
    send_response(
        &sink,
        &request_id,
        FrontendEvent::ConditionsResult { enabled, conditions },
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

pub(super) fn aggregate_conditions(
    inputs: ConditionInputs<'_>,
    tracker: &ConditionSinceTracker,
    now_epoch_s: i64,
) -> Vec<EngineCondition> {
    let mut conditions = Vec::new();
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
            conditions.push(
                EngineCondition::builder()
                    .kind(ConditionKind::DriverQuotaExhausted)
                    .scope(ConditionScope::Driver(block.driver.clone()))
                    .since_epoch_s(since)
                    .last_seen_epoch_s(last_seen)
                    .evidence(format!(
                        "{} ({reset_note}). {routing_note}",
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
    let mut spawn_by_driver: BTreeMap<String, Vec<&SpawnFailureStreak>> = BTreeMap::new();
    for streak in inputs.spawn_streaks {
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
        let condition_rows: Vec<CiFailureClassification> = rows.iter().map(|row| (*row).clone()).collect();
        let retry_exhausted = condition_rows
            .iter()
            .any(|row| matches!(row.decision.as_str(), "fallback_retry_failed" | "fallback_retry_limit"));
        let sustained_multi_pr = prs.len() >= SUSTAINED_MULTI_PR_MIN_PRS
            && now_epoch_s.saturating_sub(last_seen) >= SUSTAINED_MULTI_PR_AFTER_SECS;
        let (owner_action_required, handling_summary) =
            CiOperationalNotice::handling_for_condition(&condition_rows, sustained_multi_pr);
        let explanation = CiOperationalNotice::background_coordinator_explanation(&condition_rows);
        let summary = CiOperationalNotice::summary_for_condition(&scope.to_string(), &condition_rows, prs.len());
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
                .summary(summary)
                .handling_summary(handling_summary)
                .maybe_explanation(explanation)
                .owner_action_required(owner_action_required)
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
        ConditionKind::CiInfrastructureFailure => 0,
        ConditionKind::DriverCredentialFailure | ConditionKind::DriverCliAdmissionRefused => 1,
        ConditionKind::DriverSpawnFailureStreak => 2,
        ConditionKind::HostDiskHeadroom => 3,
        ConditionKind::DriverQuotaExhausted | ConditionKind::KiroConcurrencyLimited => 4,
        ConditionKind::DriverQuotaNearLimit => 5,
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
