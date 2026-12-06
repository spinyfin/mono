//! Isolated-engine persistence for host-timing sessions, samples, and
//! availability bounds.
//!
//! Spins a real `serve()` against a temp socket and on-disk DB so startup,
//! orderly Shutdown RPC, and crash-style abort recover the ledger through
//! bounded window queries. Does not claim crash or sleep edges the sampler
//! did not observe.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use boss_client::{BossClient, wait_for_socket};
use boss_engine::app::serve;
use boss_engine::config::{RuntimeConfig, WorkConfig};
use boss_engine::work::{
    EngineAvailabilityKind, EngineHostSession, EngineHostSessionExitKind, HostClockSampleTrigger,
    HostTimingWindowQuery, WorkDb,
};
use boss_protocol::{FrontendEvent, FrontendRequest};

mod common;
use common::{STARTUP_TIMEOUT, TestEngine, TestEngineOptions};

fn all_samples() -> HostTimingWindowQuery {
    HostTimingWindowQuery::builder()
        .host_id("local")
        .start_wall_unix_ms(0)
        .end_wall_unix_ms(i64::MAX)
        .build()
}

async fn wait_for_session(db: &WorkDb) -> Result<EngineHostSession> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(session) = db.latest_engine_host_session("local")? {
            return Ok(session);
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("engine never persisted a host-timing session"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn isolated_engine_orderly_shutdown_persists_confirmed_session() -> Result<()> {
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        with_control_token: true,
        ..Default::default()
    })
    .await?;

    let db = WorkDb::open(engine.db_path.clone())?;
    let since = db
        .host_timing_since()?
        .ok_or_else(|| anyhow!("fresh isolated DB must stamp host_timing_since"))?;
    assert!(since > 0);
    let live = wait_for_session(&db).await?;
    assert_eq!(live.exit_kind, EngineHostSessionExitKind::Live);
    let samples = db.list_host_clock_samples(all_samples())?;
    assert!(
        samples
            .iter()
            .any(|sample| sample.trigger == HostClockSampleTrigger::Startup),
        "startup sample missing: {samples:?}"
    );

    let parsed = engine.read_token()?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    match client
        .send_request(&FrontendRequest::Shutdown {
            token: parsed.token.clone(),
        })
        .await?
    {
        FrontendEvent::ShutdownAccepted => {}
        other => return Err(anyhow!("expected ShutdownAccepted, got {other:?}")),
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !boss_client::engine_socket_reachable(engine.socket_str()).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let closed = WorkDb::open(engine.db_path.clone())?
        .latest_engine_host_session("local")?
        .ok_or_else(|| anyhow!("session missing after orderly shutdown"))?;
    assert_eq!(closed.exit_kind, EngineHostSessionExitKind::OrderlyShutdown);
    assert!(closed.shutdown_wall_unix_ms.is_some());
    let shutdown_samples = WorkDb::open(engine.db_path.clone())?.list_host_clock_samples(all_samples())?;
    assert!(
        shutdown_samples
            .iter()
            .any(|sample| sample.trigger == HostClockSampleTrigger::Shutdown),
        "shutdown sample missing: {shutdown_samples:?}"
    );
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn isolated_engine_crash_restart_records_uncertain_availability() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db_path = temp.path().join("state.db");
    let first_socket = temp.path().join("engine-1.sock");
    let work = WorkConfig::builder()
        .cwd(temp.path().to_path_buf())
        .db_path(db_path.clone())
        .tmux_socket_path(temp.path().join("tmux.sock"))
        .build();
    let cfg = Arc::new(RuntimeConfig::from_parts(work, None));
    let first_join = tokio::spawn({
        let cfg = Arc::clone(&cfg);
        let socket = first_socket.clone();
        async move { serve(cfg, socket, None, None, None, None).await }
    });
    if !wait_for_socket(first_socket.to_str().unwrap(), STARTUP_TIMEOUT).await {
        first_join.abort();
        let _ = first_join.await;
        return Err(anyhow!("first isolated engine never bound"));
    }

    let db = WorkDb::open(db_path.clone())?;
    let live = wait_for_session(&db).await?;
    assert_eq!(live.exit_kind, EngineHostSessionExitKind::Live);
    let last_observed = live.last_observed_wall_unix_ms;
    drop(db);

    first_join.abort();
    let _ = first_join.await;

    let after_crash = WorkDb::open(db_path.clone())?
        .latest_engine_host_session("local")?
        .ok_or_else(|| anyhow!("live session must survive an abort"))?;
    assert_eq!(after_crash.exit_kind, EngineHostSessionExitKind::Live);

    let second_socket = temp.path().join("engine-2.sock");
    let second_join = tokio::spawn({
        let cfg = Arc::clone(&cfg);
        let socket = second_socket.clone();
        async move { serve(cfg, socket, None, None, None, None).await }
    });
    if !wait_for_socket(second_socket.to_str().unwrap(), STARTUP_TIMEOUT).await {
        second_join.abort();
        let _ = second_join.await;
        return Err(anyhow!("restarted isolated engine never bound"));
    }

    let restarted = WorkDb::open(db_path.clone())?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let intervals = loop {
        let intervals = restarted.list_engine_availability_intervals(all_samples())?;
        if !intervals.is_empty() {
            break intervals;
        }
        if Instant::now() >= deadline {
            second_join.abort();
            let _ = second_join.await;
            return Err(anyhow!("restart did not persist an availability interval"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    second_join.abort();
    let _ = second_join.await;

    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0].kind, EngineAvailabilityKind::UncertainExit);
    assert!(!intervals[0].confirmed);
    assert_eq!(intervals[0].lower_bound_wall_unix_ms, last_observed);
    let samples = restarted.list_host_clock_samples(all_samples())?;
    assert!(
        samples
            .iter()
            .any(|sample| sample.trigger == HostClockSampleTrigger::Recovery),
        "crash recovery must copy last-observed rather than invent a crash edge: {samples:?}"
    );
    Ok(())
}
