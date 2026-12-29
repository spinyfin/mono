use super::*;

#[test]
fn compact_build_report_exposes_primary_stage_and_actual_use_notes() {
    let key = "compact_build_output_v1";
    let mut report = experiment_report(Some(key), true);
    report.outcomes.primary_stage = Some("filed_work".to_owned());
    report.outcomes.reached_stage = true;
    let receipt_note = "Compact build actual use (treatment, filed_work): 2 invocations; 1 full-log read.";
    report.outcomes.notes.push(receipt_note.to_owned());
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains(key));
    assert!(text.contains("Cohort: families that reached filed_work"));
    assert!(text.contains(receipt_note));
}

#[test]
fn experiment_duration_table_labels_actual_drivers_coverage_and_old_instrumentation() {
    use boss_protocol::*;
    let mut report = experiment_report(Some("blocking_waits"), true);
    let wall = DurationStatistic::builder()
        .metric(DurationMetric::RawWall)
        .coverage(
            DurationCoverage::builder()
                .eligible(3)
                .measured(1)
                .missing(2)
                .censored(1)
                .build(),
        )
        .median_ms(60_000.0)
        .p90_ms(60_000.0)
        .mean_ms(60_000.0)
        .build();
    let active = DurationStatistic::builder()
        .metric(DurationMetric::CompleteActive)
        .coverage(DurationCoverage::builder().eligible(3).missing(3).censored(1).build())
        .build();
    let ongoing = DurationStatistic::builder()
        .metric(DurationMetric::CensoredAge)
        .coverage(DurationCoverage::builder().eligible(1).measured(1).censored(1).build())
        .median_ms(120_000.0)
        .build();
    let groups = ["claude", "codex"]
        .into_iter()
        .map(|driver| ExperimentExecutionGroup {
            duration: ExecutionDurationGroup::builder()
                .driver(driver)
                .driver_source(DriverSource::LaunchTuple)
                .pipeline_stage("filed_work")
                .execution_kind("task_implementation")
                .experiment_arm("treatment")
                .wall(wall.clone())
                .complete_active(active.clone())
                .build(),
            guardrails: ExecutionGuardrailStats {
                uninstrumented_executions: 4,
                ..Default::default()
            },
            measured_families: vec![MeasuredDurationFamilies {
                metric: DurationMetric::RawWall,
                families: 1,
            }],
        })
        .collect();
    report.outcomes.execution_durations = Some(
        ExperimentExecutionOutcomes::builder()
            .basis("execution_first_start/family_enrolled_affected_stage/actual_execution_driver")
            .version(1)
            .comparisons(vec![])
            .groups(groups)
            .min_measured_families(15)
            .max_unmeasured_share(0.05)
            .report(
                ExecutionDurationReport::builder()
                    .as_of_epoch_s(1000)
                    .complete_active(active)
                    .wall(wall)
                    .censored_age(ongoing)
                    .sample_unit(DurationSampleUnit::Execution)
                    .window_basis(DurationWindowBasis::ExecutionFirstStart)
                    .build(),
            )
            .build(),
    );
    let json = serde_json::to_value(&report).unwrap();
    let decoded: ExperimentOutcomesReport = serde_json::from_value(json.clone()).unwrap();
    let lines = experiment_outcome_lines(&decoded, &resolve_display_tz(true)).join("\n");
    for expected in [
        "actual_execution_driver",
        "first launch driver",
        "claude | filed_work",
        "codex | filed_work",
        "raw wall (includes sleep)",
        "1 measured / 3 eligible",
        "2 missing",
        "1 censored",
        "Guardrail instrumentation since: unknown",
        "4 started before/without instrumentation",
        "Measured families",
    ] {
        assert!(lines.contains(expected), "missing {expected}: {lines}");
    }
    // Old engines omit this section: absence must not manufacture zero durations.
    let mut old = json;
    old["outcomes"].as_object_mut().unwrap().remove("execution_durations");
    let old: ExperimentOutcomesReport = serde_json::from_value(old).unwrap();
    assert!(old.outcomes.execution_durations.is_none());
    assert!(
        !experiment_outcome_lines(&old, &resolve_display_tz(true))
            .join("\n")
            .contains("Execution cohort:")
    );
}

#[test]
fn experiment_duration_deltas_and_cohort_exclusions_render_signed_values_and_reasons() {
    use boss_protocol::*;
    let mut report = experiment_report(Some("blocking_waits"), true);
    let delta = |metric, stage: &str| {
        ExperimentDurationDelta::builder()
            .driver("claude")
            .execution_kind("task_implementation")
            .pipeline_stage(stage)
            .metric(metric)
            .control_measured_families(20)
            .treatment_measured_families(18)
    };
    let comparable = delta(DurationMetric::RawWall, "filed_work")
        .median_ms(10_000.0)
        .p90_ms(20_000.0)
        .mean_ms(-5_000.0)
        .median_relative_change(0.25)
        .build();
    let zero_control = delta(DurationMetric::CompleteActive, "filed_work")
        .median_ms(10_000.0)
        .p90_ms(0.0)
        .mean_ms(0.0)
        .build();
    let not_comparable = delta(DurationMetric::WallExclSleep, "ci_fix_revision")
        .not_comparable_reason("treatment has 3 measured families; need 15")
        .build();
    let no_samples = |metric| {
        DurationStatistic::builder()
            .metric(metric)
            .coverage(DurationCoverage::builder().build())
            .build()
    };
    report.outcomes.execution_durations = Some(
        ExperimentExecutionOutcomes::builder()
            .basis("execution_first_start/family_enrolled_affected_stage/actual_execution_driver")
            .version(1)
            .comparisons(vec![comparable, zero_control, not_comparable])
            .groups(vec![])
            .min_measured_families(15)
            .max_unmeasured_share(0.05)
            .report(
                ExecutionDurationReport::builder()
                    .as_of_epoch_s(1000)
                    .complete_active(no_samples(DurationMetric::CompleteActive))
                    .wall(no_samples(DurationMetric::RawWall))
                    .censored_age(no_samples(DurationMetric::CensoredAge))
                    .sample_unit(DurationSampleUnit::Execution)
                    .window_basis(DurationWindowBasis::ExecutionFirstStart)
                    .build(),
            )
            .exclusions(vec![
                ExperimentCohortExclusion::builder()
                    .reason("family_mixed_or_unknown_arm".to_owned())
                    .families(4)
                    .executions(9)
                    .build(),
            ])
            .build(),
    );
    let lines = experiment_outcome_lines(&report, &resolve_display_tz(true));
    let delta_line = |needle: &str| {
        lines
            .iter()
            .find(|line| line.contains("Delta") && line.contains(needle))
            .unwrap_or_else(|| panic!("missing delta {needle}: {lines:#?}"))
            .as_str()
    };
    let comparable = delta_line("raw wall (includes sleep)");
    assert!(comparable.contains("median +10s (+25.0%)"), "{comparable}");
    assert!(comparable.contains("p90 +20s"), "{comparable}");
    assert!(comparable.contains("mean -5s"), "{comparable}");
    assert!(
        comparable.contains("measured families treatment/control 18/20"),
        "{comparable}"
    );
    let zero = delta_line("complete active (raw)");
    assert!(zero.contains("median +10s (unknown (zero control median))"), "{zero}");
    assert!(zero.contains("p90 0s"), "{zero}");
    let refused = delta_line("wall excluding sleep");
    assert!(
        refused.contains("claude | ci_fix_revision | task_implementation | wall excluding sleep: not comparable: treatment has 3 measured families; need 15"),
        "{refused}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("Cohort exclusion family_mixed_or_unknown_arm: 4 families, 9 executions")),
        "{lines:#?}"
    );
}

