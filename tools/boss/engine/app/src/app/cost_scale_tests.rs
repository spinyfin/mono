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
        for arm in &report.outcomes.arms {
            assert_eq!(arm.outcomes.families, if since.is_some() { 400 } else { 1500 });
        }
        let encoded = serde_json::to_vec(&response.payload).unwrap();
        let elapsed = start.elapsed();
        eprintln!("COMPARISON RPC {label}: {elapsed:?}, {} bytes", encoded.len());
        assert!(elapsed < Duration::from_secs(5), "{label}: {elapsed:?}");
    }
}
