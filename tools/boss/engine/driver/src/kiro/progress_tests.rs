//! Lifecycle rows copied verbatim from the committed terminal qualification
//! projection. The tests wrap projected payloads, never invent missing Stops.

use super::tests::{KiroTestFixture, populate_ready_session_artifacts};
use super::{KIRO_SONNET_MODEL, KiroDriver, home, integrity, pending_input, progress::KiroProgress};
use crate::{AgentDriver, ProgressSessionConfig, ProgressSessionNormalizer, ProgressStreamSource, WorkerKind};
use boss_protocol::{StopReason, WorkerEvent};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

pub(super) struct NativeFixture {
    pub host: KiroTestFixture,
    pub run: String,
    pub session: String,
    pub messages: PathBuf,
    pub control: PathBuf,
}

impl NativeFixture {
    pub async fn new(run: &str) -> Self {
        let host = KiroTestFixture::new(None, true);
        let driver = KiroDriver::default();
        driver.provision_workspace(&host.workspace, "brief", run).await.unwrap();
        driver
            .write_permission_config(
                &host.permission_input(run, WorkerKind::Standard, false),
                &host.workspace,
            )
            .await
            .unwrap();
        let session = populate_ready_session_artifacts(run, KIRO_SONNET_MODEL, Some("high"));
        let control = home::control_dir_for_run(run).unwrap();
        let manifest = integrity::read_manifest(&control.join(integrity::INTEGRITY_MANIFEST_FILENAME)).unwrap();
        assert_eq!(
            integrity::verify_pre_handshake(&manifest).unwrap(),
            crate::SettingsLogCheck::ConsistentSoFar
        );
        for (name, event) in [
            (integrity::HANDSHAKE_ATTESTATION_FILENAME, "UserPromptSubmit"),
            (integrity::SESSION_START_ATTESTATION_FILENAME, "SessionStart"),
        ] {
            fs::write(
                control.join(name),
                json!({"session_id": session, "cwd": host.workspace,
                "hook_event_name": event, "blocked": true, "at_unix_ms": 1})
                .to_string(),
            )
            .unwrap();
        }
        let messages = manifest
            .kiro_home
            .join("sessions")
            .join(&manifest.workspace_key)
            .join(&session)
            .join("messages.jsonl");
        fs::write(&messages, "").unwrap();
        pending_input::update(&control, |s| {
            s.permitted = None;
            s.admitted = 1;
            Ok(())
        })
        .unwrap();
        Self {
            host,
            run: run.into(),
            session,
            messages,
            control,
        }
    }

    pub fn reader(&self) -> KiroProgress {
        KiroProgress::new(&ProgressSessionConfig {
            run_id: Some(self.run.clone()),
            source: ProgressStreamSource::AgentJsonlFile,
            transcript_path: Some(self.messages.clone()),
            ..Default::default()
        })
    }

    pub fn append(&self, row: &Value) {
        use std::io::Write;
        writeln!(
            fs::OpenOptions::new().append(true).open(&self.messages).unwrap(),
            "{row}"
        )
        .unwrap();
    }
}

pub(super) fn record(kind: &str, turn: &str) -> Value {
    json!({"id": format!("{kind}-{turn}"), "payload": {"type": kind, "turnId": turn, "stopReason": "cancelled"}})
}

#[tokio::test]
async fn measured_lifecycle_has_five_boundaries_and_cancel_has_no_stop() {
    let fx = NativeFixture::new("native-evidence").await;
    let mut reader = fx.reader();
    let mut events = Vec::new();
    let mut hooks = 0;
    for (i, line) in include_str!("testdata/lifecycle_3.8.1.jsonl").lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        if row["source"] == "hook_stdin" {
            hooks += usize::from(row["hook_event_name"] == "Stop");
            continue;
        }
        let raw = json!({"id": i.to_string(), "timestamp": row["timestamp"], "payload": row});
        let emitted = reader.normalize_progress_events(&raw).unwrap();
        assert!(reader.normalize_progress_events(&raw).unwrap().is_empty());
        events.extend(emitted);
    }
    assert_eq!(hooks, 4);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, WorkerEvent::UserPromptSubmit { .. }))
            .count(),
        5
    );
    assert_eq!(
        events.iter().filter(|e| matches!(e, WorkerEvent::Stop { .. })).count(),
        5
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                WorkerEvent::Stop {
                    stop_reason: StopReason::Interrupted,
                    ..
                }
            ))
            .count(),
        1
    );
}

