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
//! - `driver_spawn_failure_streak` — non-auth consecutive pre-start spawn failure streaks
//!   (`PreStartStreakTracker::active_alerts`).
//! - `ci_infrastructure_failure` — infrastructure-classified CI failures (`verdict = 'infra'`)
//!   across currently open PRs (`WorkDb::list_active_ci_infra_classifications`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_feature_flags::CURRENT_CONDITIONS_FEED_FLAG;
use boss_protocol::{
    CiFailureClassification, ConditionKind, ConditionScope, DriverQuotaFailureKind, DriverQuotaLimit,
    DriverQuotaOutcome, DriverQuotaSnapshot, DriverTrafficSplit, EngineCondition, SpawnFailureStreak,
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

pub(super) struct ConditionInputs<'a> {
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
    let inputs = ConditionInputs {
        availability: availability.as_ref(),
        exhaustion_entries: &exhaustion_entries,
        quota_snapshot: &quota_snapshot,
        spawn_streaks: &spawn_streaks,
        active_ci_infra: &active_ci_infra,
    };
    aggregate_conditions(inputs, &server_state.condition_since_tracker, now_epoch_s)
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
    let mut exhausted_drivers = BTreeSet::new();
    let mut credential_failures: BTreeMap<String, CredentialFailureAccumulator> = BTreeMap::new();

    // 1. Active driver quota exhaustion holds vs auth-refusal holds.
    if let Some(availability) = inputs.availability {
        let routing_note = if availability.all_unavailable {
            "No allocated driver remains available; new work waits until a quota resets.".to_owned()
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
                "All allocated drivers are quota-exhausted. Let queued work wait for the next reset or \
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

    // 2. Provider quota snapshot: credential failures (`NotAuthenticated`) and near-limit windows.
    let mut near_limit_by_driver: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for entry in &inputs.quota_snapshot.entries {
        if inputs.quota_snapshot.pending_drivers.contains(&entry.driver) || entry.observed_at_epoch_s > now_epoch_s {
            continue;
        }
        let observation_fresh =
            now_epoch_s.saturating_sub(entry.observed_at_epoch_s) <= boss_work_db::DRIVER_REPROBE_SECS;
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
                if entry.driver == boss_protocol::DRIVER_SLUG_AGY {
                    collect_near_limit_window(
                        &mut near_limit_by_driver,
                        &exhausted_drivers,
                        NearLimitSample {
                            driver: boss_protocol::DRIVER_SLUG_AGY_3P,
                            observed_at_epoch_s: entry.observed_at_epoch_s,
                            now_epoch_s,
                            source: &reading.source,
                            fallback: None,
                        },
                        reading.windows.iter().filter(|w| w.id.starts_with("3p-")),
                    );
                }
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
        ConditionKind::DriverCredentialFailure => 1,
        ConditionKind::DriverSpawnFailureStreak => 2,
        ConditionKind::HostDiskHeadroom => 3,
        ConditionKind::DriverQuotaExhausted => 4,
        ConditionKind::DriverQuotaNearLimit => 5,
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
mod tests {
    use super::*;
    use boss_engine_runtime::pre_start_streak::StreakKey;
    use boss_protocol::{CreateChoreInput, DriverQuotaEntry, DriverQuotaReading, DriverQuotaWindow, ExecutionKind};
    use boss_work_db::CiFailureClassificationInsertInput;

    fn sample_window(id: &str, label: &str, used_percent: f64, resets_at_epoch_s: i64) -> DriverQuotaLimit {
        DriverQuotaLimit::builder()
            .id(id)
            .label(label)
            .applies_to_dispatch(true)
            .used_percent(used_percent)
            .window(DriverQuotaWindow::from_minutes(300))
            .resets_at_epoch_s(resets_at_epoch_s)
            .source("test-probe")
            .build()
    }

    #[tokio::test]
    async fn quota_exhausted_condition_appears_and_expires_when_quota_recovers() {
        let (state, _dir) = super::super::tests::test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let exhausted = DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: now - 60,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![sample_window("claude-5h", "Five-hour", 100.0, now + 1800)],
                    0,
                )),
            }],
            generated_at_epoch_s: Some(now - 60),
            ..Default::default()
        };
        super::super::engine_meta::apply_quota_availability(&state, &exhausted);

        let conditions = build_current_conditions(&state);
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0].kind, ConditionKind::DriverQuotaExhausted);
        assert_eq!(conditions[0].scope, ConditionScope::Driver("claude".into()));
        assert!(conditions[0].evidence.contains("Five-hour quota exhausted"));
        assert!(
            conditions[0]
                .recommended_handling
                .contains("All allocated drivers are quota-exhausted")
        );

        // With another driver allocated in the split, recommended handling notes rerouting.
        state
            .work_db
            .set_driver_traffic_split(DriverTrafficSplit::new(0, 50, 50, 0))
            .unwrap();
        let rerouted = build_current_conditions(&state);
        assert_eq!(rerouted.len(), 1);
        assert!(
            rerouted[0]
                .recommended_handling
                .contains("routes allocated work around")
        );

        let recovered = DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: now,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![sample_window("claude-5h", "Five-hour", 12.0, now + 18000)],
                    0,
                )),
            }],
            generated_at_epoch_s: Some(now),
            ..Default::default()
        };
        super::super::engine_meta::apply_quota_availability(&state, &recovered);
        assert!(build_current_conditions(&state).is_empty());
    }

    #[test]
    fn quota_near_limit_and_credential_conditions_retain_since_and_expire() {
        let tracker = ConditionSinceTracker::default();
        let empty_map = BTreeMap::new();
        let t0 = 1_796_590_000;

        let snap1 = DriverQuotaSnapshot {
            entries: vec![
                DriverQuotaEntry {
                    driver: "claude".into(),
                    observed_at_epoch_s: t0,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                        vec![sample_window("claude-weekly", "Weekly", 93.5, t0 + 3600)],
                        0,
                    )),
                },
                DriverQuotaEntry {
                    driver: "codex".into(),
                    observed_at_epoch_s: t0,
                    outcome: DriverQuotaOutcome::Unavailable {
                        kind: DriverQuotaFailureKind::NotAuthenticated,
                        reason: "auth.json missing or expired".into(),
                    },
                },
                DriverQuotaEntry {
                    driver: "agy-3p".into(),
                    observed_at_epoch_s: t0,
                    outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                        vec![sample_window("3p-5h", "5h", 91.0, t0 + 3600)],
                        0,
                    )),
                },
            ],
            generated_at_epoch_s: Some(t0),
            ..Default::default()
        };
        let first = aggregate_conditions(
            ConditionInputs {
                availability: None,
                exhaustion_entries: &empty_map,
                quota_snapshot: &snap1,
                spawn_streaks: &[],
                active_ci_infra: &[],
            },
            &tracker,
            t0 + 10,
        );
        assert_eq!(first.len(), 3);
        let cred = first
            .iter()
            .find(|c| c.kind == ConditionKind::DriverCredentialFailure)
            .expect("credential condition");
        assert_eq!(cred.scope, ConditionScope::Driver("codex".into()));
        assert_eq!(cred.since_epoch_s, t0);
        assert!(cred.evidence.contains("observation 10s ago"));
        let near = first
            .iter()
            .find(|c| {
                c.kind == ConditionKind::DriverQuotaNearLimit && c.scope == ConditionScope::Driver("claude".into())
            })
            .expect("claude near-limit condition");
        assert_eq!(near.since_epoch_s, t0);
        assert!(near.evidence.contains("93.5% used"));
        assert!(near.evidence.contains("observation 10s ago"));
        let agy_3p_near = first
            .iter()
            .find(|c| {
                c.kind == ConditionKind::DriverQuotaNearLimit && c.scope == ConditionScope::Driver("agy-3p".into())
            })
            .expect("fanned-out agy-3p near-limit condition");
        assert_eq!(agy_3p_near.since_epoch_s, t0);
        assert!(agy_3p_near.evidence.contains("91.0% used"));

        // Next refresh keeps `since_epoch_s` at t0 while advancing `last_seen_epoch_s`.
        let snap2 = DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: t0 + 300,
                outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                    vec![sample_window("claude-weekly", "Weekly", 96.0, t0 + 3600)],
                    0,
                )),
            }],
            generated_at_epoch_s: Some(t0 + 300),
            ..Default::default()
        };
        let second = aggregate_conditions(
            ConditionInputs {
                availability: None,
                exhaustion_entries: &empty_map,
                quota_snapshot: &snap2,
                spawn_streaks: &[],
                active_ci_infra: &[],
            },
            &tracker,
            t0 + 305,
        );
        assert_eq!(second.len(), 1, "cleared codex auth failure expired immediately");
        assert_eq!(second[0].kind, ConditionKind::DriverQuotaNearLimit);
        assert_eq!(second[0].since_epoch_s, t0);
        assert_eq!(second[0].last_seen_epoch_s, t0 + 300);

        // Once the window reset instant passes, the near-limit condition expires.
        let after_reset = aggregate_conditions(
            ConditionInputs {
                availability: None,
                exhaustion_entries: &empty_map,
                quota_snapshot: &snap2,
                spawn_streaks: &[],
                active_ci_infra: &[],
            },
            &tracker,
            t0 + 3601,
        );
        assert!(after_reset.is_empty());
    }

    #[tokio::test]
    async fn spawn_failure_streak_and_auth_streak_appear_and_expire_on_success() {
        let (state, _dir) = super::super::tests::test_server_state();
        let tracker = state.execution_coordinator.pre_start_streaks();
        let codex_guide = StreakKey::for_execution(Some("codex"), &ExecutionKind::PrReviewGuide);
        let grok_impl = StreakKey::for_execution(Some("grok"), &ExecutionKind::TaskImplementation);

        tracker.record_failure(codex_guide.clone(), "exec_1", "hook-trust gate refused spawn", 100);
        assert!(
            build_current_conditions(&state).is_empty(),
            "single failure below threshold"
        );

        tracker.record_failure(codex_guide.clone(), "exec_2", "hook-trust gate refused spawn", 160);
        tracker.record_failure(grok_impl.clone(), "exec_3", "401 Unauthorized: invalid api key", 170);
        tracker.record_failure(grok_impl.clone(), "exec_4", "401 Unauthorized: invalid api key", 190);

        let conditions = build_current_conditions(&state);
        assert_eq!(conditions.len(), 2);
        let auth = conditions
            .iter()
            .find(|c| c.kind == ConditionKind::DriverCredentialFailure)
            .expect("auth-classified streak");
        assert_eq!(auth.scope, ConditionScope::Driver("grok".into()));
        assert_eq!(auth.since_epoch_s, 170);
        assert_eq!(auth.last_seen_epoch_s, 190);

        let spawn = conditions
            .iter()
            .find(|c| c.kind == ConditionKind::DriverSpawnFailureStreak)
            .expect("non-auth spawn streak");
        assert_eq!(spawn.scope, ConditionScope::Driver("codex".into()));
        assert_eq!(spawn.since_epoch_s, 100);
        assert_eq!(spawn.last_seen_epoch_s, 160);

        tracker.record_success(&codex_guide);
        tracker.record_success(&grok_impl);
        assert!(build_current_conditions(&state).is_empty());
    }

    #[tokio::test]
    async fn ci_infra_condition_aggregates_by_host_and_honours_kill_switch_flag() {
        let (state, _dir) = super::super::tests::test_server_state();
        let product = boss_engine_runtime::test_support::create_test_product_with_repo(
            &state.work_db,
            "mono",
            Some("git@github.com:spinyfin/mono.git"),
        );
        let chore_a = state
            .work_db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("First PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let chore_b = state
            .work_db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Second PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        for (id, pr_num) in [(&chore_a.id, 4310), (&chore_b.id, 4312)] {
            state
                .work_db
                .update_work_item(
                    id,
                    boss_protocol::WorkItemPatch {
                        status: Some("in_review".into()),
                        pr_url: Some(format!("https://github.com/spinyfin/mono/pull/{pr_num}")),
                        ..Default::default()
                    },
                )
                .unwrap();
            state
                .work_db
                .record_ci_failure_classification(
                    CiFailureClassificationInsertInput::builder()
                        .product_id(&product.id)
                        .work_item_id(id)
                        .pr_url(format!("https://github.com/spinyfin/mono/pull/{pr_num}"))
                        .head_sha("sha_live")
                        .check_name("buildkite/mono/bazel-build-test")
                        .job_id(format!("job_{pr_num}"))
                        .host("rascal")
                        .verdict("infra")
                        .decision("retried")
                        .matched_signature("disk_full")
                        .signal_label("disk full")
                        .log_excerpt("No space left on device")
                        .build(),
                )
                .unwrap();
        }

        let report = build_engine_health_report(&state);
        assert_eq!(
            report.conditions.len(),
            1,
            "both PRs on rascal aggregate into one host condition"
        );
        let cond = &report.conditions[0];
        assert_eq!(cond.kind, ConditionKind::CiInfrastructureFailure);
        assert_eq!(cond.scope, ConditionScope::Host("rascal".into()));
        assert!(cond.evidence.contains("2 open PR(s)"));
        assert!(cond.evidence.contains("No space left on device"));
        assert!(cond.recommended_handling.contains("do not escalate"));

        for decision in ["fallback_retry_failed", "fallback_retry_limit"] {
            state
                .work_db
                .update_ci_failure_classification(
                    &chore_a.id,
                    "sha_live",
                    "job_4310",
                    boss_work_db::CiFailureClassificationPatch {
                        decision: Some(decision.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            let conditions = build_current_conditions(&state);
            assert_eq!(conditions.len(), 1);
            assert!(conditions[0].evidence.contains(decision));
            assert!(conditions[0].recommended_handling.contains("manual retry is allowed"));
            assert!(conditions[0].recommended_handling.contains("escalate for host repair"));
            assert!(conditions[0].recommended_handling.contains("CI-fix fallback"));
            assert!(!conditions[0].recommended_handling.contains("do not escalate"));
        }

        // Kill switch disables both build_current_conditions and EngineHealthReport.conditions.
        state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, false).unwrap();
        assert!(!conditions_feed_enabled(&state));
        assert!(build_current_conditions(&state).is_empty());
        assert!(build_engine_health_report(&state).conditions.is_empty());

        state.feature_flags.set(CURRENT_CONDITIONS_FEED_FLAG, true).unwrap();
        assert_eq!(build_current_conditions(&state).len(), 1);

        // Archiving both PR chores expires the condition.
        for id in [&chore_a.id, &chore_b.id] {
            state
                .work_db
                .update_work_item(
                    id,
                    boss_protocol::WorkItemPatch {
                        status: Some("done".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        assert!(build_current_conditions(&state).is_empty());
    }

    #[tokio::test]
    async fn background_confinement_allows_get_conditions_without_active_event() {
        let (state, _dir) = super::super::tests::test_server_state();
        state.set_bg_coordinator_pid(Some(4242));
        assert!(
            state
                .coordinator_denial(
                    &PeerClass::BackgroundCoordinator,
                    Some(4242),
                    &FrontendRequest::GetConditions
                )
                .is_none(),
            "background coordinator must be permitted to read GetConditions at any time"
        );
        assert!(
            state
                .coordinator_denial(&PeerClass::Other, None, &FrontendRequest::GetConditions)
                .is_none(),
            "fallback background classification with unknown peer_pid still allows GetConditions read"
        );
        assert_eq!(
            boss_protocol::request_contract(&FrontendRequest::GetConditions).worker,
            boss_protocol::WorkerAccess::Runtime,
            "worker tier remains denied runtime conditions"
        );
    }
}
