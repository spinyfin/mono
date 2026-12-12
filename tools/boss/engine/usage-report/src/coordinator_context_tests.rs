//! Coordinator peak context, compactions and inbound-message turns, folded from
//! hourly slices with the worker definitions.

use super::*;

const SESSION_A: &str = "coordinator:a";
const SESSION_B: &str = "coordinator:b";

/// One coordinator hour slice with the figures a capture would store.
/// A slice with no rounds is the production event-only shape: every token
/// class NULL, matching `context_figures_are_summed_per_slice_and_event_slices_stay_tokenless`.
fn slice(
    id: &str,
    session: &str,
    created: i64,
    rounds: Option<i64>,
    peak: Option<i64>,
    compactions: Option<i64>,
    inbound: Option<i64>,
) -> UsageRunRecord {
    let mut record = run(id, session, session, created);
    if rounds.is_some() {
        record = tokens(record, 1_000, 100, 0, 9_000);
    }
    record.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.into();
    record.rounds = rounds;
    record.peak_context_tokens = peak;
    record.compactions = compactions;
    record.inbound_turns = inbound;
    record.experiment_arms = Some("{}".into());
    record
}

fn coordinator_session<'a>(report: &'a TokenUsageRowsReport, session: &str) -> &'a boss_protocol::ExecutionUsageNode {
    report
        .taskless
        .iter()
        .find(|execution| execution.execution_id == session)
        .expect("the coordinator session is listed")
}

#[test]
fn a_days_figures_follow_the_worker_definitions() {
    let day0 = BASE_EPOCH_S - BASE_EPOCH_S.rem_euclid(DAY) + DAY;
    let report = build(
        &query(BASE_EPOCH_S - 2 * DAY, BASE_EPOCH_S + 5 * DAY),
        &records(
            vec![
                // The coordinator itself: a peak, a compaction and two inbound turns.
                slice("a1", SESSION_A, day0 + 3_600, Some(4), Some(173_801), Some(1), Some(2)),
                // A subagent slice: calls, but never the coordinator's prompt.
                slice("a2", SESSION_A, day0 + 3_601, Some(2), Some(0), Some(0), Some(0)),
                // An event-only slice: no calls, one more compaction.
                slice("a3", SESSION_A, day0 + 7_200, None, None, Some(1), Some(0)),
                // The next day: a call whose prompt size was missing.
                slice("a4", SESSION_A, day0 + DAY + 60, Some(3), None, Some(0), Some(5)),
            ],
            Vec::new(),
        ),
    );

    let session = coordinator_session(&report, SESSION_A);
    let days = &session.coordinator_days;
    assert_eq!(days.len(), 2);
    assert_eq!(days[0].day_start_epoch_s, day0);
    assert_eq!(
        days[0].peak_context_tokens,
        Some(173_801),
        "max over slices, subagent zero is neutral"
    );
    assert_eq!(days[0].compactions, Some(2));
    assert_eq!(days[0].inbound_turns, Some(2));
    assert_eq!(days[0].experiment_arms.as_deref(), Some("{}"));
    assert_eq!(days[1].day_start_epoch_s, day0 + DAY);
    assert_eq!(
        days[1].peak_context_tokens, None,
        "an unknown call may have been the largest"
    );
    assert_eq!(days[1].compactions, Some(0), "a measured zero stays zero");
    assert_eq!(days[1].inbound_turns, Some(5));

    let session_ctx = session
        .coordinator_context
        .as_ref()
        .expect("coordinator session carries per-session context summary");
    assert_eq!(
        session_ctx.peak_context_tokens, None,
        "an unknown call on day 2 leaves the session peak unknown rather than reporting day 1's peak"
    );
    assert_eq!(session_ctx.compactions, Some(2));
    assert_eq!(session_ctx.inbound_turns, Some(7));
    assert_eq!(session_ctx.sessions, 1);
    assert_eq!(
        report.coverage.runs_unmeasured, 0,
        "the event-only slice is not an unmeasured run"
    );
    assert_eq!(report.overall.runs_unmeasured, 0);
}

#[test]
fn a_slice_captured_before_the_figures_existed_makes_them_unknown_not_zero() {
    let report = build(
        &window(),
        &records(
            vec![
                slice("legacy", SESSION_A, BASE_EPOCH_S, Some(3), None, None, None),
                slice(
                    "current",
                    SESSION_A,
                    BASE_EPOCH_S + 10,
                    Some(2),
                    Some(40_000),
                    Some(1),
                    Some(1),
                ),
            ],
            Vec::new(),
        ),
    );
    let days = &coordinator_session(&report, SESSION_A).coordinator_days;
    assert_eq!(days.len(), 1);
    assert_eq!(days[0].peak_context_tokens, None);
    assert_eq!(days[0].compactions, None);
    assert_eq!(days[0].inbound_turns, None);
    let summary = report.coordinator_context.expect("coordinator context");
    assert_eq!(summary.compactions, None);
    assert_eq!(summary.peak_context_tokens, None);
}

