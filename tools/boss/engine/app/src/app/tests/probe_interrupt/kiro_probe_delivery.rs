//! End-to-end regression tests for probes, nudges, and `agents send` against
//! idle and busy Kiro workers, exercising the real generated `kiro-hook.py`.

use super::*;
use serde_json::{Value, json};

fn row(id: &str, payload: Value) -> Value {
    json!({"id": id, "payload": payload})
}

fn hook_pass(id: &str) -> Value {
    row(
        id,
        json!({"type":"ContextualHookInvoked", "status":"completed", "name":"boss-UserPromptSubmit", "exitCode":0}),
    )
}

fn hook_refusal(id: &str) -> Value {
    row(
        id,
        json!({"type":"ContextualHookInvoked", "status":"completed", "name":"boss-UserPromptSubmit", "exitCode":2}),
    )
}

fn user(id: &str, text: &str) -> Value {
    row(id, json!({"type":"user", "content":[{"type":"text", "text":text}]}))
}

fn start(turn: &str) -> Value {
    row(
        &format!("start-{turn}"),
        json!({"type":"turn_start", "turnId":turn, "executionId":turn}),
    )
}

fn end(turn: &str, reason: &str) -> Value {
    row(
        &format!("end-{turn}"),
        json!({"type":"turn_end", "stopReason":reason, "turnId":turn, "executionId":turn}),
    )
}

/// Invoke the real generated `kiro-hook.py UserPromptSubmit` script for
/// `fixture` with `prompt`, returning `(exit_code, stderr)`.
fn run_real_kiro_prompt_hook(fixture: &KiroNativeFixture, prompt: &str) -> (i32, String) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let hook = fixture
        .control
        .join(boss_engine_driver::kiro::integrity::HOOK_SCRIPT_FILENAME);
    let kiro_home = fixture.container.join("kiro-home");
    let payload = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "parent",
        "cwd": fixture.container,
        "prompt": prompt,
    })
    .to_string();
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(&hook)
        .arg("UserPromptSubmit")
        .env("KIRO_HOME", &kiro_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kiro-hook.py");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write hook payload");
    let output = child.wait_with_output().expect("wait kiro-hook.py");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Build an idle Kiro session matching the three-turn mismatch shape:
