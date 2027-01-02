use super::*;

fn experiment_records() -> UsageWindowRecords {
    let mut runs: Vec<_> = [
        ("root", Some(r#"{"alpha":"treatment","beta":"control"}"#)),
        ("revision", Some(r#"{"alpha":"treatment"}"#)),
        ("control", Some(r#"{"alpha":"control"}"#)),
        ("stopped", Some(r#"{"alpha":"stopped"}"#)),
        ("empty", Some("{}")),
        ("old", None),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (id, arms))| {
        let mut r = tokens(run(id, id, id, BASE_EPOCH_S + i as i64), 10, 2, 0, 0);
        r.experiment_arms = arms.map(str::to_owned);
        r
    })
    .collect();
    // Taskless guides share the PR family rather than counting their comparison id.
    let mut guide = runs[0].clone();
    guide.run_id = "guide".into();
    guide.execution_id = "guide".into();
    guide.work_item_id = "comparison".into();
    guide.execution_kind = "pr_review_guide".into();
    guide.experiment_family_id = Some("root".into());
    runs.push(guide);
    records(runs, vec![task("root", "root", 1), task("revision", "root", 1)])
}

#[test]
fn selected_experiment_groups_all_five_states_and_counts_distinct_families() {
    let mut q = window();
    q.experiment = Some("alpha".into());
    q.group_by = vec![UsageDimension::ExperimentArm];
    let report = build_usage_rows_report(&q, &experiment_records(), None);
    let counts: std::collections::BTreeMap<_, _> = report
        .groups
        .iter()
        .map(|g| (g.key[0].value.as_str(), g.measurement.runs_total))
        .collect();
    assert_eq!(
        counts,
        [
            ("control", 1),
            ("not_enrolled", 1),
            ("not_recorded", 1),
            ("stopped", 1),
            ("treatment", 3)
        ]
        .into()
    );
    let observed = &report.observed_experiments[0];
    assert_eq!(observed.experiment, "alpha");
    let treated = observed.arms.iter().find(|a| a.arm == "treatment").unwrap();
    assert_eq!((treated.runs, treated.families), (3, 1));
    assert_eq!(report.observed_experiments[1].experiment, "beta");
    assert_eq!(report.overall.runs_total, 7);
}

#[test]
fn filters_and_cap_do_not_change_observed_experiments_and_capped_comparisons_say_so() {
    let records = experiment_records();
    let mut q = window();
    let observations = build_usage_rows_report(&q, &records, None).observed_experiments;
    q.experiment = Some("alpha".into());
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::ExperimentArm,
        values: vec!["treatment".into()],
    }];
    q.group_by = vec![UsageDimension::ExperimentArm, UsageDimension::PipelineStage];
    q.run_cap = 1;
    let report = build_usage_rows_report(&q, &records, None);
    assert_eq!(report.observed_experiments, observations);
    assert_eq!(report.overall.runs_total, 3);
    assert_eq!((report.runs_matched, report.runs_listed), (3, 1));
    assert!(report.truncated);
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == crate::note::EXPERIMENT_COMPARISON_CAPPED)
    );
    assert_eq!(report.groups[0].key[0].value, "treatment");
    assert_eq!(report.groups[0].subgroups[0].key[1].value, "filed_work");
    q.run_cap = 50;
    let report = build_usage_rows_report(&q, &records, None);
    assert!(
        !report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == crate::note::EXPERIMENT_COMPARISON_CAPPED)
    );
    q.since_epoch_s = BASE_EPOCH_S + 1;
    let report = build_usage_rows_report(&q, &records, None);
    assert_eq!(
        report.observed_experiments.len(),
        1,
        "beta only appears before the window"
    );
}

#[test]
fn whole_arm_sets_are_canonical_and_empty_is_distinct_from_not_recorded() {
    use crate::dimensions::experiment_value;
    assert_eq!(
        experiment_value(Some(r#"{ "beta": "control", "alpha": "treatment" }"#), None),
        r#"{"alpha":"treatment","beta":"control"}"#
    );
    assert_eq!(experiment_value(Some("{}"), None), "{}");
    assert_eq!(experiment_value(None, None), "not_recorded");
    assert_eq!(experiment_value(Some("broken"), Some("alpha")), "not_recorded");
    assert_eq!(experiment_value(Some("{}"), Some("retired")), "not_enrolled");
    assert_eq!(
        experiment_value(Some(r#"{"alpha":"not_applicable"}"#), Some("alpha")),
        "not_applicable"
    );
}

#[test]
fn pipeline_stages_follow_kind_role_and_provenance() {
    use crate::dimensions::pipeline_stage;
    let mut t = task("revision", "root", 1);
    for (source, expected) in [
        ("cli", "filed_work"),
        ("pr_review:review", "review_finding_revision"),
        ("pr_review:post_merge:proposal", "post_merge_follow_up"),
        ("ci-fix:attempt", "ci_fix_revision"),
        ("merge-conflict:attempt", "conflict_revision"),
        ("attention_conflict_recovery:revision", "conflict_revision"),
        ("progression:execution", "progression_minted_work"),
        ("future:source", "unclassified"),
    ] {
        t.created_via = Some(source.into());
        assert_eq!(
            pipeline_stage("revision_implementation", None, Some(&t)),
            expected,
            "{source}"
        );
        assert_eq!(pipeline_stage("pr_review", None, Some(&t)), "pre_merge_review");
    }
    for (role, expected) in [
        ("supervisor", "review_supervisor"),
        ("post_merge_reviewer", "post_merge_review"),
        ("claude_reviewer", "pre_merge_review"),
        ("codex_reviewer", "pre_merge_review"),
        ("grok_reviewer", "pre_merge_review"),
        ("future_role", "unclassified"),
    ] {
        assert_eq!(pipeline_stage("pr_review", Some(role), Some(&t)), expected);
    }
    for (kind, expected) in [
        (boss_protocol::COORDINATOR_USAGE_KIND, "coordinator_session"),
        ("task_implementation", "filed_work"),
        ("chore_implementation", "filed_work"),
        ("investigation_implementation", "filed_work"),
        ("pr_review_guide", "review_guide"),
        ("progression", "progression"),
        ("ci_remediation", "ci_fix_revision"),
        ("conflict_resolution", "conflict_revision"),
        ("automation_triage", "automation_triage"),
        ("answer_agent", "answer_agent"),
        ("product_design", "product_design"),
        ("project_design", "project_design"),
        ("future_kind", "unclassified"),
    ] {
        assert_eq!(pipeline_stage(kind, None, None), expected, "{kind}");
    }
}

#[test]
fn series_experiment_filter_applies_to_runs_and_runless_completed_executions() {
    let records = experiment_records();
    let q = UsageSeriesQuery::builder()
        .since_epoch_s(BASE_EPOCH_S - 1)
        .until_epoch_s(BASE_EPOCH_S + 100)
        .generated_at_epoch_s(BASE_EPOCH_S + 100)
        .capture_start_epoch_s(0)
        .completed_at_start_epoch_s(0)
        .retention_max_age_secs(RETENTION)
        .experiment("alpha")
        .group_by(UsageDimension::PipelineStage)
        .filters(vec![UsageFilter {
            dimension: UsageDimension::ExperimentArm,
            values: vec!["treatment".into()],
        }])
        .build();
    let finished = |id: &str, arms: &str| {
        UsageExecutionRecord::builder()
            .execution_id(id)
            .work_item_id(id)
            .execution_kind("pr_review")
            .review_member_role("supervisor")
            .execution_status("completed")
            .execution_created_at_epoch_s(BASE_EPOCH_S)
            .execution_finished_at_epoch_s(BASE_EPOCH_S + 1)
            .experiment_arms(arms)
            .build()
    };
    let report = build_usage_series_report(
        &q,
        &UsageSeriesRecords {
            runs: records.runs,
            tasks: records.tasks,
            finished_executions: vec![
                finished("treated", r#"{"alpha":"treatment"}"#),
                finished("control", r#"{"alpha":"control"}"#),
            ],
        },
        None,
    );
    assert_eq!(
        report
            .buckets
            .iter()
            .flat_map(|b| &b.cells)
            .map(|c| c.measurement.runs_total)
            .sum::<u32>(),
        3
    );
    assert_eq!(
        report
            .buckets
            .iter()
            .flat_map(|b| &b.cells)
            .map(|c| c.executions_completed)
            .sum::<u32>(),
        1
    );
    assert!(report.groups.iter().any(|g| g == "review_supervisor"));
    assert_eq!(report.observed_experiments.len(), 2);
}

/// Eight runs with distinct power-of-two token counts, so any leaf sum that
/// matches the overall total proves each run landed in exactly one leaf.
fn mixed_stage_records() -> UsageWindowRecords {
    // (kind, review role, arms, task created_via)
    let specs: [(&str, Option<&str>, Option<&str>, &str); 8] = [
        (
            "task_implementation",
            None,
            Some(r#"{"alpha":"treatment","beta":"control"}"#),
            "cli",
        ),
        (
            "revision_implementation",
            None,
            Some(r#"{"alpha":"treatment"}"#),
            "pr_review:review",
        ),
        (
            "revision_implementation",
            None,
            Some(r#"{"alpha":"control"}"#),
            "ci-fix:attempt",
        ),
        (
            "pr_review",
            Some("claude_reviewer"),
            Some(r#"{"alpha":"stopped"}"#),
            "cli",
        ),
        ("pr_review", Some("supervisor"), Some("{}"), "cli"),
        ("pr_review", Some("post_merge_reviewer"), None, "cli"),
        ("project_design", None, Some(r#"{"beta":"treatment"}"#), "cli"),
        (
            "future_kind",
            None,
            Some(r#"{"alpha":"treatment","beta":"control"}"#),
            "cli",
        ),
    ];
    let mut runs = Vec::new();
    let mut tasks = Vec::new();
    for (i, (kind, role, arms, via)) in specs.into_iter().enumerate() {
        let id = format!("t{i}");
        let mut r = tokens(
            run(&format!("r{i}"), &format!("e{i}"), &id, BASE_EPOCH_S + i as i64),
            1 << i,
            0,
            0,
            0,
        );
        r.execution_kind = kind.into();
        r.review_member_role = role.map(str::to_owned);
        r.experiment_arms = arms.map(str::to_owned);
        runs.push(r);
        let mut t = task(&id, &id, 1);
        t.created_via = Some(via.into());
        tasks.push(t);
    }
    records(runs, tasks)
}

fn leaves(groups: &[boss_protocol::UsageGroup]) -> Vec<&boss_protocol::UsageGroup> {
    groups
        .iter()
        .flat_map(|g| {
            if g.subgroups.is_empty() {
                vec![g]
            } else {
                leaves(&g.subgroups)
            }
        })
        .collect()
}

#[test]
fn new_dimensions_conserve_runs_and_tokens_at_every_level() {
    let records = mixed_stage_records();
    let cases: [(Option<&str>, Vec<UsageDimension>); 5] = [
        (None, vec![UsageDimension::PipelineStage]),
        (None, vec![UsageDimension::ExperimentArm]),
        (Some("alpha"), vec![UsageDimension::ExperimentArm]),
        (None, vec![UsageDimension::ExperimentArm, UsageDimension::PipelineStage]),
        (
            Some("alpha"),
            vec![UsageDimension::ExperimentArm, UsageDimension::PipelineStage],
        ),
    ];
    for (experiment, group_by) in cases {
        let mut q = window();
        q.experiment = experiment.map(str::to_owned);
        q.group_by = group_by.clone();
        let report = build(&q, &records);
        let label = format!("{experiment:?} {group_by:?}");
        assert_eq!(report.overall.runs_total, 8, "{label}");
        assert_eq!(report.overall.total_tokens, 255, "{label}");
        // Each level's groups sum to its parent.
        fn check(groups: &[boss_protocol::UsageGroup], runs: u32, tokens: i64, label: &str) {
            assert_eq!(
                groups.iter().map(|g| g.measurement.runs_total).sum::<u32>(),
                runs,
                "{label}"
            );
            assert_eq!(
                groups.iter().map(|g| g.measurement.total_tokens).sum::<i64>(),
                tokens,
                "{label}"
            );
            for g in groups.iter().filter(|g| !g.subgroups.is_empty()) {
                check(
                    &g.subgroups,
                    g.measurement.runs_total,
                    g.measurement.total_tokens,
                    label,
                );
            }
        }
        check(&report.groups, 8, 255, &label);
        // Distinct power-of-two tokens: leaves sum to the total only if every
        // run sits in exactly one leaf.
        let leaf_groups = leaves(&report.groups);
        assert_eq!(
            leaf_groups.iter().map(|g| g.measurement.total_tokens).sum::<i64>(),
            255,
            "{label}"
        );
        assert_eq!(
            leaf_groups.iter().map(|g| g.measurement.runs_total).sum::<u32>(),
            8,
            "{label}"
        );
        let keys: std::collections::BTreeSet<_> = leaf_groups.iter().map(|g| format!("{:?}", g.key)).collect();
        assert_eq!(keys.len(), leaf_groups.len(), "leaf keys are unique: {label}");
    }
}

#[test]
fn execution_nodes_project_recorded_experiment_arms_and_omit_when_absent() {
    let mut with_arms = tokens(run("r_arms", "e_arms", "t_arms", BASE_EPOCH_S), 10, 2, 0, 0);
    with_arms.experiment_arms = Some(r#"{"alpha":"treatment"}"#.into());

    let mut without_arms = tokens(run("r_none", "e_none", "t_none", BASE_EPOCH_S + 1), 10, 2, 0, 0);
    without_arms.experiment_arms = None;

    let report = build(
        &window(),
        &records(
            vec![with_arms, without_arms],
            vec![task("t_arms", "t_arms", 1), task("t_none", "t_none", 1)],
        ),
    );

    let exec_by_id = |id: &str| {
        report
            .tasks
            .iter()
            .flat_map(|t| &t.executions)
            .find(|e| e.execution_id == id)
            .expect("execution node present")
    };

    let recorded = exec_by_id("e_arms");
    assert_eq!(recorded.experiment_arms.as_deref(), Some(r#"{"alpha":"treatment"}"#));
    let recorded_json = serde_json::to_value(recorded).expect("serialize recorded execution");
    assert_eq!(
        recorded_json.get("experiment_arms").and_then(|v| v.as_str()),
        Some(r#"{"alpha":"treatment"}"#)
    );

    let absent = exec_by_id("e_none");
    assert_eq!(absent.experiment_arms, None);
    let absent_json = serde_json::to_value(absent).expect("serialize absent execution");
    assert!(
        absent_json.get("experiment_arms").is_none(),
        "absent experiment_arms must be omitted on the wire"
    );
}

#[test]
fn every_experiments_primary_stage_is_a_known_pipeline_stage() {
    use crate::{PIPELINE_STAGES, pipeline_stage_of};
    for spec in boss_feature_flags::EXPERIMENT_REGISTRY.iter() {
        assert!(
            PIPELINE_STAGES.contains(&spec.focus.primary_stage),
            "{} names primary stage {:?}, which is not a pipeline stage",
            spec.key,
            spec.focus.primary_stage
        );
    }
    // The vocabulary is exactly what the classifier can return.
    let mut produced = std::collections::BTreeSet::new();
    for kind in [
        boss_protocol::COORDINATOR_USAGE_KIND,
        "task_implementation",
        "revision_implementation",
        "pr_review",
        "pr_review_guide",
        "progression",
        "ci_remediation",
        "conflict_resolution",
        "automation_triage",
        "answer_agent",
        "product_design",
        "project_design",
        "utility:live_status",
        "future_kind",
    ] {
        for role in [
            None,
            Some("supervisor"),
            Some("post_merge_reviewer"),
            Some("claude_reviewer"),
        ] {
            for via in [
                None,
                Some("pr_review:review"),
                Some("pr_review:post_merge:proposal"),
                Some("ci-fix:attempt"),
                Some("merge-conflict:attempt"),
                Some("progression:execution"),
                Some("future:source"),
            ] {
                produced.insert(pipeline_stage_of(kind, role, via));
            }
        }
    }
    for stage in &produced {
        assert!(PIPELINE_STAGES.contains(stage), "{stage} is produced but not listed");
    }
    for stage in PIPELINE_STAGES {
        assert!(produced.contains(stage), "{stage} is listed but never produced");
    }
}

#[test]
fn project_context_measurements_stay_separate_by_arm_stage_and_driver() {
    let mut q = window();
    q.experiment = Some("containing_project_slim".into());
    q.group_by = vec![UsageDimension::ExperimentArm, UsageDimension::PipelineStage];
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::Driver,
        values: vec!["claude".into()],
    }];
    let mut runs = Vec::new();
    for (id, arm, kind, driver, first, total) in [
        ("treated", "treatment", "pr_review_guide", "claude", 100, 200),
        ("control", "control", "pr_review_guide", "claude", 400, 500),
        ("worker", "treatment", "task_implementation", "claude", 600, 700),
        ("codex", "treatment", "pr_review_guide", "codex", 900, 1000),
    ] {
        let mut record = tokens(run(id, id, id, BASE_EPOCH_S), total, 0, 0, 0);
        record.driver = RecordedDriver::LaunchTuple(driver.into());
        record.execution_kind = kind.into();
        record.first_call_context_tokens = Some(first);
        record.experiment_arms = Some(format!(r#"{{"containing_project_slim":"{arm}"}}"#));
        runs.push(record);
    }
    let report = build_usage_rows_report(&q, &records(runs, vec![]), None);
    let mut seen = std::collections::BTreeMap::new();
    for arm in &report.groups {
        for stage in &arm.subgroups {
            seen.insert(
                (arm.key[0].value.as_str(), stage.key[1].value.as_str()),
                (
                    stage.calls.median_first_call_context,
                    stage.measurement.total_tokens,
                    stage.measurement.runs_total,
                ),
            );
        }
    }
    assert_eq!(
        seen,
        [
            (("control", "review_guide"), (Some(400.0), 500, 1)),
            (("treatment", "review_guide"), (Some(100.0), 200, 1)),
            (("treatment", "filed_work"), (Some(600.0), 700, 1))
        ]
        .into()
    );
}

#[test]
fn review_and_pr_dimensions_filter_group_and_serialize_run_provenance() {
    use boss_protocol::{CostAttribution, ReviewYieldPhase};
    let mut first = tokens(run("first", "review", "task", BASE_EPOCH_S), 10, 2, 0, 0);
    first.cost_attribution = CostAttribution {
        pr_outcome: Some("closed_unmerged".into()),
        review_round: Some(ReviewYieldPhase::PreMergeRound3Plus),
        review_batch_outcome: Some("findings".into()),
    };
    let other = tokens(run("other", "other", "other", BASE_EPOCH_S), 999, 0, 0, 0);
    let recs = records(vec![first, other], vec![task("task", "task", 1)]);
    for (dimension, value) in [
        (UsageDimension::PrOutcome, "closed_unmerged"),
        (UsageDimension::ReviewRound, "pre_merge_round_3_plus"),
        (UsageDimension::ReviewBatchOutcome, "findings"),
    ] {
        let mut q = window();
        q.filters = vec![UsageFilter {
            dimension,
            values: vec![value.into()],
        }];
        q.group_by = vec![dimension];
        let report = build_usage_rows_report(&q, &recs, None);
        assert_eq!(report.overall.total_tokens, 12);
        assert_eq!(report.overall.runs_total, 1);
        assert_eq!(report.groups[0].key[0].value, value);
        let json = serde_json::to_value(&report).unwrap().to_string();
        assert!(json.contains("\"pr_outcome\":\"closed_unmerged\""));
        assert!(json.contains("\"review_round\":\"pre_merge_round_3_plus\""));
        assert!(json.contains("\"review_batch_outcome\":\"findings\""));
    }
}

#[test]
fn harness_groups_slugs_that_share_a_cli() {
    let runs = vec![
        with_driver(
            tokens(run("claude", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
            Some("claude"),
        ),
        with_driver(tokens(run("agy", "e2", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("agy")),
        with_driver(
            tokens(run("agy3p", "e3", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
            Some("agy-3p"),
        ),
        with_driver(
            tokens(run("bedrock", "e4", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
            Some("bedrock"),
        ),
        with_driver(
            tokens(run("openrouter", "e5", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
            Some("openrouter"),
        ),
        with_driver(
            tokens(run("unknown", "e6", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
            Some("future-driver"),
        ),
    ];
    let mut q = window();
    q.group_by = vec![UsageDimension::Harness];
    let report = build_usage_rows_report(&q, &records(runs, vec![task("t1", "t1", 6)]), None);
    let groups: std::collections::BTreeMap<&str, (&str, u32)> = report
        .groups
        .iter()
        .map(|group| {
            (
                group.key[0].value.as_str(),
                (group.key[0].label.as_str(), group.measurement.runs_total),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("agy", ("agy", 2)),
            ("claude", ("claude", 1)),
            ("future-driver", ("future-driver", 1)),
            ("opencode", ("opencode", 2)),
        ]
        .into()
    );
}

#[test]
fn model_vendor_groups_claude_models_across_every_driver() {
    let runs = vec![
        with_model(
            with_driver(tokens(run("cc", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("claude")),
            "claude-opus-5-5",
        ),
        with_model(
            with_driver(
                tokens(run("agy3p", "e2", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                Some("agy-3p"),
            ),
            "claude-sonnet-5-5-high",
        ),
        with_model(
            with_driver(tokens(run("kiro", "e3", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("kiro")),
            "claude-sonnet-5.5",
        ),
        with_model(
            with_driver(tokens(run("gemini", "e4", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("agy")),
            "gemini-4-neon-high",
        ),
        with_model(
            with_driver(tokens(run("gpt", "e5", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("codex")),
            "gpt-6-astra",
        ),
        with_model(
            with_driver(tokens(run("grok", "e6", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("grok")),
            "grok-4.6",
        ),
        with_model(
            with_driver(
                tokens(run("deepseek", "e7", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                Some("openrouter"),
            ),
            "deepseek/deepseek-v4.1-flash-1214",
        ),
        with_model(
            with_driver(
                tokens(run("unknown", "e8", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                Some("openrouter"),
            ),
            "some-future-model",
        ),
    ];
    let mut q = window();
    q.group_by = vec![UsageDimension::ModelVendor];
    let report = build_usage_rows_report(&q, &records(runs.clone(), vec![task("t1", "t1", 8)]), None);
    let groups: std::collections::BTreeMap<&str, (&str, u32)> = report
        .groups
        .iter()
        .map(|group| {
            (
                group.key[0].value.as_str(),
                (group.key[0].label.as_str(), group.measurement.runs_total),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("anthropic", ("anthropic", 3)),
            ("deepseek", ("deepseek", 1)),
            ("google", ("google", 1)),
            ("openai", ("openai", 1)),
            ("other", ("other", 1)),
            ("xai", ("xai", 1)),
        ]
        .into()
    );
    assert!(!groups.contains_key("amazon"));

    // The same query as a filter: all Claude models wherever they ran.
    let mut q = window();
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::ModelVendor,
        values: vec!["anthropic".into()],
    }];
    q.group_by = vec![UsageDimension::Driver];
    let report = build_usage_rows_report(&q, &records(runs, vec![task("t1", "t1", 8)]), None);
    let drivers: std::collections::BTreeSet<&str> =
        report.groups.iter().map(|group| group.key[0].value.as_str()).collect();
    assert_eq!(drivers, ["agy-3p", "claude", "kiro"].into());
    assert_eq!(report.overall.runs_total, 3);
}

#[test]
fn model_vendor_recognises_family_aliases_and_o_series_models() {
    assert_eq!(crate::classify::model_vendor("opus"), "anthropic");
    assert_eq!(crate::classify::model_vendor("sonnet"), "anthropic");
    assert_eq!(crate::classify::model_vendor("claude-sonnet-5.5"), "anthropic");
    assert_eq!(crate::classify::model_vendor("gpt-6.1-sol"), "openai");
    assert_eq!(crate::classify::model_vendor("o3-mini"), "openai");
    assert_eq!(crate::classify::model_vendor("gemini-4-neon"), "google");
    assert_eq!(crate::classify::model_vendor("grok-4.6"), "xai");
    assert_eq!(crate::classify::model_vendor("amazon-ergo"), "amazon");
    assert_eq!(crate::classify::model_vendor("global.amazon.ergo-1.0"), "amazon");
    assert_eq!(crate::classify::model_vendor("something-new"), "other");
}

#[test]
fn series_groups_by_harness_and_model_vendor_with_a_recording_boundary() {
    let runs = vec![
        with_model(
            with_driver(
                tokens(run("agy3p", "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                Some("agy-3p"),
            ),
            "claude-sonnet-5-5-high",
        ),
        with_model(
            with_driver(tokens(run("agy", "e2", "t1", BASE_EPOCH_S), 1, 1, 0, 0), Some("agy")),
            "gemini-4-neon-high",
        ),
    ];
    for (dimension, expected) in [
        (UsageDimension::Harness, [("agy", 2)].into()),
        (UsageDimension::ModelVendor, [("anthropic", 1), ("google", 1)].into()),
    ] {
        let q = UsageSeriesQuery::builder()
            .since_epoch_s(BASE_EPOCH_S - 1)
            .until_epoch_s(BASE_EPOCH_S + 100)
            .generated_at_epoch_s(BASE_EPOCH_S + 100)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(RETENTION)
            .group_by(dimension)
            .build();
        let report = build_usage_series_report(
            &q,
            &UsageSeriesRecords {
                runs: runs.clone(),
                tasks: vec![],
                finished_executions: vec![],
            },
            None,
        );
        let groups: std::collections::BTreeMap<&str, u32> = report
            .buckets
            .iter()
            .flat_map(|bucket| &bucket.cells)
            .map(|cell| (cell.group.as_str(), cell.measurement.runs_total))
            .collect();
        assert_eq!(groups, expected);
        if dimension == UsageDimension::Harness {
            assert_eq!(report.group_labels.get("agy").map(String::as_str), Some("agy"));
        }
        assert!(report.coverage.dimension_from_epoch_s.is_some());
    }
}

#[test]
fn model_vendor_distinguishes_mixed_and_synthetic_runs() {
    let runs = [boss_protocol::MIXED_MODEL_SENTINEL, "<synthetic>"]
        .into_iter()
        .enumerate()
        .map(|(index, model)| {
            with_model(
                tokens(run(&format!("r{index}"), "e1", "t1", BASE_EPOCH_S), 1, 1, 0, 0),
                model,
            )
        })
        .collect();
    let mut q = window();
    q.group_by = vec![UsageDimension::ModelVendor];
    let records = records(runs, vec![task("t1", "t1", 2)]);
    let report = build_usage_rows_report(&q, &records, None);
    let groups: std::collections::BTreeSet<&str> =
        report.groups.iter().map(|group| group.key[0].value.as_str()).collect();
    assert_eq!(groups, ["mixed", "(none)"].into());
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::ModelVendor,
        values: vec!["mixed".into()],
    }];
    assert_eq!(build_usage_rows_report(&q, &records, None).overall.runs_total, 1);
}