fn measurement(runs_total: u32, runs_measured: u32, total_tokens: i64) -> CostMeasurement {
    CostMeasurement::builder()
        .agent_active_ms(0)
        .estimated_usd_partial(false)
        .runs_measured(runs_measured)
        .runs_total(runs_total)
        .runs_unmeasured(runs_total - runs_measured)
        .runs_zero(0)
        .total_tokens(total_tokens)
        .maybe_input_tokens((runs_measured > 0).then_some(total_tokens))
        .build()
}

fn outcome_metrics(families: u64, merged: u64, tokens: Option<f64>) -> boss_protocol::FamilyOutcomeMetrics {
    boss_protocol::FamilyOutcomeMetrics::builder()
        .families(families)
        .merged_families(merged)
        .maybe_merge_rate((families > 0).then(|| merged as f64 / families as f64))
        .ci_observed_families(families)
        .first_attempt_ci_passes(families / 2)
        .ci_fix_loops(families)
        .revisions_before_merge(0)
        .revisions(families * 2)
        .review_batches(0)
        .review_findings(0)
        .post_merge_followups(0)
        .merged_cost(measurement(0, 0, 0))
        .maybe_first_attempt_ci_pass_rate((families > 0).then_some(0.5))
        .maybe_ci_fix_loops_per_family((families > 0).then_some(1.0))
        .maybe_median_ci_fix_loops_per_family((families > 0).then_some(1.0))
        .maybe_median_time_to_merge_secs((merged > 0).then_some(900.0))
        .maybe_median_time_to_ready_secs((families > 0).then_some(600.0))
        .maybe_revisions_per_family((families > 0).then_some(2.0))
        .maybe_revisions_per_merged_pr((merged > 0).then_some(1.5))
        .maybe_tokens_per_merged_family(tokens)
        .maybe_median_tokens_per_merged_family(tokens.map(|tokens| tokens / 2.0))
        .maybe_trimmed_mean_tokens_per_merged_family(tokens.map(|tokens| tokens * 0.75))
        .stage_tokens(
            tokens
                .map(|tokens| {
                    vec![
                        boss_protocol::StageTokens::builder()
                            .stage("filed_work")
                            .total_tokens(tokens as u64)
                            .mean_tokens_per_merged_family(tokens)
                            .median_tokens_per_merged_family(tokens / 2.0)
                            .build(),
                    ]
                })
                .unwrap_or_default(),
        )
        .merged_families_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .maybe_output_tokens_per_merged_family(tokens.map(|t| (t * 0.05).round()))
        .merged_families_output_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .maybe_cache_read_tokens_per_merged_family(tokens.map(|t| (t * 0.80).round()))
        .merged_families_cache_read_tokens_unmeasured(if tokens.is_none() { merged } else { 0 })
        .build()
}

fn experiment_report(experiment: Option<&str>, master: bool) -> boss_protocol::ExperimentOutcomesReport {
    let entry = |key: &str, state: &str| {
        boss_protocol::ExperimentListEntry::builder()
            .key(key)
            .state(state)
            .splits(true)
    };
    boss_protocol::ExperimentOutcomesReport {
        master_switch_on: master,
        experiments: vec![
            entry("batched_search", "split").lane("worker_prompt").build(),
            entry("delta_rereview", "waiting")
                .lane("pre_merge_review")
                .requires(vec!["prereq_flag".into()])
                .waiting_on(vec!["prereq_flag".into()])
                .build(),
            entry("slim_worker_brief", "held")
                .lane("worker_prompt")
                .held_by("batched_search")
                .build(),
            entry("min_review_changed_lines", "off").build(),
        ],
        finished_experiments: Vec::new(),
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .maybe_experiment(experiment.map(str::to_owned))
            .arms(vec![boss_protocol::ArmOutcomes {
                arm: if experiment.is_some() { "treatment" } else { "all" }.to_owned(),
                outcomes: outcome_metrics(10, 4, Some(1_234_567.0)),
                by_driver: vec![
                    boss_protocol::DriverOutcomes {
                        driver: "claude".to_owned(),
                        outcomes: outcome_metrics(6, 2, Some(100.0)),
                    },
                    boss_protocol::DriverOutcomes {
                        driver: "codex".to_owned(),
                        outcomes: outcome_metrics(4, 2, None),
                    },
                ],
                quota_share: Vec::new(),
                kiro_quota_share: None,
            }])
            .mixed_families(3)
            .stopped_families(1)
            .not_enrolled_families(5)
            .not_applicable_families(4)
            .not_recorded_families(2)
            .comparable(false)
            .min_comparable_families(15)
            .maybe_not_comparable_reason(
                experiment.map(|_| "treatment has 10 families and control has 0 families; need 15 per arm".to_owned()),
            )
            .pricing_table_as_of("2026-11-27")
            .notes(vec!["A note.".to_owned()])
            .build(),
    }
}

#[test]
fn the_experiment_listing_names_each_state_and_what_it_waits_on() {
    let lines = experiment_outcome_lines(
        &experiment_report(Some("batched_search"), true),
        &resolve_display_tz(true),
    )
    .join("\n");
    assert!(lines.contains("`token_experiments` is on"), "{lines}");
    assert!(
        lines.contains("batched_search") && lines.contains("split  (lane worker_prompt, splits)"),
        "{lines}"
    );
    assert!(lines.contains("waiting on prereq_flag"), "{lines}");
    assert!(lines.contains("held by batched_search"), "{lines}");
    assert!(
        lines.contains("min_review_changed_lines  off  (no lane, splits)"),
        "{lines}"
    );
}

#[test]
fn a_switched_off_master_is_said_before_anything_else_is() {
    let lines = experiment_outcome_lines(&experiment_report(None, false), &resolve_display_tz(true));
    assert!(lines[0].contains("is off: every experiment is off"), "{}", lines[0]);
}

#[test]
fn an_experiment_prints_each_arm_by_driver_and_what_was_left_out() {
    let lines = experiment_outcome_lines(
        &experiment_report(Some("batched_search"), true),
        &resolve_display_tz(true),
    );
    let text = lines.join("\n");
    assert!(text.contains("Outcomes of batched_search:"), "{text}");
    assert!(
        text.contains(
            "Estimated cost is API-equivalent list price from the engine pricing table (as of 2026-11-27), not billing."
        ),
        "{text}"
    );
    assert!(text.contains("treatment: 10 families, 4 merged (40.0%)"), "{text}");
    assert!(
        text.contains("estimated cost/merged family unknown (median unknown, trimmed mean unknown) [ESTIMATE, API list price as of 2026-11-27, not billing]"),
        "{text}"
    );
    assert!(
        text.contains("first CI passes 5/10 (50.0%); CI-fix loops/family 1.00 (median 1.00); median time to merge 15m; median time to ready 10m; revisions/family 2.00; revisions/merged PR 1.50"),
        "{text}"
    );
    assert!(text.contains("tokens/merged family 1,234,567"), "{text}");
    assert!(text.contains("(median 617,284, trimmed mean 925,925)"), "{text}");
    assert!(text.contains("output 61,728"), "{text}");
    assert!(text.contains("cache-read 987,654"), "{text}");
    assert!(
        text.contains("tokens/merged family by stage: filed_work 1,234,567 (median 617,284)"),
        "{text}"
    );
    assert!(text.contains("first launch on claude: 6 families"), "{text}");
    assert!(
        text.contains("Not comparable: treatment has 10 families and control has 0 families; need 15 per arm."),
        "{text}"
    );
    assert!(
        text.contains(
            "Left out: 3 mixed families, 1 stopped family, 5 not enrolled, 4 not applicable, 2 not recorded."
        ),
        "{text}"
    );
    // A family count with nothing to divide by is unknown, never 0.00.
    assert!(text.contains("review batches/PR unknown"), "{text}");
    // Merged families with no measured cost say so beside the figure.
    assert!(
        text.contains("tokens/merged family unknown (2 merged unmeasured)"),
        "{text}"
    );
    assert!(text.contains("output unknown (2 merged unmeasured)"), "{text}");
    assert!(text.contains("cache-read unknown (2 merged unmeasured)"), "{text}");
}