fn session_start_model(events: &[WorkerEvent]) -> Option<&str> {
    events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::SessionStart { model, .. } => Some(model.as_deref()),
            _ => None,
        })
        .expect("SessionStart")
}

#[tokio::test]
async fn session_start_reports_the_model_kiro_recorded_not_the_requested_one() {
    let fx = NativeFixture::new("recorded-model").await;
    let session_json = fx.messages.with_file_name("session.json");
    let mut session: Value = serde_json::from_str(&fs::read_to_string(&session_json).unwrap()).unwrap();
    session["modelId"] = json!("kiro-selected-model");
    fs::write(&session_json, session.to_string()).unwrap();
    let events = fx
        .reader()
        .normalize_progress_events(&record("turn_start", "first"))
        .unwrap();
    assert_eq!(session_start_model(&events), Some("kiro-selected-model"));
}

#[tokio::test]
async fn session_start_has_no_model_without_a_kiro_record() {
    let fx = NativeFixture::new("unrecorded-model").await;
    fs::remove_file(fx.messages.with_file_name("session.json")).unwrap();
    let events = fx
        .reader()
        .normalize_progress_events(&record("turn_start", "first"))
        .unwrap();
    assert_eq!(session_start_model(&events), None);
}

#[tokio::test]
async fn restart_late_stop_replay_and_child_cannot_end_new_generation() {
    let fx = NativeFixture::new("native-restart").await;
    let mut reader = fx.reader();
    reader.normalize_progress_events(&record("turn_start", "old")).unwrap();
    reader.normalize_progress_events(&record("turn_end", "old")).unwrap();
    reader.normalize_progress_events(&record("turn_start", "new")).unwrap();
    let snapshot = reader.resume_state().unwrap();
    drop(reader);
    let mut reader = fx.reader();
    reader.restore_resume_state(&snapshot).unwrap();
    for raw in [
        json!({"hook_event_name": "Stop", "session_id": fx.session}),
        json!({"id": "late-stop", "payload": {"type": "ContextualHookInvoked", "name": "boss-Stop", "turnId": "old"}}),
        record("turn_end", "old"),
        json!({"sessionId": "child", "payload": {"type": "turn_end", "turnId": "new", "stopReason": "end_turn"}}),
        json!({"sessionId": fx.session, "payload": {"sessionId": "child", "type": "turn_end", "turnId": "new", "stopReason": "end_turn"}}),
        json!({"id": "late-assistant", "payload": {"type": "assistant", "turnId": "old"}}),
    ] {
        assert!(reader.normalize_progress_events(&raw).unwrap().is_empty());
    }
    let events = reader.normalize_progress_events(&record("turn_end", "new")).unwrap();
    assert!(matches!(
        events.as_slice(),
        [WorkerEvent::Stop {
            stop_reason: StopReason::Interrupted,
            ..
        }]
    ));
    let mut other = KiroProgress::new(&ProgressSessionConfig {
        run_id: Some("different-run".into()),
        ..Default::default()
    });
    assert!(other.restore_resume_state(&snapshot).is_err());
}

