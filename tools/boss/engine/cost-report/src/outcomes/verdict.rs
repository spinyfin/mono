//! Descriptive token signal using the report's primary outcome. For stages
//! measured before merge that is tokens per finished (merged) family; stages
//! that only run after merge retain the affected-stage mean per run. Families
//! are the independent units, including when a family has many runs.
use super::measurement::{FamilyMeasurement, measure_family};
use super::{
    CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, MIN_COMPARABLE_FAMILIES_PER_ARM, StageScope,
    TREATMENT, enrolment, measured_run_tokens,
};
use boss_feature_flags::ExperimentPrimaryMetric;
use boss_protocol::{ExperimentVerdict, ExperimentVerdictState};

#[derive(Clone, Copy)]
enum HeadlineMetric<'a> {
    TokensPerMergedFamily,
    StagePerFinishedFamily(&'a str),
    StagePerRun(&'a str),
}

impl HeadlineMetric<'_> {
    fn label(&self) -> String {
        match self {
            Self::TokensPerMergedFamily => "Mean tokens / merged family".to_owned(),
            Self::StagePerFinishedFamily(stage) => {
                format!("{} · mean tokens / finished family", stage.replace('_', " "))
            }
            Self::StagePerRun(stage) => format!("{} · mean tokens / run", stage.replace('_', " ")),
        }
    }
}

#[derive(Default)]
struct Sample {
    // (token sum, denominator), one entry per independent family. The
    // denominator is one for family totals and measured runs for per-run.
    families: Vec<(f64, f64)>,
    comparison_families: u64,
    unmeasured_runs: u64,
    unmeasured_families: u64,
    partial_runs: u64,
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

    fn incomplete(&self) -> u64 {
        self.unmeasured_runs + self.unmeasured_families + self.partial_runs
    }

    fn coverage_counts(&self) -> String {
        let runs = |count: u64| {
            if count == 1 {
                "1 run".to_owned()
            } else {
                format!("{count} runs")
            }
        };
        let families = |count: u64| {
            if count == 1 {
                "1 family".to_owned()
            } else {
                format!("{count} families")
            }
        };
        format!(
            "{} unmeasured/credit-billed, {} unmeasured merged, {} partially measured",
            runs(self.unmeasured_runs),
            families(self.unmeasured_families),
            runs(self.partial_runs),
        )
    }
}

/// Keep a measured family's stage total. A measured family that never ran the
/// stage is a real zero in the per-finished-family mean, not a missing value.
fn add_finished_family(sample: &mut Sample, family: &FamilyOutcomeRecord, stage: Option<&str>) {
    let FamilyMeasurement {
        measured,
        unmeasured_runs,
        partial_runs,
    } = measure_family(family);
    sample.unmeasured_runs += unmeasured_runs;
    sample.partial_runs += partial_runs;
    if let Some(measured) = measured {
        let value = stage.map_or(measured.measurement.total_tokens, |stage| {
            measured.stage_tokens.get(stage).copied().unwrap_or(0)
        });
        sample.families.push((value as f64, 1.0));
    } else {
        sample.unmeasured_families += 1;
    }
}

fn sample(
    families: &[&FamilyOutcomeRecord],
    arm: &str,
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    metric: HeadlineMetric<'_>,
) -> Sample {
    let mut sample = Sample::default();
    let run_scope = matches!(metric, HeadlineMetric::StagePerRun(_))
        .then(|| scope.expect("per-run headline metric requires a stage scope"));
    for family in families.iter().copied().filter(|family| {
        family.exclusion.is_none()
            && enrolment(family, options.applicable_drivers) == Enrolment::Arm(arm)
            && (!options.reached_stage || scope.is_none_or(|s| s.family_qualifies(family)))
    }) {
        sample.comparison_families += 1;
        match metric {
            HeadlineMetric::TokensPerMergedFamily => {
                if family.merged {
                    add_finished_family(&mut sample, family, None);
                }
            }
            HeadlineMetric::StagePerFinishedFamily(stage) => {
                if family.merged {
                    add_finished_family(&mut sample, family, Some(stage));
                }
            }
            HeadlineMetric::StagePerRun(stage) => {
                debug_assert_eq!(run_scope.unwrap().primary_stage, stage);
                let (mut tokens, mut runs) = (0.0, 0.0);
                for run in run_scope.unwrap().matching_runs(family) {
                    match measured_run_tokens(run) {
                        Some((value, partial)) => {
                            tokens += value as f64;
                            runs += 1.0;
                            sample.partial_runs += u64::from(partial);
                        }
                        None => sample.unmeasured_runs += 1,
                    }
                }
                if runs > 0.0 {
                    sample.families.push((tokens, runs));
                }
            }
        }
    }
    sample
}