#[test]
fn a_comparable_experiment_prints_window_and_treatment_minus_control_deltas() {
    let mut report = experiment_report(Some("batched_search"), true);
    report.outcomes.since_epoch_s = Some(1_790_035_200);
    report.outcomes.until_epoch_s = Some(1_790_121_600);
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.primary_stage = Some("filed_work".to_owned());
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .merge_rate(0.125)
            .first_attempt_ci_pass_rate(-0.05)
            .ci_fix_loops_per_family(-0.5)
            .median_ci_fix_loops_per_family(-1.0)
            .median_time_to_merge_secs(-400.0)
            .median_time_to_ready_secs(-300.0)
            .revisions_per_family(-0.25)
            .revisions_per_merged_pr(-0.5)
            .review_batches_per_pr(0.0)
            .review_findings_per_pr(-1.25)
            .review_findings_per_review(-0.5)
            .post_merge_followups_per_merged_pr(-0.1)
            .tokens_per_merged_family(-250_000.0)
            .median_tokens_per_merged_family(-300_000.0)
            .trimmed_mean_tokens_per_merged_family(-280_000.0)
            .output_tokens_per_merged_family(-15_000.0)
            .cache_read_tokens_per_merged_family(-210_000.0)
            .estimated_usd_per_merged_family(4.0)
            .median_estimated_usd_per_merged_family(3.5)
            .stage_tokens(vec![
                boss_protocol::StageTokensDelta {
                    stage: "filed_work".to_owned(),
                    mean_tokens_per_merged_family: Some(-200_000.0),
                    median_tokens_per_merged_family: Some(-250_000.0),
                    mean_estimated_usd_per_merged_family: Some(-2.0),
                    median_estimated_usd_per_merged_family: Some(-1.5),
                },
                boss_protocol::StageTokensDelta {
                    stage: "pre_merge_review".to_owned(),
                    mean_tokens_per_merged_family: Some(-50_000.0),
                    median_tokens_per_merged_family: None,
                    mean_estimated_usd_per_merged_family: Some(6.0),
                    median_estimated_usd_per_merged_family: None,
                },
            ])
            .build(),
    );
    report.outcomes.by_driver = vec![
        boss_protocol::DriverComparison {
            driver: "claude".to_owned(),
            comparable: true,
            not_comparable_reason: None,
            deltas: Some(
                boss_protocol::ExperimentOutcomeDeltas::builder()
                    .merge_rate(0.10)
                    .tokens_per_merged_family(-100_000.0)
                    .estimated_usd_per_merged_family(-0.40)
                    .build(),
            ),
            estimated_usd_not_comparable_reason: None,
        },
        boss_protocol::DriverComparison {
            driver: "codex".to_owned(),
            comparable: false,
            not_comparable_reason: Some("control has 2 families; need 15".to_owned()),
            deltas: None,
            estimated_usd_not_comparable_reason: None,
        },
    ];
    report.outcomes.applicable_drivers = vec!["claude".to_owned(), "codex".to_owned()];
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Applicable drivers: claude, codex"), "{text}");
    assert!(text.contains("Window:"), "{text}");
    assert!(
        text.contains(
            "Delta (treatment - control): estimated cost/merged family +$4.00 (median +$3.50, trimmed mean unknown); merge rate +12.5pp; first CI -5.0pp; CI-fix loops/family -0.50 (median -1.00); median time to merge -6m 40s; median time to ready -5m; revisions/family -0.25; revisions/merged PR -0.50; review batches/PR +0.00; findings/PR -1.25; findings/review -0.50; post-merge follow-ups/merged PR -0.10"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "Delta tokens/merged family (treatment - control): -250,000 (median -300,000, trimmed mean -280,000); input unknown; output -15,000; cache-creation unknown; cache-read -210,000"
        ),
        "{text}"
    );
    // The experiment's own stage leads, ahead of the whole-family deltas, and
    // prints its own stage-scoped cost delta (-$2.00) rather than the
    // whole-family delta (+$4.00).
    let primary = text
        .find("Primary stage filed_work (treatment - control): estimated cost/merged family -$2.00 (median -$1.50); tokens/merged family -200,000 (median -250,000)")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(primary < text.find("Delta (treatment - control)").unwrap(), "{text}");
    assert!(
        text.contains(
            "Delta by stage, tokens/merged family: filed_work -200,000 (median -250,000); pre_merge_review -50,000 (median unknown)"
        ),
        "{text}"
    );
    assert!(
        text.contains("first launch on claude: Delta (treatment - control): estimated cost/merged family -$0.40"),
        "{text}"
    );
    assert!(text.contains("Stratified deltas by first-launch driver (treatment - control):"));
    assert!(
        text.contains("first launch on codex: Not comparable: control has 2 families; need 15."),
        "{text}"
    );
}

#[test]
fn reached_stage_prints_cohort_qualifying_counts_and_affected_stage_run_stats() {
    let mut report = experiment_report(Some("ci_fix_standard_tier"), true);
    report.outcomes.primary_stage = Some("ci_fix_revision".to_owned());
    report.outcomes.run_predicate_label = Some("CI-fix revision with no failing check attached".to_owned());
    report.outcomes.reached_stage = true;
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.arms[0].outcomes.families = 18;
    report.outcomes.arms[0].outcomes.enrolled_families = Some(42);
    report.outcomes.arms[0].outcomes.qualifying_families = Some(18);
    report.outcomes.arms[0].outcomes.affected_stage_runs = Some(
        boss_protocol::AffectedStageRunStats::builder()
            .stage("ci_fix_revision")
            .predicate_label("CI-fix revision with no failing check attached")
            .runs(27)
            .runs_measured(25)
            .runs_unmeasured(2)
            .mean_tokens_per_run(400_000.0)
            .median_tokens_per_run(350_000.0)
            .runs_per_qualifying_family(1.5)
            .build(),
    );
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .affected_stage_runs(
                boss_protocol::AffectedStageRunDeltas::builder()
                    .mean_tokens_per_run(-150_000.0)
                    .median_tokens_per_run(-120_000.0)
                    .runs_per_qualifying_family(-0.25)
                    .build(),
            )
            .build(),
    );
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Cohort: families that reached ci_fix_revision"), "{text}");
    assert!(text.contains("treatment: 18 of 42 enrolled families"), "{text}");
    assert!(
        text.contains("affected stage ci_fix_revision (CI-fix revision with no failing check attached) runs: 27 (25/27 measured); estimated cost/run unknown (median unknown); mean tokens/run 400,000; median tokens/run 350,000; runs/qualifying family 1.50"),
        "{text}"
    );
    assert!(
        text.contains("Primary stage ci_fix_revision per run (treatment - control): estimated cost/run unknown (median unknown); mean tokens/run -150,000; median tokens/run -120,000; runs/qualifying family -0.25"),
        "{text}"
    );
    // Current engines omit `predicate_label` on stage-wide AffectedStageRunStats;
    // when the experiment has a run predicate, label the line as primary stage
    // rather than claiming every stage run is affected.
    report.outcomes.arms[0]
        .outcomes
        .affected_stage_runs
        .as_mut()
        .unwrap()
        .predicate_label = None;
    let stage_wide_text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        stage_wide_text.contains(
            "primary stage ci_fix_revision runs: 27 (25/27 measured); estimated cost/run unknown (median unknown); mean tokens/run 400,000; median tokens/run 350,000; runs/qualifying family 1.50"
        ),
        "{stage_wide_text}"
    );
    assert!(
        !stage_wide_text.contains("affected stage ci_fix_revision runs:"),
        "{stage_wide_text}"
    );
}