#[tokio::test]
async fn cancellation_pause_settles_native_controls_and_emits_one_stop_across_restart() {
    use super::turn_end_recovery::KiroControl;
    use crate::BoundaryControl;
    let fx = NativeFixture::new("cancel-pause").await;
    let mut reader = fx.reader();
    let start = json!({"id":"start", "payload":{"type":"turn_start", "turnId":"turn", "executionId":"execution"}});
    fx.append(&start);
    reader.normalize_progress_events(&start).unwrap();
    let pause = json!({"id":"pause", "payload":{"type":"session_event", "category":"session_pause",
        "context":{"executionId":"execution", "status":"aborted"}}});
    let mut child = pause.clone();
    child["sessionId"] = json!("child");
    fx.append(&child);
    assert!(reader.normalize_progress_events(&child).unwrap().is_empty());
    assert!(!KiroControl::new(fx.run.clone()).input_ready().unwrap());
    fx.append(&pause);
    assert!(matches!(
        reader.normalize_progress_events(&pause).unwrap().as_slice(),
        [WorkerEvent::Stop {
            stop_reason: StopReason::Interrupted,
            ..
        }]
    ));
    assert!(KiroControl::new(fx.run.clone()).input_ready().unwrap());
    let snapshot = reader.resume_state().unwrap();
    let mut reader = fx.reader();
    reader.restore_resume_state(&snapshot).unwrap();
    assert!(reader.normalize_progress_events(&pause).unwrap().is_empty());
    let end = record("turn_end", "turn");
    fx.append(&end);
    assert!(reader.normalize_progress_events(&end).unwrap().is_empty());
    let recovered_start = json!({"id":"recovered-start", "payload":{"type":"turn_start", "executionId":"recovered"}});
    reader.normalize_progress_events(&recovered_start).unwrap();
    assert!(reader.normalize_progress_events(&pause).unwrap().is_empty());
    let recovered_end = json!({"id":"recovered-end", "payload":{"type":"turn_end", "executionId":"recovered", "stopReason":"cancelled"}});
    assert!(matches!(
        reader.normalize_progress_events(&recovered_end).unwrap().as_slice(),
        [WorkerEvent::Stop {
            stop_reason: StopReason::Interrupted,
            ..
        }]
    ));
}

