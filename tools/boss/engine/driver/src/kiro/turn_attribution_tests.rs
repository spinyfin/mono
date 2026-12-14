//! The two native shapes that left a Kiro pane permanently "unsettled" after
//! an interrupting probe: the blank `user` record a cancelled turn leaves, and
//! turns Kiro starts itself for background-job notifications.

use super::progress_tests::NativeFixture;
use super::{pending_input, turn_end_recovery::KiroControl};
use crate::{BoundaryControl, BoundaryControlOptions};
use boss_protocol::{StopReason, WorkerEvent};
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

fn user(id: &str, text: &str) -> Value {
    row(id, json!({"type":"user", "content":[{"type":"text", "text":text}]}))
}

fn start(turn: &str) -> Value {
    row(
        &format!("start-{turn}"),
        json!({"type":"turn_start", "boundarySource":"observed", "turnId":turn, "executionId":turn}),
    )
}

fn end(turn: &str, reason: &str) -> Value {
    row(
        &format!("end-{turn}"),
        json!({"type":"turn_end", "stopReason":reason, "boundarySource":"observed", "turnId":turn, "executionId":turn}),
    )
}

fn legacy(fx: &NativeFixture) -> KiroControl {
    KiroControl::with_options(
        fx.run.clone(),
        BoundaryControlOptions {
            attribute_native_turns: false,
        },
    )
}

/// Feed `rows` to the transcript and to a progress reader; return the reader's events.
fn append_all(fx: &NativeFixture, reader: &mut super::progress::KiroProgress, rows: &[Value]) -> Vec<WorkerEvent> {
    use crate::ProgressSessionNormalizer;
    let mut events = Vec::new();
    for row in rows {
        fx.append(row);
        events.extend(reader.normalize_progress_events(row).unwrap());
    }
    events
}

fn interrupted_stops(events: &[WorkerEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                WorkerEvent::Stop {
                    stop_reason: StopReason::Interrupted,
                    ..
                }
            )
        })
        .count()
}

#[tokio::test]
async fn captured_lifecycle_consumes_hook_admissions_at_native_boundaries() {
    let fx = NativeFixture::new("attribution-captured-lifecycle").await;
    pending_input::update(&fx.control, |state| {
        state.admitted = 0;
        Ok(())
    })
    .unwrap();
    let control = KiroControl::new(fx.run.clone());
    for line in include_str!("testdata/acceptance-lifecycle.jsonl").lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let payload = &row["payload"];
        if payload["type"] == "ContextualHookInvoked"
            && payload["name"] == "UserPromptSubmit"
            && payload["exitCode"] == 0
        {
            // The real hook persists admission before its native record flushes.
            pending_input::update(&fx.control, |state| {
                state.admitted += 1;
                Ok(())
            })
            .unwrap();
            assert!(!control.input_ready().unwrap());
        }
        fx.append(&row);
        match payload["type"].as_str() {
            Some("turn_start") => assert!(!control.input_ready().unwrap()),
            Some("turn_end") => assert!(
                control.input_ready().unwrap(),
                "{}",
                control.unsettled_detail().unwrap()
            ),
            _ => {}
        }
    }
    assert!(control.completion_ready().unwrap());
}