#[test]
fn the_all_families_figure_has_no_exclusion_or_comparability_line() {
    let text = experiment_outcome_lines(&experiment_report(None, true), &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Outcomes of every PR family:"), "{text}");
    assert!(text.contains("  all: 10 families"), "{text}");
    assert!(!text.contains("Left out"), "{text}");
    assert!(!text.contains("Not comparable"), "{text}");
    assert!(!text.contains("Delta"), "{text}");
}

#[test]
fn resolve_optional_window_handles_all_time_one_sided_and_rejects_reversed() {
    assert_eq!(resolve_optional_window(None, None).unwrap(), (None, None));
    let (since, until) = resolve_optional_window(Some("2026-07-01T00:00:00Z"), None).unwrap();
    assert!(since.is_some());
    assert_eq!(until, None);
    let (since, until) = resolve_optional_window(None, Some("2026-07-02T00:00:00Z")).unwrap();
    assert_eq!(since, None);
    assert!(until.is_some());
    let err = resolve_optional_window(Some("2026-07-02T00:00:00Z"), Some("2026-07-01T00:00:00Z")).unwrap_err();
    assert!(err.to_string().contains("--until must be after --since"), "{err:?}");
}

#[test]
fn cost_experiment_args_parse_optional_key_window_and_reached_stage_flags() {
    use clap::Parser;
    #[derive(Parser)]
    struct Exp {
        #[command(flatten)]
        args: CostExperimentArgs,
    }
    let bare = Exp::try_parse_from(["experiment"]).unwrap().args;
    assert_eq!(bare.key, None);
    assert_eq!(bare.since, None);
    assert_eq!(bare.until, None);
    assert!(!bare.utc);
    assert!(!bare.reached_stage);

    let full = Exp::try_parse_from([
        "experiment",
        "ci_fix_standard_tier",
        "--since",
        "7d",
        "--until",
        "1d",
        "--utc",
        "--reached-stage",
    ])
    .unwrap()
    .args;
    assert_eq!(full.key.as_deref(), Some("ci_fix_standard_tier"));
    assert_eq!(full.since.as_deref(), Some("7d"));
    assert_eq!(full.until.as_deref(), Some("1d"));
    assert!(full.utc);
    assert!(full.reached_stage);
}

#[test]
fn family_outcome_line_labels_ci_fix_rates_and_counters_distinctly() {
    let mut metrics = outcome_metrics(10, 4, Some(1_234_567.0));
    metrics.tokens_per_ci_fix_run = Some(412_345.4);
    metrics.median_ci_fix_wall_secs = Some(245.0);
    metrics.next_ci_green_rate = Some(0.75);
    metrics.ci_fix_bandaid_rate = Some(0.125);
    metrics.ci_fix_attempts = 12;
    metrics.ci_fix_unobserved = 2;
    metrics.ci_fix_bandaid_measured = 8;
    metrics.ci_fix_bandaid_unavailable = 1;
    metrics.ci_fix_retriggers = 3;
    metrics.ci_fix_rebases = 4;
    metrics.ci_fix_no_push = 5;
    metrics.ci_fix_fallbacks = 6;

    let line = family_outcome_line("treatment", &metrics, false, None, None);
    let expected_suffix = concat!(
        "tokens/CI-fix run 412,345; ",
        "median CI-fix wall 4m 5s; ",
        "next-CI green 75.0%; ",
        "band-aid 12.5%; ",
        "CI-fix attempts 12; ",
        "CI-fix unobserved 2; ",
        "band-aid measured 8; ",
        "band-aid unavailable 1; ",
        "CI-fix retriggers 3; ",
        "CI-fix rebases 4; ",
        "CI-fix no-push 5; ",
        "CI-fix fallbacks 6",
    );
    assert!(
        line.ends_with(expected_suffix),
        "expected line to end with:\n  {expected_suffix}\ngot:\n  {line}"
    );
    assert_eq!(
        line.matches("tokens/CI-fix run ").count(),
        1,
        "label must not repeat: {line}"
    );
}

fn priced_staged_run(
    stage: &str,
    model: &str,
    input: i64,
    output: i64,
    cache_creation: i64,
    cache_read: i64,
) -> boss_engine::cost_report::CostRunRecord {
    boss_engine::cost_report::CostRunRecord::builder()
        .run_id(format!("{stage}-{model}"))
        .execution_id("execution")
        .work_item_id("item")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(1)
        .driver("claude")
        .model(model)
        .pipeline_stage(stage)
        .input_tokens(input)
        .output_tokens(output)
        .cache_creation_tokens(cache_creation)
        .cache_read_tokens(cache_read)
        .build()
}

/// Engine-built `terse_worker_output_instructions` fold (15 identical
/// merged families per arm) formatted by the CLI. Explicit assumption:
/// only total, output and cache-read means are known, so remaining tokens
/// are `input_tokens` with `cache_creation_tokens = 0` at Claude Sonnet
/// list rates.
fn terse_worker_engine_report() -> boss_protocol::ExperimentOutcomesReport {
    use boss_engine::cost_report::outcomes::{
        ExperimentOutcomesOptions, FamilyOutcomeRecord, MIN_COMPARABLE_FAMILIES_PER_ARM, RecordedLaunchArm,
        build_experiment_outcomes_with_options,
    };
    let mut families = Vec::new();
    for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
        families.push(
            FamilyOutcomeRecord::builder()
                .family_root("root")
                .launch_arms(vec![RecordedLaunchArm::Arm("treatment".to_owned())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(vec![priced_staged_run(
                    "filed_work",
                    "claude-sonnet-5-5",
                    990_000,
                    110_000,
                    0,
                    19_500_000,
                )])
                .build(),
        );
        families.push(
            FamilyOutcomeRecord::builder()
                .family_root("root")
                .launch_arms(vec![RecordedLaunchArm::Arm("control".to_owned())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(vec![priced_staged_run(
                    "filed_work",
                    "claude-sonnet-5-5",
                    896_000,
                    104_000,
                    0,
                    18_300_000,
                )])
                .build(),
        );
    }
    let outcomes = build_experiment_outcomes_with_options(
        &families,
        &ExperimentOutcomesOptions {
            experiment: Some("terse_worker_output_instructions"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        },
    );
    boss_protocol::ExperimentOutcomesReport {
        master_switch_on: true,
        experiments: vec![],
        finished_experiments: Vec::new(),
        outcomes,
    }
}

/// Feeds the engine-built terse-worker fold into the CLI formatter and
/// pins both the exact pre-change (base-commit) token-first readout and
/// the cost-first after text. Families are identical per arm, so median
/// equals mean (`$5.03` / `$4.66`, not invented distinct medians).
#[test]
fn cost_first_readout_leads_with_estimated_cost_before_tokens() {
    let report = terse_worker_engine_report();
    let after = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    let before = token_first_readout_lines(&report).join("\n");

    let expected_before = [
        "  treatment: 15 families (15 reached filed_work), 15 merged (100.0%); first CI passes 0/0 (—); CI-fix loops/family 0.00 (median 0.00); median time to merge unknown; median time to ready unknown; revisions/family 0.00; revisions/merged PR 0.00; review batches/PR 0.00; findings/PR 0.00; findings/review unknown; post-merge follow-ups/merged PR 0.00; tokens/merged family 20,600,000 (median 20,600,000, trimmed mean 20,600,000); output tokens/merged family 110,000; cache-read tokens/merged family 19,500,000; tokens/CI-fix run unknown; median CI-fix wall unknown; next-CI green —; band-aid —; CI-fix attempts 0; CI-fix unobserved 0; band-aid measured 0; band-aid unavailable 0; CI-fix retriggers 0; CI-fix rebases 0; CI-fix no-push 0; CI-fix fallbacks 0",
        "    affected stage filed_work runs: 15; mean tokens/run 20,600,000; median tokens/run 20,600,000; runs/qualifying family 1.00",
        "    tokens/merged family by stage: filed_work 20,600,000 (median 20,600,000)",
        "  control: 15 families (15 reached filed_work), 15 merged (100.0%); first CI passes 0/0 (—); CI-fix loops/family 0.00 (median 0.00); median time to merge unknown; median time to ready unknown; revisions/family 0.00; revisions/merged PR 0.00; review batches/PR 0.00; findings/PR 0.00; findings/review unknown; post-merge follow-ups/merged PR 0.00; tokens/merged family 19,300,000 (median 19,300,000, trimmed mean 19,300,000); output tokens/merged family 104,000; cache-read tokens/merged family 18,300,000; tokens/CI-fix run unknown; median CI-fix wall unknown; next-CI green —; band-aid —; CI-fix attempts 0; CI-fix unobserved 0; band-aid measured 0; band-aid unavailable 0; CI-fix retriggers 0; CI-fix rebases 0; CI-fix no-push 0; CI-fix fallbacks 0",
        "    affected stage filed_work runs: 15; mean tokens/run 19,300,000; median tokens/run 19,300,000; runs/qualifying family 1.00",
        "    tokens/merged family by stage: filed_work 19,300,000 (median 19,300,000)",
        "  Primary stage filed_work (treatment - control): tokens/merged family +1,300,000 (median +1,300,000)",
        "  Affected stage filed_work per run (treatment - control): mean tokens/run +1,300,000; median tokens/run +1,300,000; runs/qualifying family +0.00",
        "  Delta (treatment - control): merge rate +0.0pp; first CI unknown; CI-fix loops/family +0.00 (median +0.00); median time to merge unknown; median time to ready unknown; revisions/family +0.00; revisions/merged PR +0.00; review batches/PR +0.00; findings/PR +0.00; findings/review unknown; post-merge follow-ups/merged PR +0.00; tokens/merged family +1,300,000 (median +1,300,000, trimmed mean +1,300,000); output tokens/merged family +6,000; cache-read tokens/merged family +1,200,000; tokens/CI-fix run unknown; median CI-fix wall unknown; next-CI green unknown; band-aid unknown",
        "  Delta by stage, tokens/merged family: filed_work +1,300,000 (median +1,300,000)",
    ]
    .join("\n");
    assert_eq!(before, expected_before);
    assert!(
        !before.contains("estimated cost"),
        "pre-change readout must not mention cost:\n{before}"
    );
    assert!(
        !before.contains("input ")
            && !before.contains("cache-creation ")
            && !before.contains("Delta tokens/merged family"),
        "pre-change readout must not include post-change token-class lines:\n{before}"
    );

    let cost_line = after
        .find("estimated cost/merged family $5.03 (median $5.03, trimmed mean $5.03)")
        .unwrap_or_else(|| panic!("treatment cost missing:\n{after}"));
    let tokens_line = after
        .find("tokens/merged family 20,600,000 (median 20,600,000, trimmed mean 20,600,000); input 990,000; output 110,000; cache-creation 0; cache-read 19,500,000")
        .unwrap_or_else(|| panic!("treatment tokens missing:\n{after}"));
    assert!(cost_line < tokens_line, "cost must lead tokens:\n{after}");
    assert!(
        after.contains("control:")
            && after.contains("estimated cost/merged family $4.66 (median $4.66, trimmed mean $4.66)"),
        "{after}"
    );
    let delta_cost = after
        .find("Delta (treatment - control): estimated cost/merged family +$0.37 (median +$0.37, trimmed mean +$0.37)")
        .unwrap_or_else(|| panic!("cost delta missing:\n{after}"));
    let delta_tokens = after
        .find("Delta tokens/merged family (treatment - control): +1,300,000 (median +1,300,000, trimmed mean +1,300,000); input +94,000; output +6,000; cache-creation 0; cache-read +1,200,000")
        .unwrap_or_else(|| panic!("token delta missing:\n{after}"));
    assert!(delta_cost < delta_tokens, "cost delta must lead token delta:\n{after}");
    assert!(
        after.contains(
            "Primary stage filed_work (treatment - control): estimated cost/merged family +$0.37 (median +$0.37); tokens/merged family +1,300,000 (median +1,300,000)"
        ),
        "{after}"
    );
    assert!(
        after.contains(
            "Affected stage filed_work per run (treatment - control): estimated cost/run +$0.37 (median +$0.37); mean tokens/run +1,300,000; median tokens/run +1,300,000; runs/qualifying family +0.00"
        ),
        "{after}"
    );
    assert!(
        after.contains(&format!(
            "[ESTIMATE, API list price as of {}, not billing]",
            boss_engine::cost_pricing::PRICING_TABLE_AS_OF
        )),
        "{after}"
    );
}

#[test]
fn cost_delta_not_comparable_is_printed_when_unpriced_share_is_high() {
    let mut report = experiment_report(Some("batched_search"), true);
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.estimated_usd_not_comparable_reason =
        Some("treatment has 2/20 unpriced runs (10%); need at most 5% unpriced per arm".to_owned());
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .merge_rate(0.1)
            .build(),
    );
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains(
            "Cost delta not comparable: treatment has 2/20 unpriced runs (10%); need at most 5% unpriced per arm."
        ),
        "{text}"
    );
}

#[test]
fn affected_stage_cost_delta_not_comparable_is_printed_separately() {
    let mut report = experiment_report(Some("post_merge_review_slim"), true);
    report.outcomes.primary_stage = Some("post_merge_review".to_owned());
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .estimated_usd_per_merged_family(-0.50)
            .affected_stage_runs(
                boss_protocol::AffectedStageRunDeltas::builder()
                    .mean_tokens_per_run(-100_000.0)
                    .estimated_usd_not_comparable_reason(
                        "treatment has 9/10 unpriced affected-stage runs (90%); need at most 5% unpriced per arm",
                    )
                    .build(),
            )
            .build(),
    );
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains(
            "Affected stage post_merge_review cost delta not comparable: treatment has 9/10 unpriced affected-stage runs (90%); need at most 5% unpriced per arm."
        ),
        "{text}"
    );
}

#[test]
fn per_driver_affected_stage_run_deltas_and_pricing_gate_are_printed() {
    let mut report = experiment_report(Some("ci_fix_standard_tier"), true);
    report.outcomes.primary_stage = Some("ci_fix_revision".to_owned());
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .estimated_usd_per_merged_family(-0.50)
            .affected_stage_runs(
                boss_protocol::AffectedStageRunDeltas::builder()
                    .mean_estimated_usd_per_run(-0.40)
                    .median_estimated_usd_per_run(-0.35)
                    .mean_tokens_per_run(-100_000.0)
                    .median_tokens_per_run(-90_000.0)
                    .runs_per_qualifying_family(-0.25)
                    .build(),
            )
            .build(),
    );
    report.outcomes.by_driver = vec![
        boss_protocol::DriverComparison {
            driver: "claude".to_owned(),
            comparable: true,
            not_comparable_reason: None,
            estimated_usd_not_comparable_reason: None,
            deltas: Some(
                boss_protocol::ExperimentOutcomeDeltas::builder()
                    .estimated_usd_per_merged_family(-1.10)
                    .affected_stage_runs(
                        boss_protocol::AffectedStageRunDeltas::builder()
                            .mean_estimated_usd_per_run(-1.20)
                            .median_estimated_usd_per_run(-1.10)
                            .mean_tokens_per_run(-250_000.0)
                            .median_tokens_per_run(-200_000.0)
                            .runs_per_qualifying_family(-0.50)
                            .build(),
                    )
                    .build(),
            ),
        },
        boss_protocol::DriverComparison {
            driver: "codex".to_owned(),
            comparable: true,
            not_comparable_reason: None,
            estimated_usd_not_comparable_reason: None,
            deltas: Some(
                boss_protocol::ExperimentOutcomeDeltas::builder()
                    .estimated_usd_per_merged_family(0.25)
                    .affected_stage_runs(
                        boss_protocol::AffectedStageRunDeltas::builder()
                            .mean_tokens_per_run(120_000.0)
                            .median_tokens_per_run(100_000.0)
                            .runs_per_qualifying_family(0.10)
                            .estimated_usd_not_comparable_reason(
                                "treatment has 3/15 unpriced affected-stage runs (20%); need at most 5% unpriced per arm",
                            )
                            .build(),
                    )
                    .build(),
            ),
        },
    ];

    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains(
            "  Affected stage ci_fix_revision per run (treatment - control): estimated cost/run -$0.40 (median -$0.35); mean tokens/run -100,000; median tokens/run -90,000; runs/qualifying family -0.25"
        ),
        "overall affected-stage per-run delta missing:\n{text}"
    );
    assert!(
        text.contains(
            "    first launch on claude: Affected stage ci_fix_revision per run (treatment - control): estimated cost/run -$1.20 (median -$1.10); mean tokens/run -250,000; median tokens/run -200,000; runs/qualifying family -0.50"
        ),
        "claude affected-stage per-run delta missing:\n{text}"
    );
    assert!(
        text.contains(
            "    first launch on codex: Affected stage ci_fix_revision per run (treatment - control): estimated cost/run unknown (median unknown); mean tokens/run +120,000; median tokens/run +100,000; runs/qualifying family +0.10"
        ),
        "codex affected-stage per-run delta missing:\n{text}"
    );
    assert!(
        text.contains(
            "    first launch on codex: Affected stage ci_fix_revision cost delta not comparable: treatment has 3/15 unpriced affected-stage runs (20%); need at most 5% unpriced per arm."
        ),
        "codex affected-stage cost not-comparable reason missing:\n{text}"
    );
    assert!(
        !text.contains("\n  Affected stage ci_fix_revision cost delta not comparable:"),
        "overall affected-stage cost should remain comparable:\n{text}"
    );
    assert!(
        !text.contains("first launch on claude: Affected stage ci_fix_revision cost delta not comparable:"),
        "claude affected-stage cost should remain comparable:\n{text}"
    );
}

