//! End-to-end comparison measurements include DB reads, aggregation and reply encoding.
use super::super::tests::{make_session_sink, test_services};
use super::*;
use std::time::Instant;

#[tokio::test]
async fn experiment_comparison_rpc_at_scale() {
    let (state, _dir) = test_services();
    let steps = {
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
        conn.execute_batch(include_str!(env!("BOSS_EXPERIMENT_SCALE_SQL")))
            .unwrap();
        boss_work_db_test_support::SqliteVmSteps::install(&conn)
    };
    for (label, since) in [("7d", Some(1796700000 - 7 * 86400)), ("all-time", None)] {
        let sink = make_session_sink();
        let dispatch = Dispatch::builder()
            .services(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("comparison-scale")
            .request_id(label)
            .build();
        let start = Instant::now();
        boss_rpc_handler_context::respond(
            dispatch,
            (FrontendRequest::GetExperimentOutcomes {
                experiment: Some("claude_lean_environment_v2".into()),
                since_epoch_s: since,
                until_epoch_s: None,
                reached_stage: false,
            })
            .try_into()
            .unwrap(),
            handle_get_experiment_outcomes,
        )
        .await;
        sink.close();
        let response = sink.next().await.unwrap();
        let FrontendEvent::ExperimentOutcomesReport { report } = &response.payload else {
            panic!("expected experiment comparison");
        };
        assert_eq!(report.outcomes.arms.len(), 2);
        // 5,000 seeded families open one per `i % 365` day bucket; arms alternate by parity.
        let expected: u64 = if since.is_some() { 111 } else { 5_000 };
        let durations = report.outcomes.execution_durations.as_ref().unwrap();
        assert!(
            !durations
                .report
                .notes
                .iter()
                .any(|note| note.code == "duration_ledger_detail_unavailable")
        );
        let off_stage = durations
            .exclusions
            .iter()
            .find(|exclusion| exclusion.reason == "execution_outside_affected_stage")
            .expect("off-stage executions counted at 5,000-family scale");
        assert_eq!(off_stage.executions, expected * 3);
        let total: u64 = report.outcomes.arms.iter().map(|arm| arm.outcomes.families).sum();
        assert_eq!(total, expected);
        for arm in &report.outcomes.arms {
            assert!((arm.outcomes.families).abs_diff(expected / 2) <= 1);
        }
        let encoded = serde_json::to_vec(&response.payload).unwrap();
        let elapsed = start.elapsed();
        let vm_steps = steps.take();
        eprintln!(
            "COMPARISON RPC {label}: {elapsed:?}, {vm_steps} VM steps, {} bytes",
            encoded.len()
        );
        // Keep the RPC's database work bounded even when shared CI load makes
        // its elapsed time exceed an otherwise healthy unloaded measurement.
        // Family comparison is 1,902,000 (7d) / 8,521,000 (all-time). Duration
        // projection of the enrolled cohort must stay inside the remaining
        // budget; the all-time limit rejects a full-fleet duration scan.
        let budget = if since.is_some() { 2_400_000 } else { 9_800_000 };
        assert!(vm_steps > 0, "the RPC's production connection must be measured");
        assert!(vm_steps < budget, "{label}: {vm_steps} VM steps (budget {budget})");
    }
}
