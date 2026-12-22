use super::*;

#[test]
fn compact_build_report_includes_receipts_and_all_retry_tokens_in_primary_stage() {
    let key = boss_feature_flags::flags::compact_build_output_v1::COMPACT_BUILD_OUTPUT_EXPERIMENT;
    let focus = boss_feature_flags::ExperimentKey::COMPACT_BUILD_OUTPUT_V1.spec().focus;
    let mut treated = family(&[arm_val(TREATMENT)]);
    treated.first_driver = Some("codex".into());
    let mut first = staged_run("first", "filed_work", Some(100));
    first.tool_calls_json = Some(
        boss_protocol::RunToolCalls::builder()
            .compact_build(boss_protocol::CompactBuildUsage {
                invocations: 2,
                summaries: 1,
                fallbacks: 1,
                log_reads: 1,
            })
            .build()
            .encode_json(),
    );
    treated.runs = vec![first, staged_run("retry", "filed_work", Some(200))];
    let mut control = family(&[arm_val(CONTROL)]);
    control.first_driver = Some("claude".into());
    let report = build_experiment_outcomes_for_drivers(
        Some(key),
        Some(focus.primary_stage),
        &[treated, control],
        Some(&["claude", "codex"]),
        None,
        None,
    );
    assert_eq!(report.primary_stage.as_deref(), Some("filed_work"));
    assert_eq!(report.arms[0].outcomes.tokens_per_merged_family, Some(300.0));
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("2 invocations, 1 summaries, 1 original-output fallbacks, 1 full-log reads"))
    );
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("1 runs observed, 1 unknown"))
    );
}

#[test]
fn compact_build_receipts_include_revisions_and_exclude_investigations() {
    let mut treated = family(&[arm_val(TREATMENT)]);
    let mut revision = staged_run("revision", "ci_fix_revision", Some(10));
    revision.execution_kind = "revision_implementation".into();
    revision.tool_calls_json = Some(
        boss_protocol::RunToolCalls::builder()
            .compact_build(boss_protocol::CompactBuildUsage {
                invocations: 1,
                summaries: 1,
                fallbacks: 0,
                log_reads: 1,
            })
            .build()
            .encode_json(),
    );
    let mut investigation = staged_run("investigation", "filed_work", Some(20));
    investigation.execution_kind = "investigation_implementation".into();
    treated.runs = vec![revision, investigation];
    let cohorts = std::collections::BTreeMap::from([(TREATMENT, vec![&treated])]);
    let notes = super::super::compact_build::notes(&cohorts);
    assert!(notes[0].contains("1 invocations, 1 summaries, 0 original-output fallbacks, 1 full-log reads"));
    assert!(notes[0].contains("1 runs observed, 0 unknown"));
}
