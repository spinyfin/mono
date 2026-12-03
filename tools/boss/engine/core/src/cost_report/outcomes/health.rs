use super::{
    CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, RecordedLaunchArm, StageScope, TREATMENT,
    UNKNOWN_DRIVER, enrolment,
};
use boss_protocol::{
    ExperimentArmHealth, ExperimentCohortHealth, ExperimentExcludedFamilies, ExperimentGateProjection,
    ExperimentHealth, ExperimentSampleRatio,
};
use std::collections::{BTreeMap, BTreeSet};

/// Exact probability-ordering two-sided binomial test. Starting at the mode
/// keeps the recurrence stable even when the endpoint probability underflows.
fn binomial_p(treatment: u64, control: u64, p: f64) -> Option<f64> {
    let n = treatment + control;
    if n == 0 || !(0.0..=1.0).contains(&p) {
        return None;
    }
    if p == 0.0 {
        return Some(if treatment == 0 { 1.0 } else { 0.0 });
    }
    if p == 1.0 {
        return Some(if control == 0 { 1.0 } else { 0.0 });
    }
    let mode = (((n + 1) as f64 * p).floor() as u64).min(n);
    let log_step = |k: u64| ((n - k) as f64 / (k + 1) as f64).ln() + p.ln() - (-p).ln_1p();
    let observed = if treatment < mode {
        -(treatment..mode).map(log_step).sum::<f64>()
    } else {
        (mode..treatment).map(log_step).sum::<f64>()
    };
    let mut total = 1.0;
    let mut tail = if observed >= -1e-10 { 1.0 } else { 0.0 };
    let mut log_weight = 0.0;
    for k in (0..mode).rev() {
        log_weight -= log_step(k);
        let weight = log_weight.exp();
        total += weight;
        if log_weight <= observed + 1e-10 {
            tail += weight;
        }
    }
    log_weight = 0.0;
    for k in mode..n {
        log_weight += log_step(k);
        let weight = log_weight.exp();
        total += weight;
        if log_weight <= observed + 1e-10 {
            tail += weight;
        }
    }
    Some((tail / total).min(1.0))
}

pub(super) fn build(
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
) -> ExperimentHealth {
    let all: Vec<_> = families.iter().collect();
    let end = match (options.until_epoch_s, options.observed_at_epoch_s) {
        (Some(until), Some(now)) => Some(until.min(now)),
        (until, now) => until.or(now),
    };
    let start = options.since_epoch_s.or_else(|| {
        let starts: Option<Vec<_>> = families
            .iter()
            .filter(|f| matches!(enrolment(f, options.applicable_drivers), Enrolment::Arm(_)))
            .map(|f| f.opened_at_epoch_s)
            .collect();
        starts?.into_iter().min()
    });
    let days = start.zip(end).and_then(|(s, e)| {
        e.checked_sub(s)
            .filter(|span| *span > 0)
            .map(|span| span as f64 / 86400.0)
    });
    let mut drivers: BTreeSet<_> = families
        .iter()
        .map(|f| f.first_driver.as_deref().unwrap_or(UNKNOWN_DRIVER))
        .collect();
    drivers.extend(options.applicable_drivers.into_iter().flatten().copied());
    ExperimentHealth {
        overall: cohort(&all, None, options, scope, days, end),
        by_driver: drivers
            .into_iter()
            .map(|driver| {
                let rows: Vec<_> = all
                    .iter()
                    .copied()
                    .filter(|f| f.first_driver.as_deref().unwrap_or(UNKNOWN_DRIVER) == driver)
                    .collect();
                cohort(&rows, Some(driver), options, scope, days, end)
            })
            .collect(),
    }
}

