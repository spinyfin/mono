//! `boss engine status --json` carries the running engine's post-bind
//! startup ledger so a launch gap can be attributed without log access.

use anyhow::Result;

use common::run_boss;
use harness::TestEngine;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_status_json_includes_post_bind_startup_ledger() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let status = run_boss(engine.socket_str(), &["engine", "status"])?;
    assert_eq!(status["running"], true);
    let ledger = status
        .get("post_bind_startup")
        .expect("running engine must expose the post-bind startup ledger");
    assert_eq!(ledger["phase"], "post_bind");
    let total_ms = ledger["total_ms"].as_u64().expect("total_ms is a number");
    let steps = ledger["steps"].as_array().expect("steps is an array");
    assert!(
        !steps.is_empty(),
        "post-bind ledger must name at least the accept-loop start: {ledger}"
    );
    let last = steps.last().expect("non-empty steps");
    assert_eq!(last["name"], "accept_loop_start");
    assert!(last["since_phase_start_ms"].as_u64().unwrap() <= total_ms);
    for step in steps {
        assert!(step["name"].as_str().is_some_and(|name| !name.is_empty()), "{step}");
        assert!(step["step_ms"].as_u64().is_some(), "{step}");
        assert!(step["since_phase_start_ms"].as_u64().is_some(), "{step}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_status_json_omits_ledger_when_the_engine_is_stopped() -> Result<()> {
    let socket = format!("/tmp/boss-engine-status-missing-{}.sock", std::process::id());
    let status = run_boss(&socket, &["engine", "status"])?;
    assert_eq!(status["running"], false);
    assert!(
        status.get("post_bind_startup").is_none(),
        "stopped engine status must not invent a ledger: {status}"
    );
    Ok(())
}