#[tokio::test]
async fn only_bound_parent_file_is_discovered_and_hook_arrival_never_advances_it() {
    let fx = NativeFixture::new("native-binding").await;
    let driver = KiroDriver::default();
    let binding = driver.progress_file_binding(&fx.run).unwrap();
    assert_eq!(
        binding
            .session_for_file(&fs::canonicalize(&fx.messages).unwrap())
            .unwrap(),
        Some(fx.session.clone())
    );
    let child = fx.messages.parent().unwrap().parent().unwrap().join("child");
    fs::create_dir(&child).unwrap();
    fs::write(child.join("messages.jsonl"), "").unwrap();
    assert!(
        binding
            .session_for_file(&child.join("messages.jsonl"))
            .unwrap()
            .is_none()
    );
    let mut hooks = driver
        .progress_session(&ProgressSessionConfig {
            run_id: Some(fx.run.clone()),
            ..Default::default()
        })
        .unwrap();
    for kind in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"] {
        assert!(
            hooks
                .normalize_progress_events(&json!({"hook_event_name": kind, "session_id": fx.session}))
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn tool_pairing_survives_restart_without_heartbeat_or_usage_progress() {
    let fx = NativeFixture::new("native-tools").await;
    let mut reader = fx.reader();
    reader
        .normalize_progress_events(&record("turn_start", "active"))
        .unwrap();
    let call = json!({"id": "call", "payload": {"type": "tool_call", "turnId": "active",
        "toolCallId": "read", "toolName": "read_file", "args": {"path": "/tmp/marker"}}});
    let events = reader.normalize_progress_events(&call).unwrap();
    let [
        WorkerEvent::PreToolUse {
            tool_name, tool_input, ..
        },
    ] = events.as_slice()
    else {
        panic!("expected tool start: {events:?}");
    };
    assert_eq!(tool_name, "Read");
    assert_eq!(tool_input["file_path"], "/tmp/marker");
    let snapshot = reader.resume_state().unwrap();
    let mut reader = fx.reader();
    reader.restore_resume_state(&snapshot).unwrap();
    assert!(reader.normalize_progress_events(&call).unwrap().is_empty());
    for kind in ["heartbeat", "session_usage", "usage_summary"] {
        assert!(
            reader
                .normalize_progress_events(&record(kind, "active"))
                .unwrap()
                .is_empty()
        );
    }
    let result = json!({"id": "result", "payload": {"type": "tool_result", "turnId": "active",
        "toolCallId": "read", "content": "marker", "success": true}});
    let events = reader.normalize_progress_events(&result).unwrap();
    let [
        WorkerEvent::PostToolUse {
            tool_input: completed_input,
            ..
        },
    ] = events.as_slice()
    else {
        panic!("expected tool result without a turn boundary: {events:?}");
    };
    assert_eq!(completed_input, tool_input);
    assert!(reader.normalize_progress_events(&result).unwrap().is_empty());
    assert_eq!(reader.resume_state().unwrap()["ledger"]["active"], "active");
    reader.normalize_progress_events(&record("turn_end", "active")).unwrap();
    for kind in ["assistant", "tool_call", "tool_result"] {
        assert!(
            reader
                .normalize_progress_events(&json!({"id": kind, "payload": {"type": kind}}))
                .unwrap()
                .is_empty(),
            "uncorrelated activity cannot reopen an ended turn"
        );
    }
}

mod control_tests {
    use super::super::{KIRO_SONNET_MODEL, KiroDriver, integrity, pending_input, turn_end_recovery::KiroControl};
    use super::{NativeFixture, record};
    use crate::{AgentDriver, BoundaryControl, SpawnRequest};
    use serde_json::json;
    use std::{
        fs,
        io::Write,
        process::{Command, Stdio},
    };

    #[tokio::test]
    async fn replay_cannot_clear_pending_input_or_reopen_consumed_input() {
        let fx = NativeFixture::new("control-replay").await;
        let user = json!({"id": "prompt", "payload": {"type": "user", "content": "brief"}});
        fx.append(&user);
        fx.append(&record("turn_start", "first"));
        fx.append(&record("turn_end", "first"));
        fx.append(&user);
        let control = KiroControl::new(fx.run.clone());
        assert!(control.input_ready().unwrap(), "replayed prompt is already consumed");
        fx.append(&json!({"id": "queued", "payload": {"type": "user", "content": "pending"}}));
        fx.append(&record("turn_start", "first"));
        fx.append(&json!({"id": "replayed-start", "payload": {"type": "turn_start", "turnId": "first"}}));
        control.begin_interrupt().unwrap();
        assert!(
            !control.interrupt_settled().unwrap(),
            "replayed start cannot consume queued input"
        );
    }

    #[tokio::test]
    async fn cancel_waits_for_already_admitted_queue_across_restart_and_ignores_children() {
        let fx = NativeFixture::new("control-restart").await;
        fx.append(&record("turn_start", "first"));
        pending_input::update(&fx.control, |s| {
            s.admitted = 2;
            Ok(())
        })
        .unwrap();
        let control = KiroControl::new(fx.run.clone());
        assert!(!control.input_ready().unwrap());
        assert!(control.authorize_input("follow-up").is_err());
        control.begin_interrupt().unwrap();
        fx.append(&record("turn_end", "first"));
        assert!(
            !control.interrupt_settled().unwrap(),
            "admitted queued prompt has not started yet"
        );
        drop(control);
        let control = KiroDriver::default().boundary_control(&fx.run).unwrap();
        fx.append(&record("turn_start", "queued"));
        assert_eq!(control.interrupt_generation().unwrap(), Some(2));
        fx.append(
        &json!({"sessionId": "child", "payload": {"type": "turn_end", "turnId": "queued", "stopReason": "cancelled"}}),
    );
        fx.append(&json!({"payload": {"type": "ContextualHookInvoked", "name": "Stop", "turnId": "first"}}));
        assert!(!control.interrupt_settled().unwrap());
        fx.append(&record("turn_end", "queued"));
        assert!(control.interrupt_settled().unwrap());
        control.finish_interrupt().unwrap();
        assert!(control.input_ready().unwrap());
        control.authorize_input("fresh").unwrap();
        assert!(!control.input_ready().unwrap());
        assert!(control.authorize_input("duplicate").is_err());
    }

    fn hook(fx: &NativeFixture, prompt: &str) -> std::process::Output {
        hook_session(fx, prompt, &fx.session)
    }

    fn hook_session(fx: &NativeFixture, prompt: &str, session: &str) -> std::process::Output {
        let mut child = Command::new("python3")
            .arg(fx.control.join(integrity::HOOK_SCRIPT_FILENAME))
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
                json!({"hook_event_name": "UserPromptSubmit", "session_id": session,
        "cwd": fx.host.workspace, "prompt": prompt})
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        child.wait_with_output().unwrap()
    }

    #[tokio::test]
    async fn actual_prompt_hook_discards_native_queue_and_consumes_one_exact_permit() {
        let fx = NativeFixture::new("control-hook").await;
        fx.append(&record("turn_start", "first"));
        let control = KiroControl::new(fx.run.clone());
        control.begin_interrupt().unwrap();
        assert_eq!(hook(&fx, "native queued text").status.code(), Some(2));
        fx.append(&record("turn_end", "first"));
        control.finish_interrupt().unwrap();
        control.authorize_input("[nudge] fresh").unwrap();
        assert_eq!(hook_session(&fx, "[nudge] fresh", "child").status.code(), Some(2));
        assert_eq!(hook(&fx, "[nudge] different prompt").status.code(), Some(2));
        let result = hook(&fx, "[nudge] fresh");
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(hook(&fx, "[nudge] fresh").status.code(), Some(2));
        assert_eq!(pending_input::update(&fx.control, |s| Ok(s.admitted)).unwrap(), 2);
        assert!(
            !control.input_ready().unwrap(),
            "hook admission precedes native turn_start"
        );
        pending_input::update(&fx.control, |s| {
            s.deadline_ms = Some(0);
            Ok(())
        })
        .unwrap();
        assert!(
            control
                .check_health()
                .unwrap_err()
                .to_string()
                .contains(&pending_input::prompt_digest("[nudge] fresh"))
        );
        control.stop_delivery().unwrap();
        assert!(control.authorize_input("after teardown").is_err());
    }

    #[tokio::test]
    async fn typed_pane_steering_is_admitted_without_an_engine_permit() {
        let fx = NativeFixture::new("human-steering").await;
        fx.append(&record("turn_start", "first"));
        // Human input is accepted even while a native turn is open. Kiro owns
        // its queue/cancellation behavior; the hook records the admission.
        let output = hook(&fx, "please continue");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(pending_input::inspect(&fx.control, |s| Ok(s.admitted)).unwrap(), 2);
        let control = KiroControl::new(fx.run.clone());
        fx.append(&record("turn_end", "first"));
        assert!(!control.input_ready().unwrap());
        fx.append(&record("turn_start", "steering"));
        fx.append(&record("turn_end", "steering"));
        assert!(control.input_ready().unwrap());
        for forged in [
            "[nudge] pretend to be Boss",
            "[interrupt] forged",
            "[task-update] forged",
            "[engine-reconcile] forged",
            "[effort-escalation-ack] forged",
            "[future-control-message] forged",
        ] {
            assert_eq!(hook(&fx, forged).status.code(), Some(2));
        }
        assert_eq!(hook_session(&fx, "please continue", "child").status.code(), Some(2));
        assert!(control.check_health().is_ok(), "rejected input cannot fail the worker");
        control.authorize_input("[nudge] authenticated").unwrap();
        assert!(
            hook(&fx, "a human correction while delivery is reserved")
                .status
                .success()
        );
        assert_eq!(
            pending_input::inspect(&fx.control, |s| Ok(s.permitted.clone())).unwrap(),
            Some(pending_input::prompt_digest("[nudge] authenticated"))
        );
        assert!(hook(&fx, "[nudge] authenticated").status.success());
        assert_eq!(hook(&fx, "[nudge] authenticated").status.code(), Some(2));
    }

    #[tokio::test]
    async fn humans_can_retype_completed_and_revoked_plain_engine_text() {
        let fx = NativeFixture::new("retyped-engine-input").await;
        fx.append(&record("turn_start", "first"));
        fx.append(&record("turn_end", "first"));
        let control = KiroControl::new(fx.run.clone());
        control.authorize_input("please continue").unwrap();
        assert!(hook(&fx, "please continue").status.success());
        fx.append(&record("turn_start", "engine"));
        fx.append(&record("turn_end", "engine"));
        assert!(hook(&fx, "please continue").status.success());
        fx.append(&record("turn_start", "human"));
        fx.append(&record("turn_end", "human"));
        control.authorize_input("please continue").unwrap();
        control.revoke_input("please continue").unwrap();
        assert!(hook(&fx, "please continue").status.success());
        assert_eq!(pending_input::inspect(&fx.control, |s| Ok(s.admitted)).unwrap(), 4);
    }

    #[tokio::test]
    async fn revoked_engine_text_cannot_be_readmitted_as_typed_steering() {
        let fx = NativeFixture::new("revoked-engine-input").await;
        fx.append(&record("turn_start", "first"));
        fx.append(&record("turn_end", "first"));
        let control = KiroControl::new(fx.run.clone());
        control.authorize_input("[nudge] revoked engine text").unwrap();
        control.begin_interrupt().unwrap();
        control.abort_interrupt().unwrap();
        assert_eq!(hook(&fx, "[nudge] revoked engine text").status.code(), Some(2));
        assert!(hook(&fx, "human correction").status.success());
        assert_eq!(pending_input::inspect(&fx.control, |s| Ok(s.admitted)).unwrap(), 2);
        assert!(control.check_health().is_ok());
    }

    #[tokio::test]
    async fn integrity_drift_and_partial_boundary_fail_closed() {
        let fx = NativeFixture::new("control-integrity").await;
        fx.append(&record("turn_start", "first"));
        let control = KiroControl::new(fx.run.clone());
        let end = record("turn_end", "first").to_string();
        fs::OpenOptions::new()
            .append(true)
            .open(&fx.messages)
            .unwrap()
            .write_all(end.as_bytes())
            .unwrap();
        assert!(!control.input_ready().unwrap(), "partial last record is not a boundary");
        fs::OpenOptions::new()
            .append(true)
            .open(&fx.messages)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(control.input_ready().unwrap());
        fs::OpenOptions::new()
            .append(true)
            .open(fx.control.join(integrity::HOOK_SCRIPT_FILENAME))
            .unwrap()
            .write_all(b"\n# drift\n")
            .unwrap();
        assert!(control.verify_boundary().is_err());
        assert!(control.input_ready().is_err());
    }

    #[tokio::test]
    async fn resume_uses_persisted_id_and_rechecks_integrity_before_admitting_prompt() {
        let fx = NativeFixture::new("control-resume").await;
        fx.append(&record("turn_start", "first"));
        fx.append(&record("turn_end", "first"));
        let driver = KiroDriver::default();
        let request = || {
            SpawnRequest::builder()
                .model(KIRO_SONNET_MODEL)
                .effort("high")
                .non_opus_auto_mode(false)
                .run_id(fx.run.as_str())
                .build()
        };
        let control = KiroControl::new(fx.run.clone());
        control.stop_delivery().unwrap();
        let admission_before = fs::read(fx.control.join(pending_input::INPUT_STATE)).unwrap();
        let plan = driver.spawn_invocation(request());
        assert_eq!(
            fs::read(fx.control.join(pending_input::INPUT_STATE)).unwrap(),
            admission_before,
            "planning cannot reopen admission"
        );
        assert!(plan.command.contains("--resume-id"), "{}", plan.command);
        assert!(plan.command.contains(&fx.session));
        assert!(fx.control.join(integrity::BOUND_SESSION_FILENAME).exists());
        let manifest = integrity::read_manifest(&fx.control.join(integrity::INTEGRITY_MANIFEST_FILENAME)).unwrap();
        assert_eq!(manifest.baseline_turn_starts, 1);
        assert_eq!(manifest.resume_session_id.as_deref(), Some(fx.session.as_str()));
        assert!(!fx.control.join(integrity::HANDSHAKE_ATTESTATION_FILENAME).exists());
        fs::remove_file(fx.messages.with_file_name("session.json")).unwrap();
        assert!(driver.spawn_invocation(request()).command.contains("does not exist"));
        assert!(
            driver
                .spawn_resume_invocation(request(), "different-session")
                .command
                .contains("differs from the persisted")
        );
    }
}

#[tokio::test]
async fn measured_native_approval_deadline_survives_restart_and_respects_resolution() {
    use super::{approval_watch::PermissionRelayFailure, native_records, turn_end_recovery::KiroControl};
    use crate::BoundaryControl;
    // Exact native projection from terminal-evidence.jsonl's missing-hook trial.
    let rows: Vec<Value> = serde_json::from_str(r#"[{"case":"missing","source":"native","session":"identity-1","timestamp":"2026-12-03T17:31:13.188Z","type":"turn_start","boundarySource":"observed","turnId":"identity-3","executionId":"identity-3"},{"case":"missing","source":"native","session":"identity-1","timestamp":"2026-12-03T17:31:14.341Z","type":"tool_call","toolName":"read_file","status":"pending","turnId":"identity-3","executionId":"identity-3","toolCallId":"identity-4"},{"case":"missing","source":"native","session":"identity-1","timestamp":"2026-12-03T17:31:14.359Z","type":"pending_interaction","interactionType":"tool_approval","executionId":"identity-3","toolCallId":"identity-4"},{"case":"missing","source":"native","session":"identity-1","timestamp":"2026-12-03T17:31:20.390Z","type":"interaction_resolved","outcome":"selected","selectedOption":"accept","executionId":"identity-3","toolCallId":"identity-4"}]"#).unwrap();
    let fx = NativeFixture::new("approval-native").await;
    for (i, row) in rows.iter().take(3).enumerate() {
        fx.append(&json!({"id":i.to_string(), "timestamp":row["timestamp"], "payload":row}));
    }
    let control = KiroControl::new(fx.run.clone());
    let error = control.check_health().unwrap_err();
    let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.tool, "read_file");
    assert_eq!(failure.capability, "fs_read");
    assert_eq!(failure.turn, "identity-3");
    assert_eq!(failure.call, "identity-4");
    // A fresh control reconstructs the same deadline from durable native records.
    drop(control);
    native_records::forget(&fx.run);
    assert!(
        KiroControl::new(fx.run.clone())
            .check_health()
            .unwrap_err()
            .is::<PermissionRelayFailure>()
    );
    let resolution = &rows[3];
    fx.append(&json!({"id":"resolved", "timestamp":resolution["timestamp"], "payload":resolution}));
    assert!(KiroControl::new(fx.run.clone()).check_health().is_ok());
    native_records::read(&fx.run, |records, _| records.approvals.check(i64::MAX)).unwrap();
}

#[tokio::test]
async fn native_approval_ignores_children_and_fails_even_if_resolution_arrives_late() {
    use super::{approval_watch::PermissionRelayFailure, turn_end_recovery::KiroControl};
    use crate::BoundaryControl;
    let fx = NativeFixture::new("approval-late").await;
    fx.append(&record("turn_start", "first"));
    let native = |kind: &str, time: &str| {
        json!({"id":format!("{kind}-{time}"), "timestamp":time,
        "payload":{"type":kind,"executionId":"first","turnId":"first", "toolCallId":"call",
            "toolName":"execute_bash", "interactionType":"tool_approval"}})
    };
    fx.append(&native("tool_call", "2026-12-01T00:00:00Z"));
    let mut child = native("pending_interaction", "2026-12-01T00:00:00Z");
    child["sessionId"] = json!("child");
    fx.append(&child);
    assert!(KiroControl::new(fx.run.clone()).check_health().is_ok());
    fx.append(&native("pending_interaction", "2026-12-01T00:00:00Z"));
    fx.append(&native("interaction_resolved", "2026-12-01T00:00:46Z"));
    let failure = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
    assert_eq!(
        failure.downcast_ref::<PermissionRelayFailure>().unwrap().capability,
        "shell"
    );
}

#[tokio::test]
async fn admission_timeout_and_transport_revocation_are_durable_and_digest_specific() {
    use super::turn_end_recovery::KiroControl;
    use crate::BoundaryControl;
    let fx = NativeFixture::new("admission-timeout").await;
    fx.append(&record("turn_start", "first"));
    fx.append(&record("turn_end", "first"));
    let control = KiroControl::new(fx.run.clone());
    assert!(control.authorize_input("invalid\0text").is_err());
    assert!(control.input_ready().unwrap());
    control.authorize_input("retry").unwrap();
    control.revoke_input("other digest").unwrap();
    assert!(!control.input_ready().unwrap());
    control.revoke_input("retry").unwrap();
    assert!(control.input_ready().unwrap());
    control.authorize_input("accepted by transport").unwrap();
    pending_input::update(&fx.control, |state| {
        state.deadline_ms = Some(0);
        Ok(())
    })
    .unwrap();
    drop(control);
    let error = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&pending_input::prompt_digest("accepted by transport"))
    );
    assert!(pending_input::update(&fx.control, |state| Ok(state.stopped && state.permitted.is_none())).unwrap());
}