fn cohort(
    families: &[&FamilyOutcomeRecord],
    driver: Option<&str>,
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    days: Option<f64>,
    end: Option<i64>,
) -> ExperimentCohortHealth {
    let mut arms = Vec::new();
    let mut counts = Vec::new();
    for arm in [TREATMENT, CONTROL] {
        let enrolled: Vec<_> = families
            .iter()
            .copied()
            .filter(|f| enrolment(f, options.applicable_drivers) == Enrolment::Arm(arm))
            .collect();
        counts.push(enrolled.len() as u64);
        let in_window = |run: &&super::CostRunRecord| {
            options.since_epoch_s.is_none_or(|s| run.created_at_epoch_s >= s)
                && end.is_none_or(|e| run.created_at_epoch_s < e)
        };
        let mut events = 0;
        let mut qualifying = 0;
        let mut unknown = 0;
        if let Some(scope) = scope {
            for family in &enrolled {
                if scope.experiment == "investigation_routing" {
                    let mut count = 0;
                    for run in family.runs.iter().filter(in_window) {
                        match family.run_investigation_routing_qualification.get(&run.run_id) {
                            Some(true) => count += 1,
                            Some(false) => {}
                            None if super::run_stage(run) == scope.primary_stage => unknown += 1,
                            None => {}
                        }
                    }
                    events += count;
                    qualifying += u64::from(count > 0);
                    continue;
                }
                let matching = scope.matching_runs(family);
                let count = matching.iter().copied().filter(in_window).count() as u64;
                events += count;
                qualifying += u64::from(count > 0);
                if scope.use_run_predicate {
                    unknown += family
                        .runs
                        .iter()
                        .chain(&family.post_merge_runs)
                        .filter(in_window)
                        .filter(|run| super::run_stage(run) == scope.primary_stage)
                        .filter(|run| !family.run_experiment_matches.contains_key(&run.run_id))
                        .count() as u64;
                }
            }
        }
        let reason = if scope.is_none() {
            Some("affected stage is not recorded")
        } else if unknown > 0 {
            Some("qualifying-event data is incomplete")
        } else if events == 0 {
            Some("0 qualifying events in window")
        } else if days.is_none() {
            Some("observation window is unknown")
        } else {
            None
        };
        let event_rate = if reason.is_none() {
            days.map(|d| events as f64 / d)
        } else if scope.is_some() && unknown == 0 {
            days.map(|_| 0.0)
        } else {
            None
        };
        let family_rate = days.map(|d| qualifying as f64 / d);
        let comparison_count = if options.reached_stage && scope.is_some() {
            enrolled
                .iter()
                .filter(|family| scope.is_some_and(|s| s.family_qualifies(family)))
                .count() as u64
        } else {
            enrolled.len() as u64
        };
        // token-experiments.md: rate guardrails require 40 units per arm.
        // PR outcome guardrails use families; run-grain guardrails use runs.
        let family_guardrail = matches!(
            options.experiment,
            Some(
                "delta_rereview"
                    | "revision_gate_bar"
                    | "min_review_changed_lines"
                    | "ci_fix_standard_tier"
                    | "ci_as_build"
                    | "terse_worker_output"
            )
        );
        let run_guardrail = matches!(
            options.experiment,
            Some(
                "claude_lean_environment"
                    | "claude_lean_environment_v2"
                    | "investigation_routing"
                    | "post_merge_review_slim"
            )
        );
        let guardrail = scope.filter(|_| family_guardrail || run_guardrail).map(|_| {
            projection(
                40,
                if family_guardrail {
                    "qualifying families"
                } else {
                    "qualifying events"
                },
                if family_guardrail { qualifying } else { events },
                if family_guardrail { family_rate } else { event_rate },
                end,
                reason,
            )
        });
        arms.push(
            ExperimentArmHealth::builder()
                .arm(arm)
                .maybe_qualifying_events(scope.map(|_| events))
                .unknown_qualification_runs(unknown)
                .maybe_qualifying_events_per_day(event_rate)
                .maybe_window_days(days)
                .comparison_projection(projection(
                    super::MIN_COMPARABLE_FAMILIES_PER_ARM,
                    "families",
                    comparison_count,
                    family_rate,
                    end,
                    reason,
                ))
                .maybe_guardrail_projection(guardrail)
                .build(),
        );
    }
    let mut excluded = BTreeMap::new();
    for family in families {
        let reason = match enrolment(family, options.applicable_drivers) {
            Enrolment::Arm(TREATMENT | CONTROL) => continue,
            Enrolment::Arm(_) | Enrolment::Mixed => "mixed",
            Enrolment::Stopped => "stopped",
            Enrolment::NotEnrolled => "not_enrolled",
            Enrolment::NotRecorded => "not_recorded",
            Enrolment::NotApplicable => "not_applicable",
        };
        // Launch records are unordered: only attribute a unique recorded arm.
        let recorded: BTreeSet<_> = family
            .launch_arms
            .iter()
            .filter_map(|a| match a {
                RecordedLaunchArm::Arm(a) if a == TREATMENT || a == CONTROL => Some(a.as_str()),
                _ => None,
            })
            .collect();
        let arm = if recorded.len() == 1 {
            *recorded.first().unwrap()
        } else {
            "unassigned"
        };
        *excluded.entry((arm, reason)).or_insert(0) += 1;
    }
    let p = options
        .expected_treatment_share
        .unwrap_or(f64::from(boss_feature_flags::TREATMENT_BUCKET_LIMIT) / 100.0);
    let p_value = binomial_p(counts[0], counts[1], p);
    ExperimentCohortHealth {
        driver: driver.map(str::to_owned),
        sample_ratio: ExperimentSampleRatio {
            treatment_families: counts[0],
            control_families: counts[1],
            expected_treatment_share: p,
            two_sided_p_value: p_value,
            warning: p_value.is_some_and(|p| p < 0.01),
        },
        arms,
        excluded: excluded
            .into_iter()
            .map(|((arm, reason), families)| ExperimentExcludedFamilies {
                arm: arm.to_owned(),
                reason: reason.to_owned(),
                families,
            })
            .collect(),
    }
}

