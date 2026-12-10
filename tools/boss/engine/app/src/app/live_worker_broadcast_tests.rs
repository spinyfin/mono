use super::*;
use crate::app::tests::{make_session_sink, test_server_state_with_fakes};
use boss_engine_runtime::events_socket::IncomingHookEvent;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_protocol::{FrontendEvent, RequestExecutionInput, WorkerEvent};
use boss_work_db::db_diagnostics::read_volume::measure;
use std::sync::Arc;

const WORKERS: u8 = 32;
const ROUNDS: usize = 8;
// Measured with 256 changed hooks across 32 normally routed workers: eight
// statements per snapshot and 2.25 per hook (including hook dispatch), versus
// 10 per hook when every hook builds inline. Allow 11% per-hook headroom, but
// pin snapshot reads so even one new statement requires a visible budget edit.
// To change these budgets, re-run this test with --nocapture and document the
// before/after measurements and reason for the added reads in review.
const MAX_STATEMENTS_PER_SNAPSHOT: u64 = 8;
const MAX_STATEMENTS_PER_HOOK: f64 = 2.5;
const MAX_BUILDS_PER_SECOND: usize = 4;

fn workers(state: &ServerState) -> Vec<String> {
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "broadcast budget", Some("git@example.com:board.git"));
    (1..=WORKERS)
        .map(|slot| {
            let chore = create_test_chore_manual(db, product.id.clone(), &format!("worker {slot}"));
            let execution = db
                .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
                .unwrap();
            db.start_execution_run(
                &execution.id,
                "worker",
                "repo",
                "lease",
                "workspace",
                "/tmp/board-budget",
            )
            .unwrap();
            state.live_worker_states.register_spawn_with_capabilities(
                slot,
                &execution.id,
                "claude-opus-4-7",
                4242,
                Some(boss_protocol::WorkItemBinding {
                    work_item_id: chore.id,
                    work_item_name: chore.name,
                    execution_id: execution.id.clone(),
                }),
                true,
                boss_engine_live_worker_state::LiveSpawnRouting::new("main", execution.kind.as_str()),
            );
            state.worker_registry.register_run_slot(&execution.id, slot);
            execution.id
        })
        .collect()
}

async fn hook(state: &Arc<ServerState>, run: &str, round: usize) -> u64 {
    let event = IncomingHookEvent::for_test(
        WorkerEvent::PreToolUse {
            session_id: "budget-session".into(),
            tool_name: format!("tool-{round}"),
            tool_input: serde_json::Value::Null,
        },
        Some(run.into()),
        None,
    );
    // measure is thread-local: wrap each poll, never an await, to avoid
    // charging unrelated tasks or missing reads after a yield.
    let mut dispatch = std::pin::pin!(crate::app::dispatch_live_worker_state(state, &event));
    let mut statements = 0;
    std::future::poll_fn(|cx| {
        let (result, reads) = measure(|| dispatch.as_mut().poll(cx));
        statements += reads.statements;
        result
    })
    .await;
    statements
}

