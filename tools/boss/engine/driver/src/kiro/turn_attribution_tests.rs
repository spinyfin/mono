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
            ..Default::default()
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

fn run_real_hook(fx: &NativeFixture, prompt: &str) -> std::process::Output {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("python3")
        .arg("-I")
        .arg(fx.control.join(super::integrity::HOOK_SCRIPT_FILENAME))
        .arg("UserPromptSubmit")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": fx.session,
                "cwd": fx.host.workspace,
                "prompt": prompt,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    child.wait_with_output().unwrap()
}

fn legacy_probe_delivery(fx: &NativeFixture) -> KiroControl {
    KiroControl::with_options(
        fx.run.clone(),
        BoundaryControlOptions {
            attribute_native_turns: true,
            kiro_probe_delivery: false,
        },
    )
}

#[tokio::test]
async fn real_hook_offsets_settle_when_native_hook_record_is_omitted_and_still_hold_unstarted_prompts() {
    let fx = NativeFixture::new("attribution-offset-reconcile").await;
    pending_input::update(&fx.control, |state| {
        state.admitted = 0;
        state.admitted_at_bytes.clear();
        Ok(())
    })
    .unwrap();
    let mut reader = fx.reader();

    // Handshake check refusal + blank user residue.
    append_all(
        &fx,
        &mut reader,
        &[
            row(
                "refusal",
                json!({"type":"ContextualHookInvoked", "status":"completed", "name":"boss-UserPromptSubmit", "exitCode":2}),
            ),
            user("blank-handshake", ""),
        ],
    );

    // Turn 1: authorized initial brief.
    pending_input::update(&fx.control, |state| {
        state.permitted = Some(pending_input::prompt_digest_with_composer("initial brief", true));
        Ok(())
    })
    .unwrap();
    assert_eq!(run_real_hook(&fx, "initial brief").status.code(), Some(0));
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass-1"),
            user("u1", "initial brief"),
            start("t1"),
            end("t1", "end_turn"),
        ],
    );

    // Turn 2: logged hook pass.
    assert_eq!(run_real_hook(&fx, "second prompt").status.code(), Some(0));
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass-2"),
            user("u2", "second prompt"),
            start("t2"),
            end("t2", "end_turn"),
        ],
    );

    // Turn 3: admitted by kiro-hook.py, but KAS omits ContextualHookInvoked(exitCode=0).
    assert_eq!(run_real_hook(&fx, "third prompt").status.code(), Some(0));
    append_all(
        &fx,
        &mut reader,
        &[user("u3", "third prompt"), start("t3"), end("t3", "end_turn")],
    );

    let off = legacy_probe_delivery(&fx);
    assert!(
        !off.input_ready().unwrap(),
        "flag off reproduces the 3-admitted vs 2-admitted-turns wedge"
    );
    let off_detail = off.unsettled_detail().unwrap();
    assert!(
        off_detail.contains("active turn: None; native turns: 3; ended turns: 3; admitted prompts: 3")
            && off_detail.contains("admitted native turns: 2")
            && off_detail.contains("prompt-hook passes: 2")
            && off_detail.contains("prompt-hook refusals: 1")
            && off_detail.contains("self-started turns: 1")
            && off_detail.contains("blank user records: 1"),
        "{off_detail}"
    );

    let control = KiroControl::new(fx.run.clone());
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
    assert!(control.completion_ready().unwrap());
    control.validate_resume().unwrap();

    // A 4th hook admission still holds the fence closed until its turn_start and turn_end flush.
    assert_eq!(run_real_hook(&fx, "fourth prompt").status.code(), Some(0));
    assert!(!control.input_ready().unwrap(), "unstarted 4th prompt must hold fence");
    append_all(&fx, &mut reader, &[start("t4")]);
    assert!(!control.input_ready().unwrap(), "active 4th turn must hold fence");
    append_all(&fx, &mut reader, &[end("t4", "end_turn")]);
    assert!(control.input_ready().unwrap());
}

#[tokio::test]
async fn composer_normalized_later_turn_probe_matches_real_hook_digest() {
    let fx = NativeFixture::new("attribution-composer-probe").await;
    let mut reader = fx.reader();
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass-1"),
            user("u1", "brief"),
            start("t1"),
            end("t1", "end_turn"),
        ],
    );

    let raw_probe = "[nudge]\n\ncheck\tstatus\r\n\u{1b}[31mnow\u{1b}[0m\u{200b}";
    let composer_rewritten = super::composer_text::composer_stable(raw_probe);
    assert_ne!(raw_probe, composer_rewritten);

    // Flag OFF hashes un-normalized bytes, so Kiro's rewritten composer text is rejected with exit 2.
    let off = legacy_probe_delivery(&fx);
    off.authorize_input(raw_probe).unwrap();
    assert_eq!(run_real_hook(&fx, &composer_rewritten).status.code(), Some(2));
    off.revoke_input(raw_probe).unwrap();

    // Flag ON normalizes before reservation and paste, so kiro-hook.py admits the prompt.
    let control = KiroControl::new(fx.run.clone());
    let prepared = control.prepare_input(raw_probe);
    assert_eq!(prepared.as_ref(), composer_rewritten);
    control.authorize_input(&prepared).unwrap();
    assert!(!control.reserved_input_started().unwrap());
    let out = run_real_hook(&fx, &composer_rewritten);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(control.reserved_input_awaiting_turn_start().unwrap());
    assert!(!control.reserved_input_started().unwrap());
    append_all(&fx, &mut reader, &[user("u2", &composer_rewritten), start("t2")]);
    assert!(!control.reserved_input_awaiting_turn_start().unwrap());
    assert!(control.reserved_input_started().unwrap());
    control.check_health().unwrap();
    append_all(&fx, &mut reader, &[end("t2", "end_turn")]);
    assert!(control.input_ready().unwrap());
}

