//! Descriptive token signal, using the report's affected-stage mean per run.
//! Families are the independent units, including when a family has many runs.
use super::{
    CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, MIN_COMPARABLE_FAMILIES_PER_ARM, StageScope,
    TREATMENT, enrolment, measured_run_tokens, metrics_scoped,
};
use boss_protocol::{ExperimentVerdict, ExperimentVerdictState};

#[derive(Default)]
struct Sample {
    // (token sum, measured run count), one entry per independent family.
    families: Vec<(f64, f64)>,
    comparison_families: u64,
    missing: u64,
}

impl Sample {
    fn mean(&self) -> Option<f64> {
        let weight: f64 = self.families.iter().map(|v| v.1).sum();
        (weight > 0.0).then(|| self.families.iter().map(|v| v.0).sum::<f64>() / weight)
    }

    // Cluster-robust delta-method variance of a ratio of sums. This reduces
    // to the usual variance of a mean for one observation per family.
    fn variance(&self, mean: f64) -> f64 {
        let n = self.families.len() as f64;
        let weight: f64 = self.families.iter().map(|v| v.1).sum();
        let residuals: f64 = self
            .families
            .iter()
            .map(|(sum, count)| (sum - mean * count).powi(2))
            .sum();
        n / (n - 1.0) * residuals / weight.powi(2)
    }
}

fn sample(
    families: &[&FamilyOutcomeRecord],
    arm: &str,
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
) -> Sample {
    let mut sample = Sample::default();
    for family in families.iter().copied().filter(|family| {
        family.exclusion.is_none()
            && enrolment(family, options.applicable_drivers) == Enrolment::Arm(arm)
            && (!options.reached_stage || scope.is_none_or(|s| s.family_qualifies(family)))
    }) {
        sample.comparison_families += 1;
        // Reuse the production fold so missing/credit-billed runs and stage
        // selection have exactly the same meaning as the detailed table.
        if let Some(scope) = scope {
            let (mut tokens, mut runs) = (0.0, 0.0);
            for run in scope.matching_runs(family) {
                match measured_run_tokens(run) {
                    Some((value, partial)) => {
                        tokens += value as f64;
                        runs += 1.0;
                        sample.missing += u64::from(partial);
                    }
                    None => sample.missing += 1,
                }
            }
            if runs > 0.0 {
                sample.families.push((tokens, runs));
            }
        } else if family.merged {
            let metrics = metrics_scoped(&[family], None, false);
            if let Some(tokens) = metrics.tokens_per_merged_family {
                sample.families.push((tokens, 1.0));
                sample.missing += u64::from(metrics.merged_cost.tokens_partial);
            } else {
                sample.missing += 1;
            }
        }
    }
    sample
}