#[test]
fn the_window_total_still_equals_the_sum_of_its_parts() {
    let worker = tokens(run("r_worker", "e_worker", "t1", BASE_EPOCH_S), 100, 20, 10, 200);
    let report = build(
        &window(),
        &records(
            vec![
                worker,
                slice(
                    "a1",
                    SESSION_A,
                    BASE_EPOCH_S + 10,
                    Some(4),
                    Some(173_801),
                    Some(1),
                    Some(2),
                ),
                slice(
                    "b1",
                    SESSION_B,
                    BASE_EPOCH_S + 20,
                    Some(2),
                    Some(50_000),
                    Some(0),
                    Some(3),
                ),
                slice("b2", SESSION_B, BASE_EPOCH_S + 7_000, None, None, Some(2), Some(0)),
            ],
            vec![task("t1", "t1", 1)],
        ),
    );

    let summary = report.coordinator_context.clone().expect("coordinator context");
    assert_eq!(summary.sessions, 2);
    assert_eq!(summary.peak_context_tokens, Some(173_801));
    assert_eq!(summary.compactions, Some(3));
    assert_eq!(summary.inbound_turns, Some(5));

    let coordinator = report.coordinator_measurement.clone().expect("coordinator measurement");
    let worker_tokens: i64 = report
        .tasks
        .iter()
        .flat_map(|task| &task.executions)
        .map(|execution| execution.measurement.total_tokens)
        .sum();
    let session_tokens: i64 = report
        .taskless
        .iter()
        .map(|execution| execution.measurement.total_tokens)
        .sum();
    assert_eq!(report.overall.total_tokens, worker_tokens + session_tokens);
    assert_eq!(
        coordinator.total_tokens, session_tokens,
        "the new figures add no tokens"
    );
    assert_eq!(
        coordinator.total_tokens,
        2 * 10_100,
        "the event-only slice adds no tokens"
    );
    assert_eq!(
        coordinator.runs_unmeasured, 0,
        "a tokenless event slice is not an unmeasured coordinator run"
    );
    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.coverage.runs_unmeasured, 0);
    assert_eq!(
        report.coverage.runs_total, 3,
        "worker plus two token-bearing coordinator slices; the event-only slice is out of coverage"
    );

    let session_b = coordinator_session(&report, SESSION_B);
    assert_eq!(session_b.runs.len(), 2, "the event-only slice is still listed");
    assert_eq!(session_b.runs[1].coverage, boss_protocol::RunCoverage::Unmeasured);
    assert_eq!(session_b.runs[1].total_tokens, None);
    assert_eq!(session_b.measurement.runs_total, 1);
    assert_eq!(session_b.measurement.runs_unmeasured, 0);
    assert_eq!(session_b.coordinator_days[0].compactions, Some(2));
}

#[test]
fn an_event_only_coordinator_slice_does_not_count_as_an_unmeasured_run() {
    let mut recs = records(
        vec![
            tokens(run("r_worker", "e_worker", "t1", BASE_EPOCH_S), 100, 20, 10, 200),
            slice(
                "a1",
                SESSION_A,
                BASE_EPOCH_S + 10,
                Some(4),
                Some(173_801),
                Some(1),
                Some(2),
            ),
            // Production shape: rounds None, every token class NULL.
            slice("a2", SESSION_A, BASE_EPOCH_S + 7_000, None, None, Some(1), Some(0)),
        ],
        vec![task("t1", "t1", 1)],
    );
    let report = build(&window(), &recs);

    assert_eq!(report.overall.runs_unmeasured, 0);
    assert_eq!(report.coverage.runs_unmeasured, 0);
    let coordinator = report
        .coordinator_measurement
        .as_ref()
        .expect("coordinator measurement");
    assert_eq!(coordinator.runs_unmeasured, 0);
    assert_eq!(coordinator.runs_measured, 1);
    assert_eq!(coordinator.total_tokens, 10_100);
    assert_eq!(
        report
            .coordinator_context
            .as_ref()
            .expect("coordinator context")
            .compactions,
        Some(2)
    );
    assert_eq!(
        coordinator_session(&report, SESSION_A).runs[1].coverage,
        boss_protocol::RunCoverage::Unmeasured,
        "the slice itself still has no token classes"
    );

    // Attribute the same slices to a task to exercise its spend-class buckets.
    for run in &mut recs.runs {
        run.owning_task_id = Some("t1".into());
    }
    let attributed = build(&window(), &recs);
    let buckets = &attributed.tasks[0].by_spend_class;
    assert!(buckets.iter().all(|bucket| bucket.measurement.runs_unmeasured == 0));
    assert_eq!(
        buckets.iter().map(|bucket| bucket.measurement.runs_total).sum::<u32>(),
        attributed.overall.runs_total
    );
}