/// 1 startup handshake refusal (`exitCode: 2`) + 1 blank user record +
/// 3 real `kiro-hook.py` admissions + 3 ended native turns where only 2 turns
/// logged `ContextualHookInvoked(exitCode: 0)` and `active turn` is `None`.
fn seed_three_turn_idle_mismatch_session(fixture: &KiroNativeFixture) {
    std::fs::write(
        fixture.control.join("input-admission.json"),
        json!({
            "admitted": 0,
            "permitted": null,
            "interrupting": false,
            "stopped": false,
            "admitted_at_bytes": [],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&fixture.messages, "").unwrap();

    // Startup check line is refused with exit code 2 and leaves a blank user record.
    let (code, _) = run_real_kiro_prompt_hook(fixture, "check");
    assert_eq!(code, 2, "handshake check line must be held with exit 2");
    fixture.append_row(&hook_refusal("handshake-refusal"));
    fixture.append_row(&user("handshake-blank", ""));

    // Turn 1: initial brief authorized and logged with ContextualHookInvoked(exitCode=0).
    let brief = "implement the assigned change";
    let digest = {
        use sha2::{Digest, Sha256};
        format!("sha256:{:x}", Sha256::digest(brief.as_bytes()))
    };
    std::fs::write(
        fixture.control.join("input-admission.json"),
        json!({
            "admitted": 0,
            "permitted": digest,
            "interrupting": false,
            "stopped": false,
            "admitted_at_bytes": [],
        })
        .to_string(),
    )
    .unwrap();
    let (code, stderr) = run_real_kiro_prompt_hook(fixture, brief);
    assert_eq!(code, 0, "brief must pass kiro-hook.py: {stderr}");
    for record in [
        hook_pass("pass-1"),
        user("user-1", brief),
        start("turn-1"),
        end("turn-1", "end_turn"),
    ] {
        fixture.append_row(&record);
    }

    // Turn 2: follow-up turn logged with ContextualHookInvoked(exitCode=0).
    let (code, stderr) = run_real_kiro_prompt_hook(fixture, "continue turn two");
    assert_eq!(code, 0, "turn 2 must pass kiro-hook.py: {stderr}");
    for record in [
        hook_pass("pass-2"),
        user("user-2", "continue turn two"),
        start("turn-2"),
        end("turn-2", "end_turn"),
    ] {
        fixture.append_row(&record);
    }

    // Turn 3: admitted by kiro-hook.py, but KAS omits the ContextualHookInvoked
    // exitCode=0 row before writing turn_start and turn_end.
    let (code, stderr) = run_real_kiro_prompt_hook(fixture, "continue turn three");
    assert_eq!(code, 0, "turn 3 must pass kiro-hook.py: {stderr}");
    for record in [
        user("user-3", "continue turn three"),
        start("turn-3"),
        end("turn-3", "end_turn"),
    ] {
        fixture.append_row(&record);
    }
}

#[tokio::test]
async fn probe_to_idle_kiro_worker_is_typed_without_escape_and_admitted_by_hook() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 0);
    seed_three_turn_idle_mismatch_session(&fixture);
    state.live_worker_states.apply_event(
        3,
        &WorkerEvent::Stop {
            session_id: "parent".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
    );

    // Flag OFF reproduces the exact 3-Escape interrupt_failed wedge on an idle worker.
    state
        .feature_flags
        .set(boss_feature_flags::KIRO_PROBE_DELIVERY_FLAG, false)
        .unwrap();
    let failed_probe = state.queue_probe(run.clone(), "status check while flag off".into(), false);
    let failed = crate::app::probe_interrupt::deliver_probe_interrupting(&state, &run, &failed_probe).await;
    assert_eq!(failed.state, ProbeDeliveryState::InterruptFailed, "{:?}", failed.detail);
    assert_eq!(failed.attempts, 3);
    assert_eq!(runner.escape_presses(), 3);
    assert!(runner.stdin().is_empty(), "failed interrupt must type nothing");
    let detail = failed.detail.unwrap_or_default();
    assert!(detail.contains("active turn: None"), "{detail}");
    assert!(
        detail.contains("native turns: 3; ended turns: 3; admitted prompts: 3"),
        "{detail}"
    );
    assert!(detail.contains("admitted native turns: 2"), "{detail}");

    // Flag ON (default): idle Kiro worker skips Escape, preserves queued notices,
    // normalizes composer paste characters, and passes kiro-hook.py.
    state
        .feature_flags
        .set(boss_feature_flags::KIRO_PROBE_DELIVERY_FLAG, true)
        .unwrap();
    let escapes_before = runner.escape_presses();
    let probe = state.queue_probe(run.clone(), "report\tprogress\r\nand remaining checks".into(), false);
    let delivery = crate::app::probe_interrupt::deliver_probe_interrupting(&state, &run, &probe).await;
    assert_eq!(
        delivery.interrupt,
        ProbeInterruptOutcome::NotNeeded,
        "{:?}",
        delivery.detail
    );
    assert_eq!(delivery.attempts, 0);
    assert_eq!(
        runner.escape_presses(),
        escapes_before,
        "idle worker must receive 0 Escapes"
    );

    let written = runner.stdin();
    assert_eq!(written.len(), 1);
    let typed = String::from_utf8_lossy(&written[0]).into_owned();
    assert!(typed.starts_with(NUDGE_NOTICE), "idle probe must use [nudge]: {typed}");
    assert!(
        !typed.contains('\t') && !typed.contains('\r'),
        "composer_stable must normalize tabs/CR: {typed}"
    );

    // Feed the exact bytes Kiro's composer submits into the real kiro-hook.py.
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &typed);
    assert_eq!(code, 0, "real kiro-hook.py must admit the typed idle probe: {stderr}");
    fixture.append_row(&user("user-probe", &typed));
    fixture.append_row(&start("turn-probe"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.probe_lifecycle_state(&probe) != Some(ProbeDeliveryState::Consumed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("parked delivery watch must confirm native Kiro admission");

    fixture.append_row(&end("turn-probe", "end_turn"));
    let control = state.boundary_control_for_run(&run).unwrap();
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
}

#[tokio::test]
async fn probe_to_busy_kiro_worker_interrupts_settles_and_is_admitted_by_hook() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));

    let probe = state.queue_probe(run.clone(), "switch\tto the isolated socket".into(), false);
    let cancel_on_escape = {
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(runner.stdin().is_empty(), "must not type before turn_end settles");
            fixture.append_row(&end("first", "cancelled"));
            fixture.append_row(&user("cancel-residue", ""));
        })
    };

    let delivery = crate::app::probe_interrupt::deliver_probe_interrupting(&state, &run, &probe).await;
    cancel_on_escape.await.unwrap();
    assert_eq!(
        delivery.interrupt,
        ProbeInterruptOutcome::Interrupted,
        "{:?}",
        delivery.detail
    );
    assert_eq!(delivery.attempts, 1);
    assert_eq!(runner.escape_presses(), 1);

    let written = runner.stdin();
    assert_eq!(written.len(), 1);
    let typed = String::from_utf8_lossy(&written[0]).into_owned();
    assert!(
        typed.starts_with(INTERRUPT_NOTICE),
        "interrupted probe must carry [interrupt]: {typed}"
    );
    assert!(typed.contains("switch  to the isolated socket"), "{typed}");

    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &typed);
    assert_eq!(
        code, 0,
        "real kiro-hook.py must admit the post-interrupt probe: {stderr}"
    );
    fixture.append_row(&hook_pass("pass-after-interrupt"));
    fixture.append_row(&user("user-after-interrupt", &typed));
    fixture.append_row(&start("turn-after-interrupt"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.probe_lifecycle_state(&probe) != Some(ProbeDeliveryState::Consumed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("post-interrupt Kiro probe must confirm Consumed");

    fixture.append_row(&end("turn-after-interrupt", "end_turn"));
    let control = state.boundary_control_for_run(&run).unwrap();
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
}

#[tokio::test]
async fn send_and_queued_send_to_kiro_worker_deliver_when_idle_and_never_stay_queued() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 0);
    seed_three_turn_idle_mismatch_session(&fixture);
    state.live_worker_states.apply_event(
        3,
        &WorkerEvent::Stop {
            session_id: "parent".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
    );

    // 1. Direct `agents send` to an already-idle Kiro worker delivers immediately (not queued).
    let (slot, receipt) = state
        .send_input_to_worker_with_receipt(&run, "direct\tidle send".into())
        .await
        .expect("idle Kiro worker must accept direct send");
    assert_eq!(slot, 3);
    assert_eq!(
        receipt, None,
        "idle Kiro send must inject directly without leaving a queued receipt"
    );
    assert_eq!(runner.escape_presses(), 0);
    let writes = runner.text_writes();
    assert_eq!(writes.len(), 1);
    let first_typed = writes[0].clone();
    assert_eq!(first_typed, "direct  idle send");
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &first_typed);
    assert_eq!(code, 0, "real kiro-hook.py must admit direct send: {stderr}");
    fixture.append_row(&start("turn-direct"));

    // 2. While `turn-direct` is active, `agents send` queues for the boundary and
    //    automatically drains as soon as the worker becomes idle (even without an
    //    explicit `start_native_control_watch` call by the test).
    let (_, queued_id) = state
        .send_input_to_worker_with_receipt(&run, "queued\tfor idle boundary".into())
        .await
        .expect("active-turn Kiro send must queue for turn boundary");
    let queued_id = queued_id.expect("active-turn send returns queued probe id");
    assert_eq!(
        state.probe_lifecycle_state(&queued_id),
        Some(ProbeDeliveryState::Queued)
    );
    assert_eq!(
        runner.text_writes().len(),
        1,
        "queued send must wait until turn-direct ends"
    );

    fixture.append_row(&end("turn-direct", "end_turn"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while runner.text_writes().len() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("queued send must automatically drain once Kiro worker becomes idle");

    let second_typed = runner.text_writes()[1].clone();
    assert_eq!(second_typed, "queued  for idle boundary");
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &second_typed);
    assert_eq!(code, 0, "real kiro-hook.py must admit drained queued send: {stderr}");
    fixture.append_row(&start("turn-queued"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.probe_lifecycle_state(&queued_id) != Some(ProbeDeliveryState::Consumed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("drained queued send must advance to Consumed, never left Queued");
}

#[tokio::test]
async fn send_to_idle_kiro_worker_with_closed_fence_fails_terminally_instead_of_staying_queued() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append_row(&end("first", "end_turn"));

    // Permanently close native delivery while no turn is active (`active turn: None`).
    let control = state.boundary_control_for_run(&run).unwrap();
    control.stop_delivery().unwrap();

    // Flag OFF reproduces the old silent-queue defect.
    state
        .feature_flags
        .set(boss_feature_flags::KIRO_PROBE_DELIVERY_FLAG, false)
        .unwrap();
    let (_, legacy_probe) = state
        .send_input_to_worker_with_receipt(&run, "legacy send".into())
        .await
        .unwrap();
    let legacy_probe = legacy_probe.unwrap();
    assert_eq!(
        state.probe_lifecycle_state(&legacy_probe),
        Some(ProbeDeliveryState::Queued),
        "flag off reproduces indefinite queued state"
    );
    state.drain_pending_probes(
        &run,
        ProbeDeliveryState::Dropped,
        "clean legacy queue before testing flag-on behaviour",
    );

    // Flag ON: fails immediately with a terminal state visible to the sender.
    state
        .feature_flags
        .set(boss_feature_flags::KIRO_PROBE_DELIVERY_FLAG, true)
        .unwrap();
    let err = state
        .send_input_to_worker_with_receipt(&run, "must fail visibly".into())
        .await
        .expect_err("closed idle Kiro fence must fail send_input_to_worker");
    match err {
        crate::app::pane_ops::SendInputError::NudgeDelivery {
            probe_id,
            state: delivery_state,
            detail,
        } => {
            assert_eq!(delivery_state, ProbeDeliveryState::Abandoned);
            assert!(detail.contains("no active native turn"), "{detail}");
            assert_eq!(
                state.probe_lifecycle_state(&probe_id),
                Some(ProbeDeliveryState::Abandoned),
                "probe-status must record terminal failed state, never Queued"
            );
            assert_eq!(state.pending_probe_count(&run), 0);
        }
        other => panic!("expected NudgeDelivery error, got {other:?}"),
    }
    assert!(!runner.wrote_text(), "failed send must write nothing to tmux");
}

#[tokio::test]
async fn stop_boundary_after_three_turn_mismatch_is_not_deferred_and_delivers_auto_nudge() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 0);
    seed_three_turn_idle_mismatch_session(&fixture);

    let nudge_id = state.queue_engine_probe(
        run.clone(),
        "produce a PR or declare propose done".into(),
        crate::app::probes::ProbeOrigin::AutoNudge,
    );
    let stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "parent".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        Some(run.clone()),
        None,
    );
    assert!(
        !state.defer_native_boundary(&stop),
        "Stop boundary must not be deferred once all 3 hook admissions have turns"
    );
    crate::app::worker_events::dispatch_worker_event_fanout(&state, &stop).await;

    tokio::time::timeout(Duration::from_secs(5), async {
        while runner.text_writes().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("auto-nudge must be typed on Stop boundary");

    let typed = runner.text_writes()[0].clone();
    assert!(typed.contains("produce a PR or declare propose done"), "{typed}");
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &typed);
    assert_eq!(code, 0, "real kiro-hook.py must admit auto-nudge: {stderr}");
    fixture.append_row(&start("turn-nudge"));

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.probe_lifecycle_state(&nudge_id) != Some(ProbeDeliveryState::Consumed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("auto-nudge must settle Consumed");
}

#[tokio::test]
async fn interrupted_unadmitted_probe_is_not_reported_consumed() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append_row(&end("first", "end_turn"));
    state.live_worker_states.apply_event(
        3,
        &WorkerEvent::Stop {
            session_id: "parent".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
    );
    let probe = state.queue_probe(run.clone(), "unadmitted probe".into(), false);
    let result = crate::app::probe_interrupt::deliver_probe_interrupting(&state, &run, &probe).await;
    assert_eq!(result.state, ProbeDeliveryState::Injected);
    assert_eq!(runner.text_writes().len(), 1);
    // Return has not reached UserPromptSubmit. Interrupt revokes the permit
    // without changing the completed turn's admission count.
    state.interrupt_worker_pane(&run).await.unwrap();
    let control = state.boundary_control_for_run(&run).unwrap();
    assert!(!control.reserved_input_started().unwrap());
    assert_eq!(state.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Dropped));
    assert!(state.in_flight_probe_id(&run).is_none());
    state
        .send_input_to_worker_with_receipt(&run, "second send".into())
        .await
        .unwrap();
    let typed = runner.text_writes().last().unwrap().clone();
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &typed);
    assert_eq!(code, 0, "{stderr}");
    fixture.append_row(&start("second"));
    assert!(control.reserved_input_started().unwrap());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Dropped));
}

