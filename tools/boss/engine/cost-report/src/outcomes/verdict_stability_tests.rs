use super::*;
use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

fn run(id: String, tokens: i64) -> CostRunRecord {
    CostRunRecord::builder()
        .run_id(id)
        .execution_id("review")
        .work_item_id("family")
        .execution_kind("pr_review")
        .execution_status("completed")
        .run_status("completed")
        .created_at_epoch_s(100)
        .finished_at_epoch_s(101)
        .pipeline_stage("post_merge_review")
        .driver("claude")
        .input_tokens(tokens)
        .output_tokens(0)
        .cache_creation_tokens(0)
        .cache_read_tokens(0)
        .build()
}

fn family(arm: &str, i: usize) -> FamilyOutcomeRecord {
    let offset = if arm == TREATMENT { 1_000_000 } else { 2_000_000 };
    FamilyOutcomeRecord::builder()
        .family_root(format!("{arm}-{i}"))
        .first_driver("claude")
        .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
        .merged(true)
        .revisions(0)
        .review_batches(0)
        .findings(0)
        .followups(0)
        .runs(Vec::new())
        .post_merge_runs(vec![run(format!("{arm}-{i}"), offset + i as i64 * 101)])
        .build()
}

fn families() -> Vec<FamilyOutcomeRecord> {
    [TREATMENT, CONTROL]
        .into_iter()
        .flat_map(|arm| (0..30).map(move |i| family(arm, i)))
        .collect()
}

fn options() -> ExperimentOutcomesOptions<'static> {
    ExperimentOutcomesOptions {
        experiment: Some("post_merge_review_sonnet"),
        primary_stage: Some("post_merge_review"),
        since_epoch_s: Some(0),
        until_epoch_s: Some(1_000),
        ..Default::default()
    }
}

fn verdict(families: &[FamilyOutcomeRecord], options: &ExperimentOutcomesOptions<'_>) -> ExperimentVerdict {
    super::super::build_experiment_outcomes_with_options(families, options)
        .health
        .unwrap()
        .overall
        .verdict
        .unwrap()
}

fn assert_arm_size_mismatch(verdict: &ExperimentVerdict) {
    assert_eq!(verdict.state, ExperimentVerdictState::CannotTell);
    assert_eq!(
        verdict.cannot_tell_reason.as_deref(),
        Some("arm sizes do not match the configured split")
    );
}

#[test]
fn live_capture_cannot_flip_a_completed_sample_and_rollback_reproduces_the_flip() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.state, ExperimentVerdictState::Promising);
    let mut live = run("live".into(), 10_000_000);
    // Dispatch has finished, but the worker is still running. Neither the
    // run's completed status nor its finished_at means its tokens are final.
    live.execution_status = "running".into();
    live.input_tokens = None;
    live.output_tokens = None;
    live.cache_creation_tokens = None;
    live.cache_read_tokens = None;
    families[0].post_merge_runs.push(live);
    assert_eq!(verdict(&families, &options), baseline);
    let live_sample = ExperimentOutcomesOptions {
        legacy_live_verdict: true,
        ..options.clone()
    };
    // The live sample picks up the run without tokens. One run in 61 is within
    // the tolerance, so it is reported as left out.
    assert_eq!(
        verdict(&families, &live_sample).caveats,
        ["Left out for missing or partial token data: 1 of 31 treatment and 0 of 30 control runs."]
    );
    let legacy = ExperimentOutcomesOptions {
        legacy_verdict_rules: true,
        ..live_sample
    };
    assert_eq!(
        verdict(&families, &legacy).state,
        ExperimentVerdictState::NoClearDifference
    );
    for status in ["running", "waiting_human", "waiting_review", "waiting_merge"] {
        let live = families[0].post_merge_runs.last_mut().unwrap();
        live.execution_status = status.into();
        live.input_tokens = Some(10_000_000);
        live.output_tokens = Some(0);
        live.cache_creation_tokens = Some(0);
        live.cache_read_tokens = Some(0);
        assert_eq!(verdict(&families, &options), baseline);
    }
    families[0].post_merge_runs.last_mut().unwrap().execution_status = "completed".into();
    let completed = verdict(&families, &options);
    assert_ne!(completed.interval_high, baseline.interval_high);
    assert!(completed.treatment.unwrap() > baseline.treatment.unwrap());
}

