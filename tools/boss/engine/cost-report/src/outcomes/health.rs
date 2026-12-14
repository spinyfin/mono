use super::measurement::{family_has_settled_execution, run_is_settled};
use super::{
    CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, RecordedLaunchArm, StageScope, TREATMENT,
    UNKNOWN_DRIVER, enrolment,
};
use boss_protocol::{
    ArmOutcomes, ExperimentArmHealth, ExperimentCohortHealth, ExperimentExcludedFamilies, ExperimentGateProjection,
    ExperimentHealth, ExperimentSampleRatio,
};
use std::collections::{BTreeMap, BTreeSet};

/// Two-sided sample-ratio p-value below which the cohort is flagged.
pub(super) const SAMPLE_RATIO_WARNING_P_VALUE: f64 = 0.01;

/// Exact probability-ordering two-sided binomial test. Starting at the mode
/// keeps the recurrence stable even when the endpoint probability underflows.
fn binomial_p(treatment: u64, control: u64, p: f64) -> Option<f64> {
    let n = treatment + control;
    if n == 0 || !(0.0..1.0).contains(&p) || p == 0.0 {
        return None;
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

pub(super) fn sample_ratio(treatment: u64, control: u64, p: f64) -> ExperimentSampleRatio {
    let p_value = binomial_p(treatment, control, p);
    ExperimentSampleRatio {
        treatment_families: treatment,
        control_families: control,
        expected_treatment_share: p,
        two_sided_p_value: p_value,
        warning: p_value.is_some_and(|p| p < SAMPLE_RATIO_WARNING_P_VALUE),
    }
}

pub(super) fn expected_treatment_share(options: &ExperimentOutcomesOptions<'_>) -> f64 {
    options
        .expected_treatment_share
        .unwrap_or(f64::from(boss_feature_flags::TREATMENT_BUCKET_LIMIT) / 100.0)
}

fn review_batches_check(treatment: Option<f64>, control: Option<f64>) -> Option<super::verdict::ReviewBatchesCheck> {
    let (treatment_per_pr, control_per_pr) = treatment.zip(control)?;
    (treatment_per_pr > 0.0 || control_per_pr > 0.0).then_some(super::verdict::ReviewBatchesCheck {
        treatment_per_pr,
        control_per_pr,
    })
}

pub(super) fn build(
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    arms: &[ArmOutcomes],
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
    drivers.extend(
        options
            .event_records
            .into_iter()
            .flatten()
            .map(|event| event.run.driver.as_deref().unwrap_or(UNKNOWN_DRIVER)),
    );
    let overall_review_batches = match arms {
        [treatment, control, ..] => review_batches_check(
            treatment.outcomes.review_batches_per_pr,
            control.outcomes.review_batches_per_pr,
        ),
        _ => None,
    };
    let by_driver: Vec<_> = drivers
        .into_iter()
        .map(|driver| {
            let rows: Vec<_> = all
                .iter()
                .copied()
                .filter(|f| f.first_driver.as_deref().unwrap_or(UNKNOWN_DRIVER) == driver)
                .collect();
            let driver_review_batches = match arms {
                [treatment, control, ..] => review_batches_check(
                    treatment
                        .by_driver
                        .iter()
                        .find(|d| d.driver == driver)
                        .and_then(|d| d.outcomes.review_batches_per_pr),
                    control
                        .by_driver
                        .iter()
                        .find(|d| d.driver == driver)
                        .and_then(|d| d.outcomes.review_batches_per_pr),
                ),
                _ => None,
            };
            cohort(&rows, Some(driver), options, scope, days, end, driver_review_batches)
        })
        .collect();
    let by_first_driver = by_driver
        .iter()
        .filter(|cohort| cohort.sample_ratio.treatment_families > 0 || cohort.sample_ratio.control_families > 0)
        .map(|cohort| boss_protocol::ExperimentBalanceGroup {
            key: cohort.driver.clone().filter(|driver| driver != UNKNOWN_DRIVER),
            label: cohort.driver.clone().unwrap_or_else(|| UNKNOWN_DRIVER.into()),
            sample_ratio: cohort.sample_ratio.clone(),
        })
        .collect();
    ExperimentHealth {
        balance: Some(boss_protocol::ExperimentBalance {
            by_first_driver,
            by_product: super::balance::build_products(families, options),
        }),
        overall: cohort(&all, None, options, scope, days, end, overall_review_batches),
        by_driver,
    }
}

fn cohort(
    families: &[&FamilyOutcomeRecord],
    driver: Option<&str>,
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    days: Option<f64>,
    end: Option<i64>,
    review_batches: Option<super::verdict::ReviewBatchesCheck>,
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
        let source = super::resolve_qualification_source(options);
        let recorded_since = source.recorded_since_utc();
        let recorded_since_epoch_s = source.recorded_since_epoch_s();
        let qualification = |family: &FamilyOutcomeRecord, run: &super::CostRunRecord| {
            use boss_feature_flags::QualificationSource;
            match source {
                QualificationSource::InvestigationRouting => {
                    family.run_investigation_routing_qualification.get(&run.run_id).copied()
                }
                QualificationSource::ExperimentMatches => family
                    .run_experiment_matches
                    .get(&run.run_id)
                    .map(|keys| keys.iter().any(|key| Some(key.as_str()) == options.experiment)),
                QualificationSource::PrimaryStage => Some(true),
            }
        };
        let mut measured = Vec::new();
        let mut unknown = 0u64;
        let mut unknown_before = 0u64;
        let mut unknown_after = 0u64;
        let mut record_unknown = |created_at_epoch_s: i64| {
            unknown += 1;
            if let Some(cutoff) = recorded_since_epoch_s {
                if created_at_epoch_s < cutoff {
                    unknown_before += 1;
                } else {
                    unknown_after += 1;
                }
            }
        };
        if let Some(scope) = scope {
            if let Some(records) = options.event_records {
                for event in records.iter().filter(|event| {
                    event.arm.as_deref() == Some(arm)
                        && driver.is_none_or(|d| event.run.driver.as_deref().unwrap_or(UNKNOWN_DRIVER) == d)
                        && options
                            .applicable_drivers
                            .is_none_or(|drivers| event.run.driver.as_deref().is_some_and(|d| drivers.contains(&d)))
                        && in_window(&&event.run)
                        && super::run_stage(&event.run) == scope.primary_stage
                        && (options.legacy_live_verdict || run_is_settled(&event.run))
                }) {
                    use boss_feature_flags::QualificationSource;
                    let qualifies = match source {
                        QualificationSource::InvestigationRouting => event.investigation_routing,
                        QualificationSource::ExperimentMatches => event
                            .experiment_matches
                            .as_ref()
                            .map(|keys| keys.iter().any(|key| key == scope.experiment)),
                        QualificationSource::PrimaryStage => Some(true),
                    };
                    match qualifies {
                        Some(value) => measured.push((event.run.created_at_epoch_s, value)),
                        None => record_unknown(event.run.created_at_epoch_s),
                    }
                }
            } else {
                for family in &enrolled {
                    for run in family
                        .runs
                        .iter()
                        .chain(&family.post_merge_runs)
                        .filter(in_window)
                        .filter(|run| super::run_stage(run) == scope.primary_stage)
                        .filter(|run| options.legacy_live_verdict || run_is_settled(run))
                    {
                        match qualification(family, run) {
                            Some(value) => measured.push((run.created_at_epoch_s, value)),
                            None => record_unknown(run.created_at_epoch_s),
                        }
                    }
                }
            }
        }
        let events = measured.iter().filter(|(_, qualifies)| *qualifies).count() as u64;
        let all_unknown = measured.is_empty() && unknown > 0;
        // Legacy measurements are excluded, never interpreted as negative eligibility.
        // Once measurement exists, use only its observed span for the event rate.
        let rate_start = if unknown > 0 {
            measured.iter().map(|(at, _)| *at).min()
        } else {
            options
                .since_epoch_s
                .or_else(|| measured.iter().map(|(at, _)| *at).min())
        };
        let event_days = if unknown == 0 && options.since_epoch_s.is_some() {
            days
        } else {
            rate_start
                .zip(end)
                .and_then(|(start, end)| (end > start).then_some((end - start) as f64 / 86400.0))
        };
        let event_rate = scope.and(event_days).map(|d| events as f64 / d);
        let run_noun = |count: u64| if count == 1 { "run" } else { "runs" };
        let event_reason: Option<String> = if scope.is_none() {
            Some("affected stage is not recorded".into())
        } else if all_unknown {
            Some(match recorded_since {
                Some(since) if unknown_before > 0 && unknown_after == 0 => format!(
                    "qualification not recorded before {since}; select a window after measurement began with --since"
                ),
                Some(since) if unknown_before == 0 && unknown_after > 0 => format!(
                    "{unknown_after} {} after {since} launched without a qualification record",
                    run_noun(unknown_after)
                ),
                Some(since) => format!(
                    "{unknown_before} {} before {since} (qualification not recorded) and {unknown_after} {} after {since} launched without a qualification record",
                    run_noun(unknown_before),
                    run_noun(unknown_after)
                ),
                None => {
                    "no recorded eligibility measurements; select a window after measurement began with --since".into()
                }
            })
        } else if events == 0 {
            Some("0 qualifying events in window".into())
        } else if event_days.is_none() {
            Some("observation window is unknown".into())
        } else {
            None
        };
        // Project the exact existing comparison gate, including its stage predicate.
        let comparison_count = enrolled
            .iter()
            .filter(|family| {
                family.exclusion.is_none()
                    && (options.legacy_live_verdict || family_has_settled_execution(family))
                    && (!options.reached_stage
                        || scope.is_none_or(|s| {
                            if options.legacy_live_verdict {
                                s.family_qualifies(family)
                            } else {
                                s.matching_runs(family).into_iter().any(run_is_settled)
                            }
                        }))
            })
            .count() as u64;
        let comparison_rate = days.map(|d| comparison_count as f64 / d);
        let comparison_reason = if comparison_count == 0 {
            Some("0 comparison families in window")
        } else if days.is_none() {
            Some("observation window is unknown")
        } else {
            None
        };
        let sample = options.guardrail.or_else(|| {
            options
                .experiment
                .and_then(boss_feature_flags::experiment_reporting_focus)
                .and_then(|focus| focus.guardrail)
        });
        let guardrail = sample.map(|sample| {
            use boss_feature_flags::GuardrailSample;
            let (unit, count, observed_unknown, rate, reason) = match sample {
                GuardrailSample::QualifyingRuns => (
                    "qualifying events",
                    events,
                    all_unknown,
                    event_rate,
                    event_reason.as_deref(),
                ),
                GuardrailSample::Families | GuardrailSample::MergedFamilies => {
                    let merged = sample == GuardrailSample::MergedFamilies;
                    let count = enrolled
                        .iter()
                        .filter(|f| {
                            (!merged || f.merged) && (options.legacy_live_verdict || family_has_settled_execution(f))
                        })
                        .count() as u64;
                    let reason = if count == 0 {
                        Some("0 guardrail families in window")
                    } else if days.is_none() {
                        Some("observation window is unknown")
                    } else {
                        None
                    };
                    (
                        if merged { "merged families" } else { "enrolled families" },
                        count,
                        false,
                        days.map(|d| count as f64 / d),
                        reason,
                    )
                }
            };
            projection(40, unit, count, observed_unknown, rate, end, reason)
        });
        let qualification_recorded_since = (unknown > 0).then(|| recorded_since.map(str::to_owned)).flatten();
        arms.push(
            ExperimentArmHealth::builder()
                .arm(arm)
                .maybe_qualifying_events(scope.filter(|_| !all_unknown).map(|_| events))
                .unknown_qualification_runs(unknown)
                .unknown_qualification_runs_before_recording(unknown_before)
                .unknown_qualification_runs_after_recording(unknown_after)
                .maybe_qualification_recorded_since(qualification_recorded_since)
                .maybe_qualifying_events_per_day(event_rate)
                .maybe_window_days(event_days)
                .comparison_projection(projection(
                    super::MIN_COMPARABLE_FAMILIES_PER_ARM,
                    "families",
                    comparison_count,
                    false,
                    comparison_rate,
                    end,
                    comparison_reason,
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
    let sample_ratio = sample_ratio(counts[0], counts[1], expected_treatment_share(options));
    let ratio_warning = sample_ratio.warning;
    let guardrail_check = arms[0]
        .guardrail_projection
        .as_ref()
        .zip(arms[1].guardrail_projection.as_ref())
        .map(|(t_gate, c_gate)| super::verdict::GuardrailCheck {
            unit: t_gate.unit.clone(),
            required_per_arm: t_gate.required_per_arm,
            treatment_observed: t_gate.observed,
            control_observed: c_gate.observed,
            observed_unknown: t_gate.observed_unknown || c_gate.observed_unknown,
        });
    let verdict_context = super::verdict::VerdictContext {
        ratio_warning,
        sample_ratio: Some(super::verdict::SampleRatioCheck {
            treatment_families: sample_ratio.treatment_families,
            control_families: sample_ratio.control_families,
            two_sided_p_value: sample_ratio.two_sided_p_value,
            warning_p_value: SAMPLE_RATIO_WARNING_P_VALUE,
        }),
        guardrail: guardrail_check,
        review_batches,
    };
    ExperimentCohortHealth {
        verdict: Some(super::verdict::build(families, options, scope, &verdict_context)),
        driver: driver.map(str::to_owned),
        sample_ratio,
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
    observed_unknown: bool,
    rate: Option<f64>,
    end: Option<i64>,
    reason: Option<&str>,
) -> ExperimentGateProjection {
    let remaining = required.saturating_sub(observed);
    let days = if !observed_unknown && remaining == 0 {
        Some(0.0)
    } else if !observed_unknown && reason.is_none() {
        rate.filter(|r| *r > 0.0).map(|r| remaining as f64 / r)
    } else {
        None
    };
    ExperimentGateProjection::builder()
        .required_per_arm(required)
        .unit(unit)
        .observed(observed)
        .observed_unknown(observed_unknown)
        .maybe_days_remaining(days)
        .maybe_projected_epoch_s(
            days.zip(end)
                .map(|(d, e)| e.saturating_add((d * 86400.0).ceil() as i64)),
        )
        .maybe_not_projected_reason(if days.is_none() {
            Some(reason.unwrap_or("sample arrival rate is unknown").to_owned())
        } else {
            None
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn family(merged: bool, stage: Option<&str>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .launch_arms(vec![RecordedLaunchArm::Arm(TREATMENT.into())])
            .has_terminal_execution(true)
            .opened_at_epoch_s(0)
            .merged(merged)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(stage.map(|stage| vec![run(stage, 10)]).unwrap_or_default())
            .build()
    }

    fn run(stage: &str, at: i64) -> super::super::CostRunRecord {
        super::super::CostRunRecord::builder()
            .run_id(format!("run-{at}"))
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(at)
            .pipeline_stage(stage)
            .build()
    }

    #[test]
    fn guardrail_counts_merged_zero_revision_families_and_excludes_unmerged() {
        let options = ExperimentOutcomesOptions {
            experiment: Some("revision_gate_bar"),
            primary_stage: Some("review_finding_revision"),
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            ..Default::default()
        };
        let records = vec![family(true, None); 40];
        let report = super::super::build_experiment_outcomes_with_options(&records, &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.qualifying_events, Some(0));
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().observed, 40);
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().days_remaining, Some(0.0));
        let records = vec![family(false, Some("review_finding_revision")); 40];
        let report = super::super::build_experiment_outcomes_with_options(&records, &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.qualifying_events, Some(40));
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().observed, 0);
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().days_remaining, None);
    }

    #[test]
    fn comparison_forecasts_the_applied_gate_without_qualifying_events() {
        let records = vec![family(false, None); 10];
        let options = ExperimentOutcomesOptions {
            experiment: Some("ci_fix_standard_tier"),
            primary_stage: Some("ci_fix_revision"),
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&records, &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.qualifying_events, Some(0));
        assert_eq!(arm.comparison_projection.observed, 10);
        assert_eq!(arm.comparison_projection.days_remaining, Some(1.0));
    }

    #[test]
    fn investigation_reached_stage_forecasts_the_existing_filed_work_gate_and_reports_unknown_qualification() {
        let records = vec![family(false, Some("filed_work")); 10];
        let options = ExperimentOutcomesOptions {
            experiment: Some("investigation_routing"),
            primary_stage: Some("filed_work"),
            reached_stage: true,
            since_epoch_s: Some(0),
            until_epoch_s: Some(172_800),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&records, &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.qualifying_events, None);
        assert_eq!(arm.unknown_qualification_runs, 10);
        assert_eq!(
            arm.qualification_recorded_since.as_deref(),
            Some("2026-12-04T05:53:40Z")
        );
        let guardrail = arm.guardrail_projection.as_ref().unwrap();
        assert!(guardrail.observed_unknown);
        assert_eq!(
            guardrail.not_projected_reason.as_deref(),
            Some(
                "qualification not recorded before 2026-12-04T05:53:40Z; select a window after measurement began with --since"
            )
        );
        assert_eq!(arm.comparison_projection.observed, 10);
        assert_eq!(arm.comparison_projection.days_remaining, Some(1.0));
    }

    #[test]
    fn legacy_runs_are_excluded_from_the_measured_event_rate() {
        use boss_engine_storage_values::ExperimentEventRecord;
        let events = vec![
            ExperimentEventRecord {
                run: run("filed_work", 0),
                arm: Some(TREATMENT.into()),
                experiment_matches: None,
                investigation_routing: None,
            },
            ExperimentEventRecord {
                run: run("filed_work", 86_400),
                arm: Some(TREATMENT.into()),
                experiment_matches: Some(vec![]),
                investigation_routing: Some(true),
            },
            ExperimentEventRecord {
                run: run("filed_work", 172_800),
                arm: Some(TREATMENT.into()),
                experiment_matches: Some(vec![]),
                investigation_routing: Some(false),
            },
        ];
        let options = ExperimentOutcomesOptions {
            experiment: Some("investigation_routing"),
            primary_stage: Some("filed_work"),
            event_records: Some(&events),
            observed_at_epoch_s: Some(259_200),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&[], &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.unknown_qualification_runs, 1);
        assert_eq!(arm.qualifying_events, Some(1));
        assert_eq!(arm.window_days, Some(2.0));
        assert_eq!(arm.qualifying_events_per_day, Some(0.5));
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().days_remaining, Some(78.0));
    }

    #[test]
    fn all_treatment_has_no_sample_ratio_test() {
        assert_eq!(binomial_p(10, 10, 1.0), None);
        let report = super::super::build_experiment_outcomes_with_options(
            &[family(false, None)],
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                expected_treatment_share: Some(1.0),
                ..Default::default()
            },
        );
        let ratio = report.health.unwrap().overall.sample_ratio;
        assert_eq!(ratio.two_sided_p_value, None);
        assert!(!ratio.warning);
    }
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
            false,
            Some(0.0),
            Some(100),
            Some("0 qualifying events in window"),
        );
        assert_eq!(p.days_remaining, None);
        assert_eq!(p.projected_epoch_s, None);
        assert_eq!(p.not_projected_reason.as_deref(), Some("0 qualifying events in window"));
        assert_eq!(
            projection(15, "families", 15, false, Some(0.0), Some(100), None).days_remaining,
            Some(0.0)
        );
        let unknown = projection(
            40,
            "qualifying events",
            0,
            true,
            None,
            Some(100),
            Some("qualification not recorded before 2026-12-03T17:50:39Z"),
        );
        assert!(unknown.observed_unknown);
        assert_eq!(unknown.days_remaining, None);
    }

    #[test]
    fn qualification_recorded_since_utc_matches_epoch_seconds() {
        use boss_feature_flags::QualificationSource;
        for source in [
            QualificationSource::PrimaryStage,
            QualificationSource::ExperimentMatches,
            QualificationSource::InvestigationRouting,
        ] {
            match (source.recorded_since_utc(), source.recorded_since_epoch_s()) {
                (None, None) => {}
                (Some(utc), Some(epoch_s)) => {
                    let parsed = chrono::DateTime::parse_from_rfc3339(utc).unwrap().timestamp();
                    assert_eq!(parsed, epoch_s, "mismatch for {source:?} ({utc})");
                }
                pair => panic!("inconsistent cutoff for {source:?}: {pair:?}"),
            }
        }
    }

    #[test]
    fn post_cutoff_unknown_runs_do_not_claim_pre_cutoff_or_suggest_since() {
        use boss_engine_storage_values::ExperimentEventRecord;
        let cutoff = boss_feature_flags::QualificationSource::ExperimentMatches
            .recorded_since_epoch_s()
            .unwrap();
        let events = vec![
            ExperimentEventRecord {
                run: run("ci_fix_revision", cutoff + 60),
                arm: Some(TREATMENT.into()),
                experiment_matches: None,
                investigation_routing: None,
            },
            ExperimentEventRecord {
                run: run("ci_fix_revision", cutoff + 120),
                arm: Some(TREATMENT.into()),
                experiment_matches: None,
                investigation_routing: None,
            },
        ];
        let options = ExperimentOutcomesOptions {
            experiment: Some("ci_fix_standard_tier"),
            primary_stage: Some("ci_fix_revision"),
            has_run_predicate: true,
            guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
            event_records: Some(&events),
            since_epoch_s: Some(cutoff),
            observed_at_epoch_s: Some(cutoff + 86_400),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&[], &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.qualifying_events, None);
        assert_eq!(arm.unknown_qualification_runs, 2);
        assert_eq!(arm.unknown_qualification_runs_before_recording, 0);
        assert_eq!(arm.unknown_qualification_runs_after_recording, 2);
        assert_eq!(
            arm.qualification_recorded_since.as_deref(),
            Some("2026-12-03T17:50:39Z")
        );
        let reason = arm
            .guardrail_projection
            .as_ref()
            .unwrap()
            .not_projected_reason
            .as_deref()
            .unwrap();
        assert_eq!(
            reason,
            "2 runs after 2026-12-03T17:50:39Z launched without a qualification record"
        );
        assert!(!reason.contains("not recorded before"), "{reason}");
        assert!(!reason.contains("--since"), "{reason}");
    }

    #[test]
    fn mixed_pre_and_post_cutoff_unknown_runs_report_both_counts_without_since_advice() {
        use boss_engine_storage_values::ExperimentEventRecord;
        let cutoff = boss_feature_flags::QualificationSource::ExperimentMatches
            .recorded_since_epoch_s()
            .unwrap();
        let events = vec![
            ExperimentEventRecord {
                run: run("ci_fix_revision", cutoff - 60),
                arm: Some(TREATMENT.into()),
                experiment_matches: None,
                investigation_routing: None,
            },
            ExperimentEventRecord {
                run: run("ci_fix_revision", cutoff + 60),
                arm: Some(TREATMENT.into()),
                experiment_matches: None,
                investigation_routing: None,
            },
        ];
        let options = ExperimentOutcomesOptions {
            experiment: Some("ci_fix_standard_tier"),
            primary_stage: Some("ci_fix_revision"),
            has_run_predicate: true,
            guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
            event_records: Some(&events),
            observed_at_epoch_s: Some(cutoff + 86_400),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&[], &options);
        let arm = &report.health.unwrap().overall.arms[0];
        assert_eq!(arm.unknown_qualification_runs, 2);
        assert_eq!(arm.unknown_qualification_runs_before_recording, 1);
        assert_eq!(arm.unknown_qualification_runs_after_recording, 1);
        let reason = arm
            .guardrail_projection
            .as_ref()
            .unwrap()
            .not_projected_reason
            .as_deref()
            .unwrap();
        assert_eq!(
            reason,
            "1 run before 2026-12-03T17:50:39Z (qualification not recorded) and 1 run after 2026-12-03T17:50:39Z launched without a qualification record"
        );
        assert!(!reason.contains("--since"), "{reason}");
    }
}
