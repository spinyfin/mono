//! End-to-end comparison measurements include DB reads, aggregation and reply encoding.
use super::super::tests::{make_session_sink, test_server_state};
use super::*;
use std::time::{Duration, Instant};

#[tokio::test]
async fn experiment_comparison_rpc_at_scale() {
    let (state, _dir) = test_server_state();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL"))).unwrap();
        conn.execute_batch(include_str!(env!("BOSS_EXPERIMENT_SCALE_SQL")))
            .unwrap();
    }
    for (label, since) in [("7d", Some(1796700000 - 7 * 86400)), ("all-time", None)] {
        let sink = make_session_sink();
        let dispatch = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("comparison-scale")
            .request_id(label)
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build();
        let start = Instant::now();
        handle_get_experiment_outcomes(
            dispatch,
            FrontendRequest::GetExperimentOutcomes {
                experiment: Some("claude_lean_environment_v2".into()),
                since_epoch_s: since,
                until_epoch_s: None,
                reached_stage: false,
            },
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
        let total: u64 = report.outcomes.arms.iter().map(|arm| arm.outcomes.families).sum();
        assert_eq!(total, expected);
        for arm in &report.outcomes.arms {
            assert!((arm.outcomes.families).abs_diff(expected / 2) <= 1);
        }
        let encoded = serde_json::to_vec(&response.payload).unwrap();
        let elapsed = start.elapsed();
        eprintln!("COMPARISON RPC {label}: {elapsed:?}, {} bytes", encoded.len());
        // The unfixed fallback query takes ~94 s on this fixture; see
        // `family_outcomes_scale_tests` for the measured fixed timings. End to end the
        // RPC measured ~0.07 s (7d) and ~1.3 s (all-time) on an unloaded machine.
        let budget = if since.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(4)
        };
        assert!(elapsed < budget, "{label}: {elapsed:?}");
    }
}