async fn queued_input_survives_pending_admission(spawning: bool) {
    let (state, dir) = test_server_state();
    let run = if spawning {
        register_spawning_worker_with_driver(&state, 3, Some("kiro"))
    } else {
        register_working_worker_with_driver(&state, 3, Some("kiro"))
    };
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append_row(&end("first", "end_turn"));
    let control = state.boundary_control_for_run(&run).unwrap();
    control.authorize_input("pending input").unwrap();
    if spawning {
        // Initial brief reservations do not have a deadline until the pre-brief gate opens.
        let path = fixture.control.join("input-admission.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["deadline_ms"] = Value::Null;
        std::fs::write(path, state.to_string()).unwrap();
    }
    let probe = state.queue_probe(run.clone(), "probe while admission pending".into(), false);
    let (_, send) = state
        .send_input_to_worker_with_receipt(&run, "send while admission pending".into())
        .await
        .unwrap();
    let send = send.expect("pending admission must queue the send");
    state.start_native_control_watch(&run);
    // Exceed both the old five-second send wait and six-tick probe drain.
    tokio::time::sleep(Duration::from_secs(8)).await;
    for id in [&probe, &send] {
        assert_eq!(state.probe_lifecycle_state(id), Some(ProbeDeliveryState::Queued));
    }
    assert!(!runner.wrote_text());
    let (code, stderr) = run_real_kiro_prompt_hook(&fixture, "pending input");
    assert_eq!(code, 0, "{stderr}");
    fixture.append_row(&start("pending"));
    fixture.append_row(&end("pending", "end_turn"));
    state.live_worker_states.apply_event(
        3,
        &WorkerEvent::Stop {
            session_id: "parent".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
    );
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
    // Both inputs must still be deliverable after the outstanding admission settles.
    for (index, id) in [&probe, &send].into_iter().enumerate() {
        tokio::time::timeout(Duration::from_secs(5), async {
            while runner.text_writes().len() <= index {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let typed = runner.text_writes()[index].clone();
        let (code, stderr) = run_real_kiro_prompt_hook(&fixture, &typed);
        assert_eq!(code, 0, "{stderr}");
        let turn = format!("queued-{index}");
        fixture.append_row(&start(&turn));
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.probe_lifecycle_state(id) != Some(ProbeDeliveryState::Consumed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        fixture.append_row(&end(&turn, "end_turn"));
        let stop = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::Stop {
                session_id: "parent".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            },
            Some(run.clone()),
            None,
        );
        crate::app::worker_events::dispatch_probe_reply_on_stop(&state, &stop).await;
    }
}

#[tokio::test]
async fn probe_and_send_during_spawn_wait_for_the_first_admission() {
    queued_input_survives_pending_admission(true).await;
}

#[tokio::test]
async fn probe_and_send_during_reserved_input_wait_for_its_admission_deadline() {
    queued_input_survives_pending_admission(false).await;
}