#[tokio::test]
async fn completed_hook_without_exit_code_and_mid_turn_steered_prompt_settle_at_turn_end() {
    let fx = NativeFixture::new("attribution-steered-and-null-exit").await;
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
            row(
                "pass-no-exit-code",
                json!({"type":"ContextualHookInvoked", "status":"completed", "name":"boss-UserPromptSubmit"}),
            ),
            user("u1", "brief"),
            start("t1"),
            // Mid-turn steering folds into active turn t1 without a second turn_start.
            hook_pass("pass-steer"),
            user("u-steer", "also check edge cases"),
        ],
    );
    let control = KiroControl::new(fx.run.clone());
    assert!(!control.input_ready().unwrap(), "active steered turn must stay closed");
    append_all(&fx, &mut reader, &[end("t1", "end_turn")]);
    assert!(
        !legacy_probe_delivery(&fx).input_ready().unwrap(),
        "flag off stays wedged on omitted exitCode and steered prompt"
    );
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
}

#[tokio::test]
async fn revoked_reservation_cannot_reuse_a_previous_admission() {
    let fx = NativeFixture::new("attribution-revoked-reservation").await;
    let mut reader = fx.reader();
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass"),
            user("brief", "brief"),
            start("first"),
            end("first", "end_turn"),
        ],
    );
    let control = KiroControl::new(fx.run.clone());
    control.authorize_input("cancelled probe").unwrap();
    control.revoke_input("cancelled probe").unwrap();
    assert!(!control.reserved_input_started().unwrap());
    assert!(!control.reserved_input_awaiting_turn_start().unwrap());
    assert!(!control.input_admission_pending().unwrap());
    control.authorize_input("replacement probe").unwrap();
    assert_eq!(run_real_hook(&fx, "replacement probe").status.code(), Some(0));
    assert!(!control.reserved_input_started().unwrap());
    append_all(&fx, &mut reader, &[start("replacement")]);
    assert!(control.reserved_input_started().unwrap());
}

#[tokio::test]
async fn flag_off_resume_uses_legacy_baseline_and_validation() {
    use crate::{AgentDriver, LaunchOptions, SpawnRequest};
    let fx = NativeFixture::new("attribution-resume-kill-switch").await;
    let mut reader = fx.reader();
    append_all(
        &fx,
        &mut reader,
        &[
            hook_pass("pass"),
            user("brief", "brief"),
            start("first"),
            end("first", "end_turn"),
        ],
    );
    // Model an offset reconciliation disagreement: the hook count and native
    // hook ledger agree, but the recorded offset has no matching consumption.
    pending_input::update(&fx.control, |state| {
        state.admitted_at_bytes = vec![std::fs::metadata(&fx.messages)?.len()];
        Ok(())
    })
    .unwrap();
    let off = BoundaryControlOptions {
        kiro_probe_delivery: false,
        ..Default::default()
    };
    assert!(KiroControl::new(fx.run.clone()).validate_resume().is_err());
    KiroControl::with_options(fx.run.clone(), off)
        .validate_resume()
        .unwrap();
    let request = || {
        SpawnRequest::builder()
            .model(super::KIRO_SONNET_MODEL)
            .effort("high")
            .non_opus_auto_mode(false)
            .run_id(fx.run.as_str())
            .build()
    };
    let driver = super::KiroDriver::default();
    let refused = driver.spawn_invocation_with_options(request(), &LaunchOptions::default());
    assert!(refused.command.contains("resume refused"), "{}", refused.command);
    let plan = driver.spawn_invocation_with_options(
        request(),
        &LaunchOptions {
            boundary_control: Some(off),
            ..Default::default()
        },
    );
    assert!(plan.command.contains("--resume-id"), "{}", plan.command);
    let manifest =
        super::integrity::read_manifest(&fx.control.join(super::integrity::INTEGRITY_MANIFEST_FILENAME)).unwrap();
    assert_eq!(manifest.baseline_admitted_turns, 1);
    assert_eq!(manifest.baseline_turn_starts, 1);
}

#[tokio::test]
async fn resume_attributes_self_started_turns_with_live_attribution_off() {
    use crate::{AgentDriver, LaunchOptions, SpawnRequest};
    for delivery in [false, true] {
        let fx = NativeFixture::new(&format!("resume-attribution-off-{delivery}")).await;
        let mut reader = fx.reader();
        append_all(
            &fx,
            &mut reader,
            &[
                hook_pass("pass"),
                user("brief", "brief"),
                start("first"),
                end("first", "cancelled"),
                user("blank", ""),
                user("notification", "Background job ended"),
                start("notification"),
                end("notification", "end_turn"),
            ],
        );
        let options = BoundaryControlOptions {
            attribute_native_turns: false,
            kiro_probe_delivery: delivery,
        };
        let control = KiroControl::with_options(fx.run.clone(), options);
        assert!(!control.input_ready().unwrap(), "live checks retain the raw turn count");
        control.validate_resume().unwrap();
        let plan = super::KiroDriver::default().spawn_invocation_with_options(
            SpawnRequest::builder()
                .model(super::KIRO_SONNET_MODEL)
                .effort("high")
                .non_opus_auto_mode(false)
                .run_id(fx.run.as_str())
                .build(),
            &LaunchOptions {
                boundary_control: Some(options),
                ..Default::default()
            },
        );
        assert!(plan.command.contains("--resume-id"), "{}", plan.command);
        let manifest =
            super::integrity::read_manifest(&fx.control.join(super::integrity::INTEGRITY_MANIFEST_FILENAME)).unwrap();
        assert_eq!(manifest.baseline_admitted_turns, 1);
        assert_eq!(manifest.baseline_turn_starts, 2);
    }
}