#[test]
fn live_only_families_do_not_change_verdict_ratio_but_remain_in_sample_health() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    for i in 30..130 {
        let mut live = family(TREATMENT, i);
        live.post_merge_runs[0].execution_status = "running".into();
        families.push(live);
    }
    let report = super::super::build_experiment_outcomes_with_options(&families, &options);
    let health = report.health.unwrap().overall;
    assert!(health.sample_ratio.warning);
    assert_eq!(health.arms[0].comparison_projection.observed, 30);
    assert_eq!(health.arms[0].guardrail_projection.as_ref().unwrap().observed, 30);
    assert_eq!(health.arms[1].comparison_projection.observed, 30);
    assert_eq!(health.arms[1].guardrail_projection.as_ref().unwrap().observed, 30);
    assert_eq!(health.verdict.unwrap(), baseline);
    // Once those executions settle, the enrolment sample-ratio mismatch
    // withholds a directional verdict and the gate counts advance.
    for family in &mut families {
        family.post_merge_runs[0].execution_status = "completed".into();
    }
    let completed_report = super::super::build_experiment_outcomes_with_options(&families, &options);
    let completed_health = completed_report.health.unwrap().overall;
    assert_eq!(completed_health.arms[0].comparison_projection.observed, 130);
    assert_eq!(
        completed_health.arms[0].guardrail_projection.as_ref().unwrap().observed,
        130
    );
    assert_arm_size_mismatch(&completed_health.verdict.unwrap());
}

#[test]
fn repeated_and_reordered_full_window_computations_have_identical_verdict_and_interval() {
    let mut families = families();
    // More observations than the usage reply cap; no capped rows enter the
    // outcomes builder. Unequal family weights exercise the ratio variance.
    for family in &mut families {
        for i in 1..101 {
            let mut extra = family.post_merge_runs[0].clone();
            extra.run_id = format!("{}-{i}", extra.run_id);
            extra.input_tokens = extra.input_tokens.map(|tokens| tokens + i * 37);
            family.post_merge_runs.push(extra);
        }
    }
    families[0].post_merge_runs.pop();
    let options = options();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.state, ExperimentVerdictState::Promising);
    for _ in 0..100 {
        assert_eq!(verdict(&families, &options), baseline);
        families.rotate_left(7);
        for family in &mut families {
            family.post_merge_runs.reverse();
        }
    }
    // Even the oldest observation contributes, independently of a reply cap.
    families[0].post_merge_runs[0].input_tokens = Some(1_000_000_000);
    assert_ne!(verdict(&families, &options).interval_high, baseline.interval_high);
}

#[test]
fn terminal_failures_and_missing_final_measurements_are_not_hidden() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    for status in ["failed", "cancelled", "abandoned", "orphaned"] {
        families[0].post_merge_runs[0].execution_status = status.into();
        assert_eq!(verdict(&families, &options), baseline);
    }
    families[0].post_merge_runs[0].output_tokens = None;
    let one_gap = verdict(&families, &options);
    assert_eq!(one_gap.state, ExperimentVerdictState::Promising);
    assert_eq!(
        one_gap.caveats,
        ["Left out for missing or partial token data: 1 of 30 treatment and 0 of 30 control runs."]
    );
    let legacy = ExperimentOutcomesOptions {
        legacy_verdict_rules: true,
        ..options.clone()
    };
    let legacy_verdict = verdict(&families, &legacy);
    assert_eq!(legacy_verdict.state, ExperimentVerdictState::NoClearDifference);
    assert!(legacy_verdict.detail.contains("partially measured"));
    families[1].post_merge_runs[0].output_tokens = None;
    let two_gaps = verdict(&families, &options);
    assert_eq!(two_gaps.state, ExperimentVerdictState::CannotTell);
    assert_eq!(
        two_gaps.cannot_tell_reason.as_deref(),
        Some("too much token data is missing")
    );
}