fn coverage_detail(t: &Sample, c: &Sample) -> String {
    format!(
        "Incomplete token coverage (treatment: {}; control: {}); measured-only interval cannot establish a clear signal.",
        t.coverage_counts(),
        c.coverage_counts()
    )
}

fn incomplete_so_far(t: &Sample, c: &Sample) -> String {
    format!(
        "Incomplete token coverage so far (treatment: {}; control: {}).",
        t.coverage_counts(),
        c.coverage_counts()
    )
}

pub(super) fn build(
    families: &[&FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    ratio_warning: bool,
) -> ExperimentVerdict {
    let metric = match scope {
        None => HeadlineMetric::TokensPerMergedFamily,
        Some(scope) => match scope.primary_metric() {
            ExperimentPrimaryMetric::TokensPerFinishedFamily => {
                HeadlineMetric::StagePerFinishedFamily(scope.primary_stage)
            }
            ExperimentPrimaryMetric::TokensPerRun => HeadlineMetric::StagePerRun(scope.primary_stage),
        },
    };
    let treatment = sample(families, TREATMENT, options, scope, metric);
    let control = sample(families, CONTROL, options, scope, metric);
    summarize(&treatment, &control, metric.label(), ratio_warning)
}

fn summarize(t: &Sample, c: &Sample, metric: String, ratio_warning: bool) -> ExperimentVerdict {
    use ExperimentVerdictState::*;
    let treatment = t.mean();
    let control = c.mean();
    let incomplete = t.incomplete() + c.incomplete();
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
        if incomplete > 0 {
            result.detail = format!("{} {}", result.detail, incomplete_so_far(t, c));
        }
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
    result.state = if ratio_warning || incomplete > 0 || radius == 0.0 {
        NoClearDifference
    } else if delta + radius < 0.0 {
        Promising
    } else if delta - radius > 0.0 {
        NotPromising
    } else {
        NoClearDifference
    };
    result.detail = if ratio_warning && incomplete > 0 {
        format!(
            "Sample-ratio mismatch; resolve sample health before interpreting the signal. {}",
            coverage_detail(t, c)
        )
    } else if ratio_warning {
        "Sample-ratio mismatch; resolve sample health before interpreting the signal.".into()
    } else if incomplete > 0 {
        coverage_detail(t, c)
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
            ..Default::default()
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
        t.unmeasured_runs = 1;
        let incomplete = summarize(&t, &c, "tokens".into(), false);
        assert_eq!(incomplete.state, ExperimentVerdictState::NoClearDifference);
        assert!(incomplete.detail.contains("1 run unmeasured/credit-billed"));
    }

    #[test]
    fn verdict_uses_primary_stage_family_totals_when_per_run_cost_moves_the_other_way() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

        let staged_run = |id: String, stage: &str, tokens: i64| {
            CostRunRecord::builder()
                .run_id(id)
                .execution_id("execution")
                .work_item_id("item")
                .execution_kind("task_implementation")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .pipeline_stage(stage)
                .input_tokens(tokens)
                .output_tokens(0)
                .cache_read_tokens(0)
                .cache_creation_tokens(0)
                .build()
        };
        let family = |arm: &str, root: String, runs| {
            FamilyOutcomeRecord::builder()
                .family_root(root)
                .first_driver("claude")
                .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(runs)
                .build()
        };

        let mut families = Vec::new();
        for arm in [TREATMENT, CONTROL] {
            for i in 0..15 {
                let runs = if arm == TREATMENT {
                    vec![staged_run(format!("{arm}-{i}-0"), "review_finding_revision", 100 + i)]
                } else {
                    vec![
                        staged_run(format!("{arm}-{i}-0"), "review_finding_revision", 60 + i),
                        staged_run(format!("{arm}-{i}-1"), "review_finding_revision", 60 + i),
                    ]
                };
                families.push(family(arm, format!("{arm}-{i}"), runs));
            }
            // A fully measured family that ran no review-finding revision is
            // zero in the primary-stage per-finished-family outcome.
            families.push(family(
                arm,
                format!("{arm}-zero-stage"),
                vec![staged_run(format!("{arm}-zero"), "filed_work", 500)],
            ));
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("revision_gate_bar"),
            primary_stage: Some("review_finding_revision"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let verdict = report.health.as_ref().unwrap().overall.verdict.clone().unwrap();
        let stage_mean = |arm: usize| {
            report.arms[arm]
                .outcomes
                .stage_tokens
                .iter()
                .find(|entry| entry.stage == "review_finding_revision")
                .unwrap()
                .mean_tokens_per_merged_family
                .unwrap()
        };
        let run_mean = |arm: usize| {
            report.arms[arm]
                .outcomes
                .affected_stage_runs
                .as_ref()
                .unwrap()
                .mean_tokens_per_run
                .unwrap()
        };

        // Fewer treated runs raise tokens/run while lowering the primary
        // stage's total per finished family. The headline follows the latter.
        assert!(run_mean(0) > run_mean(1));
        assert!(stage_mean(0) < stage_mean(1));
        assert_eq!(
            verdict.metric,
            "review finding revision · mean tokens / finished family"
        );
        assert!((verdict.treatment.unwrap() - stage_mean(0)).abs() < 1e-8);
        assert!((verdict.control.unwrap() - stage_mean(1)).abs() < 1e-8);
        assert!((verdict.delta.unwrap() - (stage_mean(0) - stage_mean(1))).abs() < 1e-8);
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 16);
        assert_eq!(verdict.control_measured_families, 16);
    }

    #[test]
    fn post_merge_stages_keep_the_per_run_headline() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

        let run = |tokens| {
            CostRunRecord::builder()
                .run_id("post-merge")
                .execution_id("execution")
                .work_item_id("item")
                .execution_kind("pr_review")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .pipeline_stage("post_merge_review")
                .input_tokens(tokens)
                .output_tokens(0)
                .cache_read_tokens(0)
                .cache_creation_tokens(0)
                .build()
        };
        let family = |arm: &str, tokens| {
            FamilyOutcomeRecord::builder()
                .family_root(arm)
                .first_driver("claude")
                .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(Vec::new())
                .post_merge_runs(vec![run(tokens)])
                .build()
        };
        let options = ExperimentOutcomesOptions {
            experiment: Some("post_merge_review_sonnet"),
            primary_stage: Some("post_merge_review"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(
            &[family(TREATMENT, 100), family(CONTROL, 200)],
            &options,
        );
        let verdict = report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(verdict.metric, "post merge review · mean tokens / run");
        assert_eq!(verdict.treatment, Some(100.0));
        assert_eq!(verdict.control, Some(200.0));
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
        assert_eq!(verdict.metric, "filed work · mean tokens / finished family");
        let t = report.arms[0]
            .outcomes
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "filed_work")
            .unwrap()
            .mean_tokens_per_merged_family
            .unwrap();
        let c = report.arms[1]
            .outcomes
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "filed_work")
            .unwrap()
            .mean_tokens_per_merged_family
            .unwrap();
        assert!((verdict.treatment.unwrap() - t).abs() < 1e-8);
        assert!((verdict.delta.unwrap() - (t - c)).abs() < 1e-8);
        assert!(verdict.interval_high.unwrap() < 0.0);
        families[0].runs[0].output_tokens = None;
        let partial = super::super::build_experiment_outcomes_with_options(&families, &options);
        let partial_verdict = partial.health.unwrap().overall.verdict.unwrap();
        assert_eq!(partial_verdict.state, ExperimentVerdictState::NoClearDifference);
        assert!(partial_verdict.detail.contains("Incomplete token coverage"));
        assert!(partial_verdict.detail.contains("1 run partially measured"));
        assert_eq!(partial_verdict.treatment, verdict.treatment);
    }
}