#[test]
fn post_merge_review_sonnet_readout_prints_stage_cost_findings_and_followup_dispositions() {
    let mut report = experiment_report(Some("post_merge_review_sonnet"), true);
    report.experiments.clear();
    report
        .outcomes
        .notes
        .push("`post_merge_review_sonnet` was adopted on 2026-12-15.".to_owned());
    report.outcomes.primary_stage = Some("post_merge_review".to_owned());
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    let arm = &mut report.outcomes.arms[0].outcomes;
    arm.post_merge_reviews = 10;
    arm.post_merge_findings = 15;
    arm.post_merge_findings_per_review = Some(1.5);
    arm.post_merge_followups = 6;
    arm.post_merge_followups_per_merged_pr = Some(1.5);
    arm.post_merge_followups_confirmed = 3;
    arm.post_merge_followups_rejected = 2;
    arm.post_merge_followups_confirmed_per_merged_pr = Some(0.75);
    arm.post_merge_followups_rejected_per_merged_pr = Some(0.50);
    arm.escapes = Some(
        boss_protocol::EscapeOutcomes::builder()
            .post_merge_reviewed_families(8)
            .post_merge_high_families(2)
            .post_merge_high_findings(3)
            .post_merge_high_family_rate(0.25)
            .followup_observed_families(4)
            .followup_revert_families(1)
            .followup_revert_rate(0.25)
            .followup_ci_repair_families(3)
            .followup_ci_repair_rate(0.75)
            .followup_unmeasured_families(6)
            .build(),
    );
    arm.affected_stage_runs = Some(
        boss_protocol::AffectedStageRunStats::builder()
            .stage("post_merge_review")
            .runs(10)
            .runs_measured(10)
            .runs_unmeasured(0)
            .mean_tokens_per_run(800_000.0)
            .median_tokens_per_run(750_000.0)
            .runs_per_qualifying_family(1.0)
            .runs_priced(10)
            .runs_unpriced(0)
            .mean_estimated_usd_per_run(0.95)
            .median_estimated_usd_per_run(0.90)
            .build(),
    );
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .post_merge_followups_per_merged_pr(-0.10)
            .post_merge_findings_per_review(-0.25)
            .post_merge_followups_confirmed_per_merged_pr(-0.05)
            .post_merge_followups_rejected_per_merged_pr(0.10)
            .escapes(
                boss_protocol::EscapeOutcomeDeltas::builder()
                    .post_merge_high_family_rate(0.05)
                    .build(),
            )
            .affected_stage_runs(
                boss_protocol::AffectedStageRunDeltas::builder()
                    .mean_estimated_usd_per_run(-1.65)
                    .median_estimated_usd_per_run(-1.60)
                    .mean_tokens_per_run(-50_000.0)
                    .median_tokens_per_run(-40_000.0)
                    .runs_per_qualifying_family(0.0)
                    .build(),
            )
            .build(),
    );

    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains("`post_merge_review_sonnet` was adopted on 2026-12-15."),
        "{text}"
    );
    assert!(
        text.contains(
            "affected stage post_merge_review runs: 10; estimated cost/run $0.95 (median $0.90); mean tokens/run 800,000; median tokens/run 750,000; runs/qualifying family 1.00"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "post-merge review quality: 10 reviews, 15 findings (1.50/review); follow-ups 6 (3 confirmed [0.75/merged PR], 2 rejected [0.50/merged PR], 1 open)"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "Post-merge review quality (treatment - control): findings/review -0.25; confirmed follow-ups/merged PR -0.05; rejected follow-ups/merged PR +0.10"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "escapes: post-merge high/critical in 2/8 reviewed families (25.0%), 3 findings; revert on the same files within 7d 1/4 (25.0%); CI repair on the same files within 7d 3/4 (75.0%); 6 unmeasured"
        ),
        "{text}"
    );
    assert!(
        text.contains("Escapes (treatment - control): families with a post-merge high/critical finding +5.0"),
        "{text}"
    );
}