#[test]
fn family_total_waits_for_all_contributing_executions_to_settle() {
    let mut families = families();
    for family in &mut families {
        family.runs = std::mem::take(&mut family.post_merge_runs);
        for run in &mut family.runs {
            run.pipeline_stage = Some("filed_work".into());
        }
    }
    let options = ExperimentOutcomesOptions {
        primary_stage: Some("filed_work"),
        ..options()
    };
    families[0].runs[0].execution_status = "running".into();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.treatment_measured_families, 29);
    families[0].runs[0].input_tokens = Some(900_000_000);
    assert_eq!(verdict(&families, &options), baseline);
    families[0].runs[0].execution_status = "completed".into();
    let completed = verdict(&families, &options);
    assert_eq!(completed.treatment_measured_families, 30);
    assert_ne!(completed.interval_high, baseline.interval_high);
}

fn event_records_from(families: &[FamilyOutcomeRecord]) -> Vec<boss_engine_storage_values::ExperimentEventRecord> {
    families
        .iter()
        .flat_map(|family| {
            let arm = family.launch_arms.first().and_then(|arm| match arm {
                RecordedLaunchArm::Arm(arm) => Some(arm.clone()),
                _ => None,
            });
            family.runs.iter().chain(&family.post_merge_runs).map(move |run| {
                boss_engine_storage_values::ExperimentEventRecord {
                    run: run.clone(),
                    arm: arm.clone(),
                    experiment_matches: None,
                    investigation_routing: None,
                }
            })
        })
        .collect()
}

#[test]
fn sonnet_gate_counts_exclude_live_runs_and_families_until_settled_on_both_paths() {
    let mut families = families();
    // Add 2 live-only treatment families, 1 live run on an already-settled
    // treatment family, and 1 live-only control family.
    for i in 30..32 {
        let mut live = family(TREATMENT, i);
        live.post_merge_runs[0].execution_status = "running".into();
        live.post_merge_runs[0].input_tokens = None;
        live.post_merge_runs[0].output_tokens = None;
        live.post_merge_runs[0].cache_creation_tokens = None;
        live.post_merge_runs[0].cache_read_tokens = None;
        families.push(live);
    }
    let mut extra_live_run = run("treatment-0-live".into(), 1_000_000);
    extra_live_run.execution_status = "running".into();
    extra_live_run.input_tokens = None;
    extra_live_run.output_tokens = None;
    extra_live_run.cache_creation_tokens = None;
    extra_live_run.cache_read_tokens = None;
    families[0].post_merge_runs.push(extra_live_run);

    let mut live_control = family(CONTROL, 30);
    live_control.post_merge_runs[0].execution_status = "running".into();
    live_control.post_merge_runs[0].input_tokens = None;
    live_control.post_merge_runs[0].output_tokens = None;
    live_control.post_merge_runs[0].cache_creation_tokens = None;
    live_control.post_merge_runs[0].cache_read_tokens = None;
    families.push(live_control);

    for use_event_records in [true, false] {
        let events = event_records_from(&families);
        let settled_opts = ExperimentOutcomesOptions {
            event_records: use_event_records.then_some(events.as_slice()),
            ..options()
        };
        let legacy_opts = ExperimentOutcomesOptions {
            legacy_live_verdict: true,
            ..settled_opts.clone()
        };

        // Flag off (legacy): live runs and live-only families advance both gates
        // and the unmeasured live run suppresses the verdict.
        let before = super::super::build_experiment_outcomes_with_options(&families, &legacy_opts)
            .health
            .unwrap()
            .overall;
        assert_eq!(before.arms[0].comparison_projection.observed, 32);
        assert_eq!(before.arms[0].guardrail_projection.as_ref().unwrap().observed, 33);
        assert_eq!(before.arms[1].comparison_projection.observed, 31);
        assert_eq!(before.arms[1].guardrail_projection.as_ref().unwrap().observed, 31);
        assert_eq!(
            before.verdict.as_ref().unwrap().cannot_tell_reason.as_deref(),
            Some("too much token data is missing")
        );

        // Flag on (settled): live runs and live-only families leave both gates
        // and the verdict unchanged.
        let after = super::super::build_experiment_outcomes_with_options(&families, &settled_opts)
            .health
            .unwrap()
            .overall;
        assert_eq!(after.arms[0].comparison_projection.observed, 30);
        assert_eq!(after.arms[0].guardrail_projection.as_ref().unwrap().observed, 30);
        assert_eq!(after.arms[1].comparison_projection.observed, 30);
        assert_eq!(after.arms[1].guardrail_projection.as_ref().unwrap().observed, 30);
        assert_eq!(after.verdict.as_ref().unwrap().state, ExperimentVerdictState::Promising);
    }

    // Once all live runs complete, both paths increment both gates to the
    // settled totals.
    for family in &mut families {
        for run in &mut family.post_merge_runs {
            if run.execution_status == "running" {
                run.execution_status = "completed".into();
                run.input_tokens = Some(1_000_000);
                run.output_tokens = Some(0);
                run.cache_creation_tokens = Some(0);
                run.cache_read_tokens = Some(0);
            }
        }
    }
    for use_event_records in [true, false] {
        let events = event_records_from(&families);
        let settled_opts = ExperimentOutcomesOptions {
            event_records: use_event_records.then_some(events.as_slice()),
            ..options()
        };
        let completed = super::super::build_experiment_outcomes_with_options(&families, &settled_opts)
            .health
            .unwrap()
            .overall;
        assert_eq!(completed.arms[0].comparison_projection.observed, 32);
        assert_eq!(completed.arms[0].guardrail_projection.as_ref().unwrap().observed, 33);
        assert_eq!(completed.arms[1].comparison_projection.observed, 31);
        assert_eq!(completed.arms[1].guardrail_projection.as_ref().unwrap().observed, 31);
        assert_eq!(
            completed.verdict.as_ref().unwrap().state,
            ExperimentVerdictState::Promising
        );
    }
}