fn projection(
    required: u64,
    unit: &str,
    observed: u64,
    rate: Option<f64>,
    end: Option<i64>,
    reason: Option<&str>,
) -> ExperimentGateProjection {
    let remaining = required.saturating_sub(observed);
    let days = if remaining == 0 {
        Some(0.0)
    } else if reason.is_none() {
        rate.filter(|r| *r > 0.0).map(|r| remaining as f64 / r)
    } else {
        None
    };
    ExperimentGateProjection::builder()
        .required_per_arm(required)
        .unit(unit)
        .observed(observed)
        .maybe_days_remaining(days)
        .maybe_projected_epoch_s(
            days.zip(end)
                .map(|(d, e)| e.saturating_add((d * 86400.0).ceil() as i64)),
        )
        .maybe_not_projected_reason(if days.is_none() {
            Some(reason.unwrap_or("qualifying-family rate is unknown").to_owned())
        } else {
            None
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_binomial_probabilities() {
        assert!((binomial_p(30, 10, 0.5).unwrap() - 0.0022214337732293643).abs() < 1e-12);
        assert!((binomial_p(31, 15, 0.5).unwrap() - 0.02589608179323477).abs() < 1e-12);
        assert_eq!(binomial_p(0, 0, 0.5), None);
        assert_eq!(binomial_p(1000, 1000, 0.5), Some(1.0));
        assert_eq!(binomial_p(8, 2, 0.8), Some(1.0));
    }
    #[test]
    fn zero_events_does_not_project_and_reached_gate_stays_reached() {
        let p = projection(
            15,
            "families",
            2,
            Some(0.0),
            Some(100),
            Some("0 qualifying events in window"),
        );
        assert_eq!(p.days_remaining, None);
        assert_eq!(p.projected_epoch_s, None);
        assert_eq!(p.not_projected_reason.as_deref(), Some("0 qualifying events in window"));
        assert_eq!(
            projection(15, "families", 15, Some(0.0), Some(100), None).days_remaining,
            Some(0.0)
        );
    }
}