/// First incident probe: Escape cancelled the only turn and Kiro wrote an
/// empty `user` record. Detail was "native turns: 1; ended turns: 1;
/// admitted prompts: 1; pending user record: true".
#[tokio::test]
async fn blank_user_record_after_cancellation_settles_the_interrupt() {
    let fx = NativeFixture::new("attribution-cancel-residue").await;
    let mut reader = fx.reader();
    append_all(
        &fx,
        &mut reader,
        &[hook_pass("pass-brief"), user("brief", "brief"), start("first")],
    );
    let control = KiroControl::new(fx.run.clone());
    control.begin_interrupt().unwrap();
    assert!(!control.interrupt_settled().unwrap(), "the turn is still active");
    let events = append_all(&fx, &mut reader, &[end("first", "cancelled"), user("residue", "")]);
    assert_eq!(interrupted_stops(&events), 1, "the cancelled turn ends for live state");

    let detail = legacy(&fx).unsettled_detail().unwrap();
    assert!(
        detail.contains("native turns: 1; ended turns: 1; admitted prompts: 1")
            && detail.contains("pending user record: true"),
        "{detail}"
    );
    assert!(
        !legacy(&fx).interrupt_settled().unwrap(),
        "the raw check reproduces the wedge"
    );

    assert!(
        control.interrupt_settled().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
    control.finish_interrupt().unwrap();
    assert!(control.input_ready().unwrap());
    assert!(control.completion_ready().unwrap());
    assert!(control.unsettled_detail().unwrap().contains("blank user records: 1"));
    control.authorize_input("[interrupt] probe text").unwrap();
    assert!(!control.input_ready().unwrap(), "the reservation closes admission");
}

/// Later incident probes: Kiro started turns itself for background-job
/// notifications. Detail was "native turns: 3; ended turns: 3; admitted
/// prompts: 2; pending user record: false".
#[tokio::test]
async fn self_started_notification_turns_settle_once_every_admission_has_its_turn() {
    let fx = NativeFixture::new("attribution-self-started").await;
    pending_input::update(&fx.control, |state| {
        state.admitted = 2;
        Ok(())
    })
    .unwrap();
    let mut reader = fx.reader();
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass-brief"),
            user("brief", "brief"),
            start("first"),
            end("first", "cancelled"),
            user("residue", ""),
            // A check-in delivered through the prompt hook: admitted.
            hook_pass("pass-check-in"),
            user("check-in", "Check on background job 1"),
            start("check-in"),
            end("check-in", "end_turn"),
        ],
    );
    let control = KiroControl::new(fx.run.clone());
    // A "job ended" notification Kiro submits without running the prompt hook.
    append_all(
        &fx,
        &mut reader,
        &[user("job-ended", "Background job 1 ended with exit code 0")],
    );
    assert!(!control.input_ready().unwrap(), "a native prompt waits for its turn");
    assert!(
        control
            .unsettled_detail()
            .unwrap()
            .contains("pending native prompt: true")
    );
    append_all(&fx, &mut reader, &[start("notification")]);
    control.begin_interrupt().unwrap();
    assert!(!control.interrupt_settled().unwrap(), "the notification turn is active");
    let events = append_all(&fx, &mut reader, &[end("notification", "cancelled")]);
    assert_eq!(interrupted_stops(&events), 1);

    let detail = legacy(&fx).unsettled_detail().unwrap();
    assert!(
        detail.contains("native turns: 3; ended turns: 3; admitted prompts: 2")
            && detail.contains("pending user record: false"),
        "{detail}"
    );
    assert!(
        !legacy(&fx).interrupt_settled().unwrap(),
        "the raw check reproduces the wedge"
    );

    let detail = control.unsettled_detail().unwrap();
    assert!(
        detail.contains("admitted native turns: 2") && detail.contains("self-started turns: 1"),
        "{detail}"
    );
    assert!(control.interrupt_settled().unwrap(), "{detail}");
    control.finish_interrupt().unwrap();
    assert!(control.input_ready().unwrap());

    // The check still holds the fence for an admission whose turn has not started.
    pending_input::update(&fx.control, |state| {
        state.admitted = 3;
        Ok(())
    })
    .unwrap();
    assert!(
        !control.input_ready().unwrap(),
        "hook admission precedes its native records"
    );
    append_all(
        &fx,
        &mut reader,
        &[hook_pass("pass-human"), user("human", "please continue")],
    );
    assert!(
        !control.input_ready().unwrap(),
        "admitted prompt has not started a turn"
    );
    append_all(&fx, &mut reader, &[start("human")]);
    assert!(!control.input_ready().unwrap(), "turn is active");
    append_all(&fx, &mut reader, &[end("human", "end_turn")]);
    assert!(control.input_ready().unwrap());
}

#[tokio::test]
async fn admission_deadline_after_a_self_started_turn_waits_for_the_admitted_turn_start() {
    for turn_started in [false, true] {
        let fx = NativeFixture::new(&format!("attribution-deadline-{turn_started}")).await;
        let mut reader = fx.reader();
        append_all(
            &fx,
            &mut reader,
            &[
                hook_pass("pass-brief"),
                user("brief", "brief"),
                start("first"),
                end("first", "end_turn"),
                user("notification", "Background job ended"),
                start("notification"),
                end("notification", "end_turn"),
            ],
        );
        let control = KiroControl::new(fx.run.clone());
        control.authorize_input("please continue").unwrap();
        // The prompt hook consumes the permit before the native turn starts.
        pending_input::update(&fx.control, |state| {
            state.admitted += 1;
            state.permitted = None;
            state.deadline_ms = Some(0);
            Ok(())
        })
        .unwrap();
        append_all(
            &fx,
            &mut reader,
            &[hook_pass("pass-next"), user("next", "please continue")],
        );
        if turn_started {
            append_all(&fx, &mut reader, &[start("next")]);
            control.check_health().unwrap();
            pending_input::inspect(&fx.control, |state| {
                assert!(state.deadline_ms.is_none());
                assert!(state.reserved_digest.is_none());
                assert!(!state.stopped);
                Ok(())
            })
            .unwrap();
        } else {
            let error = control.check_health().unwrap_err().to_string();
            assert!(error.contains("no native turn_start within 45 seconds"), "{error}");
            pending_input::inspect(&fx.control, |state| {
                assert!(state.stopped);
                Ok(())
            })
            .unwrap();
        }
    }
}