#[test]
fn family_guardrails_and_reached_stage_comparison_exclude_live_runs_until_settled() {
    let mut families = Vec::new();
    let mut settled_family = family(TREATMENT, 0);
    settled_family.runs = vec![run("settled-filed".into(), 100)];
    settled_family.runs[0].pipeline_stage = Some("filed_work".into());
    settled_family.post_merge_runs.clear();
    let mut live_stage_run = run("live-revision".into(), 100);
    live_stage_run.pipeline_stage = Some("review_finding_revision".into());
    live_stage_run.execution_status = "running".into();
    settled_family.runs.push(live_stage_run);
    families.push(settled_family);

    let mut live_only_merged = family(TREATMENT, 1);
    live_only_merged.runs = vec![run("live-only-filed".into(), 100)];
    live_only_merged.runs[0].pipeline_stage = Some("filed_work".into());
    live_only_merged.runs[0].execution_status = "running".into();
    live_only_merged.post_merge_runs.clear();
    families.push(live_only_merged);

    for guardrail in [
        boss_feature_flags::GuardrailSample::Families,
        boss_feature_flags::GuardrailSample::MergedFamilies,
    ] {
        let settled_opts = ExperimentOutcomesOptions {
            experiment: Some("revision_gate_bar"),
            primary_stage: Some("review_finding_revision"),
            guardrail: Some(guardrail),
            reached_stage: true,
            since_epoch_s: Some(0),
            until_epoch_s: Some(1_000),
            ..Default::default()
        };
        let legacy_opts = ExperimentOutcomesOptions {
            legacy_live_verdict: true,
            ..settled_opts.clone()
        };

        let legacy_arm = &super::super::build_experiment_outcomes_with_options(&families, &legacy_opts)
            .health
            .unwrap()
            .overall
            .arms[0];
        assert_eq!(legacy_arm.comparison_projection.observed, 1);
        assert_eq!(legacy_arm.guardrail_projection.as_ref().unwrap().observed, 2);

        let settled_arm = &super::super::build_experiment_outcomes_with_options(&families, &settled_opts)
            .health
            .unwrap()
            .overall
            .arms[0];
        assert_eq!(settled_arm.comparison_projection.observed, 0);
        assert_eq!(settled_arm.guardrail_projection.as_ref().unwrap().observed, 1);
    }

    for family in &mut families {
        for run in &mut family.runs {
            run.execution_status = "completed".into();
        }
    }
    for guardrail in [
        boss_feature_flags::GuardrailSample::Families,
        boss_feature_flags::GuardrailSample::MergedFamilies,
    ] {
        let settled_opts = ExperimentOutcomesOptions {
            experiment: Some("revision_gate_bar"),
            primary_stage: Some("review_finding_revision"),
            guardrail: Some(guardrail),
            reached_stage: true,
            since_epoch_s: Some(0),
            until_epoch_s: Some(1_000),
            ..Default::default()
        };
        let arm = &super::super::build_experiment_outcomes_with_options(&families, &settled_opts)
            .health
            .unwrap()
            .overall
            .arms[0];
        assert_eq!(arm.comparison_projection.observed, 1);
        assert_eq!(arm.guardrail_projection.as_ref().unwrap().observed, 2);
    }
}