pub(super) fn build(
    families: &[&FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    ratio_warning: bool,
) -> ExperimentVerdict {
    let treatment = sample(families, TREATMENT, options, scope);
    let control = sample(families, CONTROL, options, scope);
    let metric = scope.map_or_else(
        || "Mean tokens / merged family".to_owned(),
        |s| format!("{} · mean tokens / run", s.primary_stage.replace('_', " ")),
    );
    summarize(&treatment, &control, metric, ratio_warning)
}

fn summarize(t: &Sample, c: &Sample, metric: String, ratio_warning: bool) -> ExperimentVerdict {
    use ExperimentVerdictState::*;
    let treatment = t.mean();
    let control = c.mean();
    let mut result = ExperimentVerdict::builder()
        .state(TooEarly)
        .metric(metric)
        .maybe_treatment(treatment)
        .maybe_control(control)
        .treatment_measured_families(t.families.len() as u64)
        .control_measured_families(c.families.len() as u64)
        .detail(format!("Need at least {MIN_COMPARABLE_FAMILIES_PER_ARM} comparison families and {MIN_COMPARABLE_FAMILIES_PER_ARM} measured families per arm."))
        .build();
    let minimum = MIN_COMPARABLE_FAMILIES_PER_ARM;
    if t.comparison_families.min(c.comparison_families) < minimum
        || t.families.len().min(c.families.len()) < minimum as usize
    {
        return result;
    }
    let (Some(t_mean), Some(c_mean)) = (treatment, control) else {
        return result;
    };
    let delta = t_mean - c_mean;
    // Approximate, pointwise normal interval, not a sequential stopping rule.
    let radius = 1.96 * (t.variance(t_mean) + c.variance(c_mean)).sqrt();
    result.delta = Some(delta);
    result.interval_low = Some(delta - radius);
    result.interval_high = Some(delta + radius);
    result.state = if ratio_warning || t.missing + c.missing > 0 || radius == 0.0 {
        NoClearDifference
    } else if delta + radius < 0.0 {
        Promising
    } else if delta - radius > 0.0 {
        NotPromising
    } else {
        NoClearDifference
    };
    result.detail = if ratio_warning {
        "Sample-ratio mismatch; resolve sample health before interpreting the signal.".into()
    } else if t.missing + c.missing > 0 {
        "Incomplete token coverage; measured-only interval cannot establish a clear signal.".into()
    } else if radius == 0.0 {
        "No observed variation; uncertainty cannot be established from this sample.".into()
    } else {
        "Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.".into()
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observations(offset: f64, n: usize) -> Sample {
        Sample {
            families: (0..n).map(|i| (offset + i as f64, 1.0)).collect(),
            comparison_families: n as u64,
            missing: 0,
        }
    }

    #[test]
    fn verdict_states_follow_sample_gate_and_interval() {
        use ExperimentVerdictState::*;
        for (t, c, expected) in [
            (observations(10.0, 14), observations(100.0, 30), TooEarly),
            (observations(10.0, 30), observations(10.0, 30), NoClearDifference),
            (observations(10.0, 30), observations(100.0, 30), Promising),
            (observations(100.0, 30), observations(10.0, 30), NotPromising),
        ] {
            let verdict = summarize(&t, &c, "tokens".into(), false);
            assert_eq!(verdict.state, expected);
            if expected == TooEarly {
                assert!(verdict.delta.is_none());
            } else {
                let delta = verdict.delta.unwrap();
                assert!(verdict.interval_low.unwrap() < delta);
                assert!(verdict.interval_high.unwrap() > delta);
            }
        }
    }

    #[test]
    fn repeated_runs_do_not_manufacture_independent_samples() {
        let mut t = observations(10.0, 14);
        t.comparison_families = 40;
        for value in &mut t.families {
            value.0 *= 100.0;
            value.1 *= 100.0;
        }
        let verdict = summarize(&t, &observations(100.0, 40), "tokens".into(), false);
        assert_eq!(verdict.state, ExperimentVerdictState::TooEarly);
    }

    #[test]
    fn interval_uses_family_variation_even_with_many_runs() {
        let t = observations(10.0, 30);
        let c = observations(100.0, 30);
        let before = summarize(&t, &c, "tokens".into(), false);
        let mut repeated = observations(10.0, 30);
        for value in &mut repeated.families {
            value.0 *= 100.0;
            value.1 *= 100.0;
        }
        let after = summarize(&repeated, &c, "tokens".into(), false);
        assert_eq!(before.interval_low, after.interval_low);
        assert_eq!(before.interval_high, after.interval_high);
        // Sample variance for 0..30 is 77.5; variance of each mean is 77.5/30.
        let radius = 1.96 * (2.0_f64 * 77.5 / 30.0).sqrt();
        assert!((before.interval_high.unwrap() - (-90.0 + radius)).abs() < 1e-10);
    }

    #[test]
    fn missing_measurements_or_ratio_warning_withhold_directional_call() {
        let mut t = observations(10.0, 30);
        let c = observations(100.0, 30);
        assert_eq!(
            summarize(&t, &c, "tokens".into(), true).state,
            ExperimentVerdictState::NoClearDifference
        );
        t.missing = 1;
        assert_eq!(
            summarize(&t, &c, "tokens".into(), false).state,
            ExperimentVerdictState::NoClearDifference
        );
    }

    #[test]
    fn report_verdict_matches_stage_table_and_excludes_inapplicable_families() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
            for i in 0..30 {
                let runs = (0..=i % 3)
                    .map(|j| {
                        CostRunRecord::builder()
                            .run_id(format!("run-{i}-{j}"))
                            .execution_id("execution")
                            .work_item_id("item")
                            .execution_kind("task_implementation")
                            .execution_status("completed")
                            .run_status("completed")
                            .created_at_epoch_s(1)
                            .input_tokens(offset + i * 100)
                            .output_tokens(0)
                            .cache_read_tokens(0)
                            .cache_creation_tokens(0)
                            .build()
                    })
                    .collect();
                families.push(
                    FamilyOutcomeRecord::builder()
                        .family_root(format!("{arm}-{i}"))
                        .first_driver("claude")
                        .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                        .merged(true)
                        .revisions(0)
                        .review_batches(0)
                        .findings(0)
                        .followups(0)
                        .runs(runs)
                        .build(),
                );
            }
        }
        let mut inapplicable = families[0].clone();
        inapplicable.first_driver = Some("agy".into());
        families.push(inapplicable);
        let mut excluded = families[0].clone();
        excluded.exclusion = Some("no_pr".into());
        families.push(excluded);
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            applicable_drivers: Some(&["claude"]),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let health = report.health.unwrap();
        assert_eq!(
            health.overall.arms[0].comparison_projection.observed,
            report.arms[0].outcomes.families
        );
        let verdict = health.overall.verdict.unwrap();
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 30);
        let t = report.arms[0]
            .outcomes
            .affected_stage_runs
            .as_ref()
            .unwrap()
            .mean_tokens_per_run
            .unwrap();
        let c = report.arms[1]
            .outcomes
            .affected_stage_runs
            .as_ref()
            .unwrap()
            .mean_tokens_per_run
            .unwrap();
        assert!((verdict.treatment.unwrap() - t).abs() < 1e-8);
        assert!((verdict.delta.unwrap() - (t - c)).abs() < 1e-8);
        assert!(verdict.interval_high.unwrap() < 0.0);
        families[0].runs[0].output_tokens = None;
        let partial = super::super::build_experiment_outcomes_with_options(&families, &options);
        let partial_verdict = partial.health.unwrap().overall.verdict.unwrap();
        assert_eq!(partial_verdict.state, ExperimentVerdictState::NoClearDifference);
        assert!(partial_verdict.detail.contains("Incomplete token coverage"));
        assert_eq!(partial_verdict.treatment, verdict.treatment);
    }
}