#[test]
fn run_rows_carry_inbound_turns_and_workers_carry_none() {
    let report = build(
        &window(),
        &records(
            vec![
                tokens(run("r_worker", "e_worker", "t1", BASE_EPOCH_S), 100, 20, 10, 200),
                slice(
                    "a1",
                    SESSION_A,
                    BASE_EPOCH_S + 10,
                    Some(4),
                    Some(173_801),
                    Some(1),
                    Some(2),
                ),
            ],
            vec![task("t1", "t1", 1)],
        ),
    );
    let run_row = &coordinator_session(&report, SESSION_A).runs[0];
    assert_eq!(run_row.inbound_turns, Some(2));
    assert_eq!(run_row.compactions, Some(1));
    assert_eq!(run_row.peak_context_tokens, Some(173_801));
    assert_eq!(
        report.overall_calls.runs_with_peak_context, 0,
        "coordinator slices stay out of the per-run peak statistics"
    );
    assert_eq!(report.overall_calls.runs_with_compactions_recorded, 0);
    let worker = &report.tasks[0].executions[0].runs[0];
    assert_eq!(worker.inbound_turns, None);
    assert!(report.tasks[0].executions[0].coordinator_days.is_empty());
}

#[test]
fn a_slice_of_only_subagent_calls_shows_no_peak() {
    let report = build(
        &window(),
        &records(
            vec![slice(
                "a1",
                SESSION_A,
                BASE_EPOCH_S + 10,
                Some(2),
                Some(0),
                Some(0),
                Some(0),
            )],
            Vec::new(),
        ),
    );
    assert_eq!(
        coordinator_session(&report, SESSION_A).runs[0].peak_context_tokens,
        None
    );
    assert_eq!(
        coordinator_session(&report, SESSION_A).coordinator_days[0].peak_context_tokens,
        None
    );
}

#[test]
fn arms_group_and_filter_coordinator_usage_by_the_existing_dimension() {
    let mut enrolled = slice(
        "a1",
        SESSION_A,
        BASE_EPOCH_S + 10,
        Some(4),
        Some(90_000),
        Some(0),
        Some(1),
    );
    enrolled.experiment_arms = Some(r#"{"coordinator_size_rotation":"treatment"}"#.into());
    let mut query = window();
    query.group_by = vec![UsageDimension::ExperimentArm];
    let report = build(
        &query,
        &records(
            vec![
                enrolled,
                slice(
                    "b1",
                    SESSION_B,
                    BASE_EPOCH_S + 20,
                    Some(2),
                    Some(50_000),
                    Some(2),
                    Some(3),
                ),
                // Captured before arms were recorded.
                {
                    let mut old = slice(
                        "c1",
                        "coordinator:c",
                        BASE_EPOCH_S + 30,
                        Some(1),
                        Some(1_000),
                        Some(0),
                        Some(0),
                    );
                    old.experiment_arms = None;
                    old
                },
            ],
            Vec::new(),
        ),
    );
    let by_arm: std::collections::BTreeMap<String, _> = report
        .groups
        .iter()
        .map(|group| {
            (
                group.key[0].value.clone(),
                group.coordinator_context.clone().expect("context"),
            )
        })
        .collect();
    assert_eq!(by_arm.len(), 3);
    assert_eq!(
        by_arm[r#"{"coordinator_size_rotation":"treatment"}"#].peak_context_tokens,
        Some(90_000)
    );
    assert_eq!(by_arm["{}"].compactions, Some(2));
    assert_eq!(by_arm["not_recorded"].sessions, 1);
}

#[test]
fn journal_context_reading_without_completed_call_contributes_to_peak() {
    let report = build(
        &query(BASE_EPOCH_S - DAY, BASE_EPOCH_S + DAY),
        &records(
            vec![slice(
                "reading",
                SESSION_A,
                BASE_EPOCH_S,
                None,
                Some(900_000),
                Some(1),
                Some(0),
            )],
            vec![],
        ),
    );
    let summary = report.bg_coordinator_context.as_ref();
    assert!(summary.is_none());
    let day = &coordinator_session(&report, SESSION_A).coordinator_days[0];
    assert_eq!(day.peak_context_tokens, Some(900_000));
    assert_eq!(day.compactions, Some(1));
}

#[test]
fn coordinator_context_days_use_the_client_zone() {
    let ts = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp();
    for (start, evening, next) in [
        ("2026-03-08T06:00:00Z", "2026-03-09T04:00:00Z", "2026-03-09T05:00:00Z"),
        ("2026-11-01T05:00:00Z", "2026-11-02T05:00:00Z", "2026-11-02T06:00:00Z"),
    ] {
        let (start, evening, next) = (ts(start), ts(evening), ts(next));
        let mut request = query(start, next + 3600);
        request.time_zone = Some("America/Chicago".into());
        let report = build(
            &request,
            &records(
                vec![
                    slice("a", SESSION_A, evening, Some(1), Some(100), Some(1), Some(2)),
                    slice("b", SESSION_A, next, Some(1), Some(200), Some(3), Some(4)),
                ],
                Vec::new(),
            ),
        );
        let days = &coordinator_session(&report, SESSION_A).coordinator_days;
        assert_eq!(days[0].day_start_epoch_s, start);
        assert_eq!(days[0].compactions, Some(1));
        assert_eq!(days[1].day_start_epoch_s, next);
        assert_eq!(days[1].compactions, Some(3));
    }
}