fn quota_arm(
    arm: &str,
    quota_share: Vec<boss_protocol::QuotaShareLine>,
    kiro_quota_share: Option<boss_protocol::KiroQuotaShare>,
) -> boss_protocol::ArmOutcomes {
    boss_protocol::ArmOutcomes {
        arm: arm.to_owned(),
        outcomes: outcome_metrics(15, 15, Some(1_000.0)),
        by_driver: Vec::new(),
        quota_share,
        kiro_quota_share,
    }
}

#[test]
fn quota_share_lines_print_each_allowance_and_never_a_total() {
    let claude_all = boss_protocol::QuotaShareLine::builder()
        .driver("claude")
        .covers_all_models(true)
        .limit_id("weekly:all")
        .limit_label("Current week (all models)")
        .percent_per_merged_family(1.23)
        .standard_error(0.04)
        .fitted_at_epoch_s(1_800_000_000)
        .r_squared(0.91)
        .active_blocks(40)
        .excluded_classes(vec!["cache_creation".into()])
        .build();
    let claude_sonnet = boss_protocol::QuotaShareLine::builder()
        .driver("claude")
        .limit_id("weekly:sonnet")
        .limit_label("Current week (Sonnet)")
        .percent_per_merged_family(2.0)
        .standard_error(0.1)
        .fitted_at_epoch_s(1_800_000_000)
        .r_squared(0.91)
        .active_blocks(40)
        .build();
    let agy = boss_protocol::QuotaShareLine::builder()
        .driver("agy")
        .covers_all_models(true)
        .limit_id("agy:week")
        .limit_label("Gemini Models week")
        .percent_per_merged_family(3.0)
        .build();
    let agy_3p = boss_protocol::QuotaShareLine::builder()
        .driver("agy-3p")
        .covers_all_models(true)
        .limit_id("agy-3p:week")
        .limit_label("3p week")
        .percent_per_merged_family(5.0)
        .build();
    let report = boss_protocol::ExperimentOutcomesReport {
        master_switch_on: true,
        experiments: vec![],
        finished_experiments: Vec::new(),
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .experiment("quota_readout")
            .arms(vec![
                quota_arm("treatment", vec![claude_all, claude_sonnet, agy, agy_3p], None),
                quota_arm("control", Vec::new(), None),
            ])
            .comparable(true)
            .min_comparable_families(15)
            .build(),
    };
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains(
            "estimated % of claude weekly quota per merged family (Current week (all models)): 1.23 ± 0.0400; estimate excludes cache_creation  [ESTIMATE"
        ),
        "{text}"
    );
    assert!(
        text.contains("estimated % of claude weekly quota per merged family (Current week (Sonnet)): 2.00"),
        "{text}"
    );
    assert!(
        text.contains("estimated % of agy weekly quota per merged family (Gemini Models week): 3.00"),
        "{text}"
    );
    assert!(
        text.contains("estimated % of agy-3p weekly quota per merged family (3p week): 5.00"),
        "{text}"
    );
    assert!(
        !text.contains("8.00") && !text.contains("9.00") && !text.contains("11.23"),
        "must not print a total across allowances or providers:\n{text}"
    );
}