#[tokio::test(start_paused = true)]
async fn hook_burst_cost_budget() {
    let (state, _dir) = test_server_state_with_fakes();
    let runs = workers(&state);
    let sink = make_session_sink();
    state.topic_broker.register_session("budget", sink.clone()).await;
    state
        .topic_broker
        .subscribe("budget", &[TOPIC_WORKER_LIVE_STATES.into()])
        .await;
    // Keep virtual time under explicit control while real blocking jobs run.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    state.broadcast_live_worker_states().await;
    sink.next().await.unwrap();
    state
        .background
        .live_worker_broadcast
        .observations
        .lock()
        .unwrap()
        .clear();
    let mut hook_statements = 0;
    let mut baseline_statements = 0;
    for round in 0..ROUNDS {
        for run in &runs {
            hook_statements += hook(&state, run, round).await;
            // The old path rebuilt inline on every changed hook. Measure the
            // identical fresh snapshot against the same database and workers.
            let (_, reads) = measure(|| state.live_worker_board_snapshot());
            baseline_statements += reads.statements;
        }
        assert_eq!(
            state
                .background
                .live_worker_broadcast
                .observations
                .lock()
                .unwrap()
                .len(),
            round,
            "cooldown must hold across idle bursts"
        );
        tokio::time::advance(LIVE_WORKER_BROADCAST_INTERVAL).await;
        let envelope = sink.next().await.unwrap();
        let FrontendEvent::WorkerLiveStatesList { states, .. } = envelope.payload else {
            panic!("board frame")
        };
        assert_eq!(states.len(), usize::from(WORKERS));
        assert!(
            states
                .iter()
                .all(|s| s.current_tool.as_deref() == Some(&format!("tool-{round}")))
        );
    }
    clock_guard.abort();
    let observations = state.background.live_worker_broadcast.observations.lock().unwrap();
    let hooks = usize::from(WORKERS) * ROUNDS;
    let statements: u64 = observations.iter().map(|(_, count)| count).sum();
    eprintln!(
        "board cost: hooks={hooks}, before builds/hook=1, before statements/hook={}, after builds/hook={}, after statements/hook={}, hook-only statements/hook={}, snapshot statements={:?}",
        (baseline_statements + hook_statements) as f64 / hooks as f64,
        observations.len() as f64 / hooks as f64,
        (statements + hook_statements) as f64 / hooks as f64,
        hook_statements as f64 / hooks as f64,
        observations.iter().map(|(_, count)| count).collect::<Vec<_>>()
    );
    assert_eq!(observations.len(), ROUNDS);
    for pair in observations.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= LIVE_WORKER_BROADCAST_INTERVAL);
    }
    for (start, _) in observations.iter() {
        assert!(
            observations
                .iter()
                .filter(|(at, _)| *at >= *start && *at < *start + Duration::from_secs(1))
                .count()
                <= MAX_BUILDS_PER_SECOND
        );
    }
    assert!(
        observations
            .iter()
            .all(|(_, count)| *count > 0 && *count <= MAX_STATEMENTS_PER_SNAPSHOT)
    );
    assert!((statements + hook_statements) as f64 / hooks as f64 <= MAX_STATEMENTS_PER_HOOK);
}

#[tokio::test(start_paused = true)]
async fn slow_build_is_single_flight_and_keeps_the_final_hook() {
    let (state, _dir) = test_server_state_with_fakes();
    let sink = make_session_sink();
    state.topic_broker.register_session("trailing", sink.clone()).await;
    state
        .topic_broker
        .subscribe("trailing", &[TOPIC_WORKER_LIVE_STATES.into()])
        .await;
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    *state.background.live_worker_broadcast.completion_gate.lock().unwrap() = Some((entered, blocked));
    state.broadcast_live_worker_states().await;
    ready.await.unwrap();
    let runs = workers(&state);
    for run in &runs {
        hook(&state, run, 99).await;
    }
    // Hooks complete while the first snapshot is still in flight, even
    // after several rate-limit intervals. No second builder may start.
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        state
            .background
            .live_worker_broadcast
            .observations
            .lock()
            .unwrap()
            .len(),
        1
    );
    resume.send(()).unwrap();
    loop {
        let envelope = sink.next().await.unwrap();
        let FrontendEvent::WorkerLiveStatesList {
            states, doing_sections, ..
        } = envelope.payload
        else {
            panic!("board frame")
        };
        if !states.is_empty() {
            assert_eq!(states.len(), usize::from(WORKERS));
            assert_eq!(doing_sections.len(), usize::from(WORKERS));
            assert!(states.iter().all(|s| s.current_tool.as_deref() == Some("tool-99")));
            break;
        }
    }
    assert_eq!(
        state
            .background
            .live_worker_broadcast
            .observations
            .lock()
            .unwrap()
            .len(),
        2
    );
    clock_guard.abort();
}