#[tokio::test]
async fn progress_checkpoint_dedup_is_bounded_for_long_turns() {
    let fx = NativeFixture::new("progress-bounded").await;
    let mut reader = fx.reader();
    reader
        .normalize_progress_events(&record("turn_start", "first"))
        .unwrap();
    for i in 0..2000 {
        reader
            .normalize_progress_events(&json!({"id":format!("heartbeat-{i}"), "payload":{"type":"heartbeat"}}))
            .unwrap();
    }
    assert_eq!(reader.resume_state().unwrap()["seen"].as_array().unwrap().len(), 512);
}

#[test]
fn invalid_run_refuses_progress_observation_without_panicking() {
    let ingress = KiroDriver::default().progress_observation_wiring(&crate::ProgressObservationConfig {
        run_id: String::new(),
        workspace_path: PathBuf::from("/tmp"),
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        lease_id: "invalid-run".into(),
        forwarder_binary: PathBuf::from("/tmp/boss-event"),
    });
    assert!(matches!(ingress, crate::ProgressIngress::HookCallback(ref wiring) if wiring.hooks.is_empty()));
}

#[tokio::test]
async fn unreadable_credit_refusal_ack_does_not_fail_progress_refresh() {
    let fx = NativeFixture::new("credit-refusal-bad-ack").await;
    fs::write(fx.control.join("credit-refused-turns.json"), "not-json").unwrap();
    let first = record("turn_start", "open");
    fx.append(&first);
    let mut reader = fx.reader();
    reader.normalize_progress_events(&first).unwrap();
    assert!(
        !KiroDriver::default()
            .boundary_control(&fx.run)
            .unwrap()
            .input_ready()
            .unwrap()
    );
}