#[test]
fn quota_share_lines_name_model_groups_and_disambiguate_colliding_labels() {
    let claude_all = boss_protocol::QuotaShareLine::builder()
        .driver("claude")
        .covers_all_models(true)
        .limit_id("weekly:all")
        .limit_label("Current week (all models)")
        .model_group("all models")
        .percent_per_merged_family(1.0)
        .build();
    let claude_sonnet = boss_protocol::QuotaShareLine::builder()
        .driver("claude")
        .limit_id("weekly:sonnet")
        .limit_label("Current week (Sonnet)")
        .model_group("Sonnet")
        .percent_per_merged_family(2.0)
        .build();
    let codex_primary = boss_protocol::QuotaShareLine::builder()
        .driver("codex")
        .limit_id("codex:primary")
        .limit_label("secondary")
        .model_group("codex")
        .percent_per_merged_family(0.5)
        .build();
    let codex_spark = boss_protocol::QuotaShareLine::builder()
        .driver("codex")
        .limit_id("codex-spark:secondary")
        .limit_label("secondary")
        .model_group("codex-spark")
        .percent_per_merged_family(0.25)
        .build();
    let report = boss_protocol::ExperimentOutcomesReport {
        master_switch_on: true,
        experiments: vec![],
        finished_experiments: Vec::new(),
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .experiment("quota_labels")
            .arms(vec![
                quota_arm(
                    "treatment",
                    vec![claude_all, claude_sonnet, codex_primary, codex_spark],
                    None,
                ),
                quota_arm("control", Vec::new(), None),
            ])
            .comparable(true)
            .min_comparable_families(15)
            .quota_share_deltas(vec![
                boss_protocol::QuotaShareDelta::builder()
                    .driver("codex")
                    .limit_id("codex:primary")
                    .limit_label("secondary")
                    .model_group("codex")
                    .percent_per_merged_family(0.25)
                    .build(),
            ])
            .build(),
    };
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains("estimated % of claude weekly quota per merged family (Current week (all models)): 1.00"),
        "{text}"
    );
    assert!(
        !text.contains("model group: all models"),
        "the all-models allowance must not be labelled as model-scoped:\n{text}"
    );
    assert!(
        text.contains(
            "estimated % of claude weekly quota per merged family (Current week (Sonnet)) \
             [model group: Sonnet; weights average over the driver's model mix]: 2.00"
        ),
        "{text}"
    );
    assert!(
        text.contains("estimated % of codex weekly quota per merged family (codex:primary) "),
        "colliding labels must fall back to the limit id:\n{text}"
    );
    assert!(
        text.contains(
            "(codex:primary) [model group: codex; weights average over the driver's model mix] \
             (treatment - control): 0.250"
        ),
        "the delta must carry the same model-group scope:\n{text}"
    );
}

#[test]
fn quota_share_lines_print_not_calibrated_and_kiro_states() {
    let refused = boss_protocol::QuotaShareLine::builder()
        .driver("claude")
        .covers_all_models(true)
        .limit_id("weekly:all")
        .limit_label("Current week (all models)")
        .not_calibrated_reason("too few samples: 3 blocks; 12 needed")
        .build();
    let kiro = boss_protocol::KiroQuotaShare::builder()
        .lower_bound(true)
        .allowance_credits(1_000.0)
        .allowance_source(boss_protocol::KiroAllowanceSource::ProviderReport)
        .percent_per_merged_family(1.5)
        .build();
    let kiro_unset = boss_protocol::KiroQuotaShare::builder().build();
    let report = boss_protocol::ExperimentOutcomesReport {
        master_switch_on: true,
        experiments: vec![],
        finished_experiments: Vec::new(),
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .experiment("quota_gaps")
            .arms(vec![
                quota_arm("treatment", vec![refused.clone()], Some(kiro)),
                quota_arm("control", vec![refused], Some(kiro_unset)),
            ])
            .comparable(true)
            .min_comparable_families(15)
            .quota_share_deltas(vec![
                boss_protocol::QuotaShareDelta::builder()
                    .driver("claude")
                    .covers_all_models(true)
                    .limit_label("Current week (all models)")
                    .not_calibrated_reason("too few samples: 3 blocks; 12 needed")
                    .build(),
            ])
            .kiro_quota_share_delta(
                boss_protocol::KiroQuotaShareDelta::builder()
                    .not_comparable_reason("the treatment arm has Kiro runs without recorded main credits".to_owned())
                    .build(),
            )
            .build(),
    };
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains(
            "estimated % of claude weekly quota per merged family (Current week (all models)): not calibrated (too few samples: 3 blocks; 12 needed)"
        ),
        "{text}"
    );
    assert!(
        !text.contains("not calibrated (too few samples: 3 blocks; 12 needed)") || !text.contains("1.23"),
        "{text}"
    );
    assert!(
        text.contains("% of Kiro credit allowance per merged family: 1.50  (plan total Kiro reported)  [lower bound]"),
        "{text}"
    );
    assert!(
        text.contains("% of Kiro credit allowance per merged family: allowance not set"),
        "{text}"
    );
    assert!(
        text.contains("% of Kiro credit allowance per merged family (treatment - control): the treatment arm has Kiro runs without recorded main credits"),
        "{text}"
    );
}

