//! Fault injection that must retain access to the private hung-worker mutex.
use super::*;

#[tokio::test]
async fn refresh_worker_liveness_recovers_from_poisoned_hung_mutex() {
    let (state, _dir) = super::tests::test_server_state();
    let _execution = boss_engine_app_test_support::worker_helpers::seed_semantic_worker(&state, 1);
    let poisoned_state = Arc::clone(&state);
    let _ = std::thread::spawn(move || {
        let mut guard = poisoned_state.hung_workers.lock().unwrap();
        guard.insert("stale-run".into(), ("stale-item".into(), None));
        panic!("simulate panic while holding hung_workers mutex");
    })
    .join();
    assert!(state.hung_workers.is_poisoned());

    state
        .refresh_worker_liveness()
        .await
        .expect("poisoned hung_workers mutex should recover without panicking");
    assert!(!state.hung_workers.is_poisoned());
    assert!(
        !state.hung_workers.lock().unwrap().contains_key("stale-run"),
        "poison recovery should clear stale snapshot entries before reconciling"
    );
}