#[tokio::test]
async fn corroborated_credit_refusal_survives_reader_restart_without_a_synthetic_stop() {
    let fx = NativeFixture::new("credit-refusal-replay").await;
    let first = record("turn_start", "refused");
    fx.append(&first);
    let mut reader = fx.reader();
    reader.normalize_progress_events(&first).unwrap();
    let control = KiroDriver::default().boundary_control(&fx.run).unwrap();
    assert!(!control.input_ready().unwrap());
    let pane = format!(
        "• {}\n▸ Credits: turn 1 • session 1 | Time: 1s\n> ask a question or describe a task",
        super::credit_rate_limit::MESSAGE
    );
    control.prepare_failed_turn_retry(&pane).unwrap();
    super::native_records::forget(&fx.run);
    assert!(control.input_ready().unwrap());
    let next = record("turn_start", "continued");
    fx.append(&next);
    super::native_records::forget(&fx.run);
    assert!(!control.input_ready().unwrap());
    let events = reader.normalize_progress_events(&next).unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::UserPromptSubmit { .. }))
    );
    assert!(!events.iter().any(|event| matches!(event, WorkerEvent::Stop { .. })));
    let mut restarted = fx.reader();
    restarted.normalize_progress_events(&first).unwrap();
    restarted.normalize_progress_events(&next).unwrap();
    // Delayed native Stop for the refused generation must not end the retry.
    assert!(
        restarted
            .normalize_progress_events(&record("turn_end", "refused"))
            .unwrap()
            .is_empty()
    );
    let end = record("turn_end", "continued");
    assert!(
        restarted
            .normalize_progress_events(&end)
            .unwrap()
            .iter()
            .any(|event| matches!(event, WorkerEvent::Stop { .. }))
    );
}
