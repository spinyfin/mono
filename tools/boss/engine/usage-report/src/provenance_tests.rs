//! Completeness of aggregates past the listing cap, and the per-execution,
//! deleted and provenance fields and dimensions.

use std::collections::BTreeMap;

use super::*;
use crate::rows::DEFAULT_RUN_CAP;

fn listed_run_count(tasks: &[TaskUsageNode]) -> usize {
    tasks
        .iter()
        .map(|task| task.executions.iter().map(|e| e.runs.len()).sum::<usize>() + listed_run_count(&task.revisions))
        .sum()
}

/// `(runs, total tokens)` per single-level group key.
fn group_totals(report: &TokenUsageRowsReport) -> BTreeMap<&str, (u64, u64)> {
    report
        .groups
        .iter()
        .map(|group| {
            (
                group.key[0].value.as_str(),
                (
                    group.measurement.runs_total.into(),
                    group.measurement.total_tokens.try_into().unwrap(),
                ),
            )
        })
        .collect()
}

#[test]
fn group_and_overall_totals_cover_every_run_past_the_listing_cap() {
    let older = 1_150;
    let total = DEFAULT_RUN_CAP as i64 + older;
    // The oldest runs are all codex, so a cap that reached the figures would
    // lose that group entirely.
    let runs = (0..total)
        .map(|i| {
            let record = tokens(
                run(&format!("r{i:05}"), &format!("e{i:05}"), "t1", BASE_EPOCH_S + i),
                1,
                0,
                0,
                0,
            );
            with_driver(record, Some(if i < older { "codex" } else { "claude" }))
        })
        .collect();
    let records = records(runs, vec![task("t1", "t1", total as u32)]);
    let mut query = window();
    query.group_by = vec![UsageDimension::Driver];

    let report = build(&query, &records);

    assert_eq!(u64::from(report.overall.runs_total), total as u64);
    assert_eq!(u64::from(report.coverage.runs_total), total as u64);
    assert_eq!(
        group_totals(&report),
        [("claude", (5_000, 5_000)), ("codex", (1_150, 1_150))].into()
    );
    assert!(report.truncated);
    assert_eq!((report.runs_matched, report.runs_listed), (6_150, 5_000));
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == crate::note::LISTING_CAPPED)
    );

    query.group_by = Vec::new();
    let tree = build(&query, &records);
    assert_eq!(u64::from(tree.overall.runs_total), total as u64);
    assert_eq!(listed_run_count(&tree.tasks), DEFAULT_RUN_CAP as usize);
}

fn provenance_records() -> UsageWindowRecords {
    let rows = [
        ("filed", "Show a banner", "cli", false),
        ("unstick", "Unstick: Show a banner", "progression:exec_1", false),
        ("restart", "Restart: Show a banner", "progression:exec_2", false),
        ("cifix", "Fix CI", "ci-fix:crm_1", true),
    ];
    let mut runs = Vec::new();
    let mut tasks = Vec::new();
    for (i, (id, name, created_via, deleted)) in rows.into_iter().enumerate() {
        let mut record = run(id, id, id, BASE_EPOCH_S + i as i64);
        record.execution_run_done_outcome = Some("delivered".into());
        runs.push(record);
        let mut item = task(id, id, 1);
        item.name = name.into();
        item.created_via = Some(created_via.into());
        item.deleted = deleted;
        tasks.push(item);
    }
    runs.push(run("taskless", "taskless", "no_such_item", BASE_EPOCH_S + 9));
    records(runs, tasks)
}

#[test]
fn every_execution_and_task_node_carries_status_stage_deletion_and_origin() {
    let report = build(&window(), &provenance_records());

    let node = |id: &str| report.tasks.iter().find(|t| t.task_id == id).unwrap();
    let unstick = node("unstick");
    assert_eq!(unstick.created_via.as_deref(), Some("progression:exec_1"));
    assert_eq!(unstick.created_via_origin.as_deref(), Some("progression:unstick"));
    assert!(!unstick.deleted);
    assert_eq!(
        node("restart").created_via_origin.as_deref(),
        Some("progression:restart")
    );
    assert!(node("cifix").deleted);

    let execution = &node("cifix").executions[0];
    assert_eq!(execution.execution_status.as_deref(), Some("completed"));
    assert_eq!(execution.end_reason.as_deref(), Some("completed:delivered"));
    assert_eq!(execution.pipeline_stage.as_deref(), Some("ci_fix_revision"));
    assert_eq!(execution.deleted, Some(true));
    assert_eq!(execution.created_via.as_deref(), Some("ci-fix:crm_1"));
    assert_eq!(execution.created_via_origin.as_deref(), Some("ci-fix"));

    let taskless = &report.taskless[0];
    assert_eq!(taskless.execution_status.as_deref(), Some("completed"));
    assert_eq!(taskless.end_reason.as_deref(), Some("completed:undeclared"));
    assert!(taskless.pipeline_stage.is_some());
    assert_eq!(taskless.deleted, None);
    assert_eq!(taskless.created_via_origin, None);
}

#[test]
fn deleted_and_created_via_group_and_filter_runs() {
    let records = provenance_records();
    let runs_by_value = |dimension: &str| {
        let mut query = window();
        query.group_by = vec![dimension.parse().unwrap()];
        let report = build(&query, &records);
        group_totals(&report)
            .into_iter()
            .map(|(value, (runs, _))| (value.to_owned(), runs))
            .collect::<BTreeMap<_, _>>()
    };
    let expected = |rows: &[(&str, u64)]| {
        rows.iter()
            .map(|(value, runs)| ((*value).to_owned(), *runs))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(
        runs_by_value("deleted"),
        expected(&[("false", 3), ("true", 1), ("(none)", 1)])
    );
    assert_eq!(
        runs_by_value("created_via"),
        expected(&[
            ("ci-fix", 1),
            ("cli", 1),
            ("progression:restart", 1),
            ("progression:unstick", 1),
            ("(none)", 1),
        ])
    );

    let matching = |dimension: UsageDimension, value: &str| {
        let mut query = window();
        query.filters = vec![UsageFilter {
            dimension,
            values: vec![value.into()],
        }];
        build(&query, &records)
            .tasks
            .into_iter()
            .map(|task| task.task_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(matching(UsageDimension::Deleted, "true"), ["cifix"]);
    assert_eq!(matching(UsageDimension::CreatedVia, "progression:unstick"), ["unstick"]);
}