#[test]
fn settled_enrolment_ratio_mismatch_withholds_verdict_even_when_headline_is_balanced() {
    let mut imbalanced = families();
    // Add 100 settled treatment families that never reached post_merge_review.
    // The headline-metric subset stays balanced at 30 vs 30, while settled
    // enrolment is 130 vs 30.
    for i in 30..130 {
        let mut enrolled_only = family(TREATMENT, i);
        enrolled_only.merged = false;
        enrolled_only.post_merge_runs.clear();
        let mut filed = run(format!("filed-{i}"), 1_000_000);
        filed.pipeline_stage = Some("filed_work".into());
        enrolled_only.runs = vec![filed];
        imbalanced.push(enrolled_only);
    }
    let options = options();
    let health = super::super::build_experiment_outcomes_with_options(&imbalanced, &options)
        .health
        .unwrap()
        .overall;
    assert!(health.sample_ratio.warning);
    let v = health.verdict.unwrap();
    assert_eq!(v.treatment_measured_families, 30);
    assert_eq!(v.control_measured_families, 30);
    assert_arm_size_mismatch(&v);

    // Conversely, balanced settled enrolment (100 vs 100) with an
    // outcome-dependent stage-reach difference (80 vs 30) must not be vetoed
    // as a sample-ratio mismatch.
    let mut balanced = families();
    for i in 30..80 {
        balanced.push(family(TREATMENT, i));
    }
    for i in 80..100 {
        let mut t = family(TREATMENT, i);
        t.merged = false;
        t.post_merge_runs.clear();
        let mut filed = run(format!("t-filed-{i}"), 1_000_000);
        filed.pipeline_stage = Some("filed_work".into());
        t.runs = vec![filed];
        balanced.push(t);
    }
    for i in 30..100 {
        let mut c = family(CONTROL, i);
        c.merged = false;
        c.post_merge_runs.clear();
        let mut filed = run(format!("c-filed-{i}"), 2_000_000);
        filed.pipeline_stage = Some("filed_work".into());
        c.runs = vec![filed];
        balanced.push(c);
    }
    let balanced_health = super::super::build_experiment_outcomes_with_options(&balanced, &options)
        .health
        .unwrap()
        .overall;
    assert!(!balanced_health.sample_ratio.warning);
    let balanced_verdict = balanced_health.verdict.unwrap();
    assert_eq!(balanced_verdict.treatment_measured_families, 80);
    assert_eq!(balanced_verdict.control_measured_families, 30);
    assert_eq!(balanced_verdict.state, ExperimentVerdictState::Promising);
}