#[test]
fn an_arm_prints_reviewer_and_revision_tokens_by_review_round() {
    let mut report = experiment_report(Some("single_review_pass"), true);
    report.outcomes.arms[0].outcomes.review_round_tokens = vec![boss_protocol::ReviewRoundTokens {
        round: boss_protocol::ReviewYieldPhase::PreMergeRound1,
        review_tokens: 4_800,
        revision_tokens: 12_000,
        mean_review_tokens_per_merged_family: 1_200.0,
        mean_revision_tokens_per_merged_family: 3_000.0,
    }];
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains("tokens/merged family by review round: pre_merge_round_1 review 1,200, revision 3,000"),
        "{text}"
    );
}

#[test]
fn the_readout_prints_description_local_times_warning_and_verdicts() {
    use boss_protocol::{
        ExperimentMetricEstimate, ExperimentMetricUnit, ExperimentMetricVerdict, ExperimentReadout,
        ExperimentReadoutPopulation, ExperimentTiming,
    };
    let mut report = experiment_report(Some("batched_search"), true);
    report.experiments[0].description = "Batched searches versus one at a time.".to_owned();
    report.outcomes.experiment_description = Some(report.experiments[0].description.clone());
    report.outcomes.timing = Some(
        ExperimentTiming::builder()
            .running(true)
            .switched_on_epoch_s(1_800_000_000)
            .state_changed_in_window(true)
            .build(),
    );
    let estimate = ExperimentMetricEstimate::builder()
        .metric("merge_rate")
        .estimand("share of PR families merged")
        .unit(ExperimentMetricUnit::Proportion)
        .treatment_n(20)
        .control_n(20)
        .treatment(0.9)
        .control(0.5)
        .difference(0.4)
        .interval_low(0.1)
        .interval_high(0.6)
        .verdict(ExperimentMetricVerdict::TreatmentBetter)
        .build();
    let readout = |population| {
        ExperimentReadout::builder()
            .population(population)
            .treatment_families(20)
            .control_families(20)
            .min_per_arm(15)
            .metrics(vec![estimate.clone()])
            .build()
    };
    report.outcomes.readout = Some(readout(ExperimentReadoutPopulation::QualifyingFamilies));
    report.outcomes.whole_family_readout = Some(readout(ExperimentReadoutPopulation::AllFamilies));

    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("Batched searches versus one at a time."), "{text}");
    assert!(text.contains("First launch of this key: unknown"), "{text}");
    assert!(text.contains("rerun with `--since 1800000000`"), "{text}");
    assert!(
        text.contains("+40.0pp [+10.0pp .. +60.0pp]; treatment better"),
        "{text}"
    );
    let qualifying = text.find("qualifying families only").expect("headline table");
    let whole = text.find("whole families").expect("second table");
    assert!(qualifying < whole, "{text}");
}

#[test]
fn family_token_line_reports_token_side_credit_billed_families() {
    let mut metrics = outcome_metrics(1, 1, None);
    metrics.merged_families_tokens_unmeasured = 0;
    metrics.merged_families_tokens_credit_billed = 1;
    metrics.merged_families_cost_unpriced = 1;
    metrics.merged_families_credit_billed = 0;

    let report = boss_protocol::ExperimentOutcomesReport {
        master_switch_on: true,
        experiments: Vec::new(),
        finished_experiments: Vec::new(),
        outcomes: boss_protocol::ExperimentOutcomes::builder()
            .comparable(false)
            .min_comparable_families(15)
            .arms(vec![boss_protocol::ArmOutcomes {
                arm: "all".to_owned(),
                outcomes: metrics,
                by_driver: Vec::new(),
                quota_share: Vec::new(),
                kiro_quota_share: None,
            }])
            .build(),
    };
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(
        text.contains("(1 merged credit-billed, left out)"),
        "expected token-side credit-billed count in token line: {text}"
    );
}

#[test]
fn review_fix_evidence_v1_exposes_primary_stage_review_finding_revision_and_family_metrics() {
    let mut report = experiment_report(Some("review_fix_evidence_v1"), true);
    report.experiments = vec![
        boss_protocol::ExperimentListEntry::builder()
            .key("review_fix_evidence_v1")
            .state("off")
            .splits(true)
            .lane("worker_prompt")
            .primary_stage("review_finding_revision")
            .description(
                "Treatment review-finding revisions start with compact findings anchors, affected diff hunks, and recorded test outcomes pinned to the reviewed commit; control revisions get today's prompt.",
            )
            .build(),
    ];
    report.outcomes.primary_stage = Some("review_finding_revision".to_owned());
    report.outcomes.comparable = true;
    report.outcomes.not_comparable_reason = None;
    report.outcomes.deltas = Some(
        boss_protocol::ExperimentOutcomeDeltas::builder()
            .estimated_usd_per_merged_family(-1.20)
            .median_estimated_usd_per_merged_family(-0.90)
            .tokens_per_merged_family(-450_000.0)
            .median_tokens_per_merged_family(-380_000.0)
            .first_attempt_ci_pass_rate(0.02)
            .median_time_to_ready_secs(-120.0)
            .revisions_per_family(-0.15)
            .review_findings_per_pr(-0.20)
            .stage_tokens(vec![boss_protocol::StageTokensDelta {
                stage: "review_finding_revision".to_owned(),
                mean_tokens_per_merged_family: Some(-400_000.0),
                median_tokens_per_merged_family: Some(-350_000.0),
                mean_estimated_usd_per_merged_family: Some(-1.10),
                median_estimated_usd_per_merged_family: Some(-0.85),
            }])
            .build(),
    );

    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("review_fix_evidence_v1"), "{text}");
    assert!(text.contains("lane worker_prompt"), "{text}");
    assert!(
        text.contains(
            "Primary stage review_finding_revision (treatment - control): estimated cost/merged family -$1.10 (median -$0.85); tokens/merged family -400,000 (median -350,000)"
        ),
        "{text}"
    );
}

#[test]
fn ci_release_report_shows_slot_time_coverage_and_closure_for_both_arms() {
    let mut report = experiment_report(Some("free_workers_during_ci_v1"), true);
    let mut control = report.outcomes.arms[0].clone();
    control.arm = "control".to_owned();
    report.outcomes.arms.push(control);
    for (index, arm) in report.outcomes.arms.iter_mut().enumerate() {
        arm.outcomes.worker_slot_minutes_per_merged_family = Some(30.0 + index as f64 * 10.0);
        arm.outcomes.worker_slot_measured_families = Some(2);
        arm.outcomes.merged_families = 3;
        arm.outcomes.closed_unmerged_families = Some(index as u64);
    }
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("treatment: worker-slot minutes/merged family 30"));
    assert!(text.contains("control: worker-slot minutes/merged family 40"));
    assert!(text.contains("recorded run-time coverage 2/3 merged families"));
    assert!(text.contains("closed unmerged 1"));
    for arm in &mut report.outcomes.arms {
        arm.outcomes.worker_slot_minutes_per_merged_family = None;
        arm.outcomes.worker_slot_measured_families = None;
        arm.outcomes.closed_unmerged_families = None;
    }
    let text = experiment_outcome_lines(&report, &resolve_display_tz(true)).join("\n");
    assert!(text.contains("coverage unknown/3"));
    assert!(text.contains("closed unmerged unknown"));
}
