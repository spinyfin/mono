//! The publisher exposes the engine's existing experiment decision so a
//! crate that only sees the publisher trait (the merge poller) can ask whether
//! a family is treated. It must agree with the store's own resolution.

use super::*;
use boss_feature_flags::{
    BLOCKING_WAITS_EXPERIMENT, CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG, CI_FIX_STANDARD_TIER_EXPERIMENT,
    TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG,
};

fn publisher_for(state: &Arc<ServerState>) -> BrokerExecutionPublisher {
    BrokerExecutionPublisher::builder()
        .work_db(state.work_db.clone())
        .topic_broker(state.topic_broker.clone())
        .work_revision(state.work_revision.clone())
        .metrics(state.metrics.clone())
        .build()
}

fn store_decision(state: &Arc<ServerState>, key: &str, family: &str) -> bool {
    state
        .feature_flags
        .resolve_experiment_arms(|k| boss_work_db::experiment_bucket(family, k))
        .is_treated(key)
}

/// A family id whose bucket for `key` is below (`treated`) or at/above the
/// 50% split threshold.
fn family_in_arm(key: &str, treated: bool) -> String {
    (0..1000)
        .map(|n| format!("task_family_{n}"))
        .find(|family| (boss_work_db::experiment_bucket(family, key) < 50) == treated)
        .expect("some family lands in each arm")
}

#[test]
fn an_unwired_publisher_and_the_noop_publisher_report_control() {
    let (state, _dir) = test_server_state();
    let publisher = publisher_for(&state);
    assert!(!publisher.experiment_treated(CI_FIX_STANDARD_TIER_EXPERIMENT, "task_a"));
    assert!(!boss_engine_dispatch::coordinator::NoopExecutionPublisher.experiment_treated("anything", "task_a"));
}

#[test]
fn a_wired_publisher_defaults_off_and_matches_the_store_for_treated_control_and_master_off() {
    let (state, _dir) = test_server_state();
    let publisher = publisher_for(&state);
    publisher.set_feature_flags(state.feature_flags.clone());
    let key = CI_FIX_STANDARD_TIER_EXPERIMENT;
    let treated = family_in_arm(key, true);
    let control = family_in_arm(key, false);

    // Shipped inert.
    assert!(!publisher.experiment_treated(key, &treated));

    state.feature_flags.set(key, true).unwrap();
    assert!(publisher.experiment_treated(key, &treated));
    assert!(!publisher.experiment_treated(key, &control));
    for family in [&treated, &control] {
        assert_eq!(
            publisher.experiment_treated(key, family),
            store_decision(&state, key, family)
        );
    }

    // With the split off every family is treated.
    state
        .feature_flags
        .set(CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG, false)
        .unwrap();
    assert!(publisher.experiment_treated(key, &control));

    // The master switch stops it for everyone.
    state.feature_flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    assert!(!publisher.experiment_treated(key, &treated));
    assert!(!publisher.experiment_treated(key, &control));
    assert_eq!(
        publisher.experiment_treated(key, &treated),
        store_decision(&state, key, &treated)
    );
}

#[test]
fn a_family_whose_lane_is_held_by_another_experiment_is_not_treated() {
    let (state, _dir) = test_server_state();
    let publisher = publisher_for(&state);
    publisher.set_feature_flags(state.feature_flags.clone());
    state.feature_flags.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
    state
        .feature_flags
        .set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, true)
        .unwrap();
    let held = TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT;
    for n in 0..50 {
        let family = format!("task_family_{n}");
        assert!(!publisher.experiment_treated(held, &family), "{family}");
        assert_eq!(
            publisher.experiment_treated(held, &family),
            store_decision(&state, held, &family)
        );
    }
    // The holder itself still runs for families in its treatment bucket.
    let holder_treated = family_in_arm(BLOCKING_WAITS_EXPERIMENT, true);
    assert!(publisher.experiment_treated(BLOCKING_WAITS_EXPERIMENT, &holder_treated));
}