#[test]
fn live_no_pr_families_do_not_change_verdict_ratio_until_terminal() {
    let mut families = families();
    let options = options();
    let baseline = verdict(&families, &options);
    assert_eq!(baseline.state, ExperimentVerdictState::Promising);

    // New tasks whose first launch is still running arrive as excluded (`no_pr`)
    // with an enrolled arm, no run rows, and `has_terminal_execution = false`.
    for i in 30..130 {
        families.push(
            FamilyOutcomeRecord::builder()
                .family_root(format!("live-no-pr-{i}"))
                .first_driver("claude")
                .exclusion("no_pr")
                .launch_arms(vec![RecordedLaunchArm::Arm(TREATMENT.into())])
                .has_terminal_execution(false)
                .merged(false)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(Vec::new())
                .build(),
        );
    }

    let report = super::super::build_experiment_outcomes_with_options(&families, &options);
    let health = report.health.unwrap().overall;
    assert!(health.sample_ratio.warning);
    assert_eq!(health.verdict.unwrap(), baseline);

    // Once those `no_pr` executions reach a terminal status (still with no PR
    // and no loaded run rows), settled enrolment counts them and the ratio veto
    // withholds the directional verdict.
    for family in families.iter_mut().filter(|f| f.exclusion.as_deref() == Some("no_pr")) {
        family.has_terminal_execution = true;
    }
    let settled = super::super::build_experiment_outcomes_with_options(&families, &options)
        .health
        .unwrap()
        .overall
        .verdict
        .unwrap();
    assert_arm_size_mismatch(&settled);
}

#[test]
fn families_guardrail_excludes_live_no_pr_family_and_counts_it_once_terminal() {
    let mut settled = family(TREATMENT, 0);
    settled.runs = vec![run("settled-filed".into(), 100)];
    settled.runs[0].pipeline_stage = Some("filed_work".into());
    settled.post_merge_runs.clear();
    settled.has_terminal_execution = true;

    let live_no_pr = FamilyOutcomeRecord::builder()
        .family_root("live-no-pr")
        .first_driver("claude")
        .exclusion("no_pr")
        .launch_arms(vec![RecordedLaunchArm::Arm(TREATMENT.into())])
        .has_terminal_execution(false)
        .merged(false)
        .revisions(0)
        .review_batches(0)
        .findings(0)
        .followups(0)
        .runs(Vec::new())
        .build();

    let mut families = vec![settled, live_no_pr];
    let options = ExperimentOutcomesOptions {
        experiment: Some("slim_worker_brief"),
        guardrail: Some(boss_feature_flags::GuardrailSample::Families),
        since_epoch_s: Some(0),
        until_epoch_s: Some(1_000),
        ..Default::default()
    };

    let live_arm = &super::super::build_experiment_outcomes_with_options(&families, &options)
        .health
        .unwrap()
        .overall
        .arms[0];
    assert_eq!(live_arm.guardrail_projection.as_ref().unwrap().observed, 1);

    families[1].has_terminal_execution = true;
    let settled_arm = &super::super::build_experiment_outcomes_with_options(&families, &options)
        .health
        .unwrap()
        .overall
        .arms[0];
    assert_eq!(settled_arm.guardrail_projection.as_ref().unwrap().observed, 2);
}

#[test]
fn post_merge_kiro_review_only_excludes_matching_per_run_stages() {
    let mut family = family(TREATMENT, 0);
    let mut pre_merge = run("implementation".into(), 123);
    pre_merge.pipeline_stage = Some("filed_work".into());
    family.runs.push(pre_merge);
    let mut review = run("kiro-review".into(), 0);
    review.driver = Some("kiro".into());
    review.input_tokens = None;
    family.post_merge_runs.push(review);
    let families = [&family];
    for enrol_kiro in [false, true] {
        let options = ExperimentOutcomesOptions {
            enrol_kiro,
            ..options()
        };
        for (stage, expected) in [("filed_work", Some(123.0)), ("post_merge_review", None)] {
            let scope = StageScope {
                experiment: "post_merge_review_sonnet",
                primary_stage: stage,
                predicate_label: None,
            };
            let sample = sample(
                &families,
                TREATMENT,
                &options,
                Some(scope),
                HeadlineMetric::StagePerRun(stage),
                Counting {
                    legacy_rules: false,
                    without_cache_writes: false,
                },
            );
            assert_eq!(sample.mean(), expected, "{stage}");
            assert_eq!(sample.unmeasured_runs, 0);
        }
    }
}
