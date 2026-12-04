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
    assert_eq!(reader.resume_state().unwrap()["ledger"]["stops"], json!(["old"]));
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
        let control = KiroControl(fx.run.clone());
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
        let control = KiroControl(fx.run.clone());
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
        let control = KiroControl(fx.run.clone());
        control.begin_interrupt().unwrap();
        assert_eq!(hook(&fx, "native queued text").status.code(), Some(2));
        fx.append(&record("turn_end", "first"));
        control.finish_interrupt().unwrap();
        assert_eq!(hook(&fx, "still queued text").status.code(), Some(2));
        control.authorize_input("fresh").unwrap();
        assert_eq!(hook_session(&fx, "fresh", "child").status.code(), Some(2));
        assert_eq!(hook(&fx, "different prompt").status.code(), Some(2));
        let result = hook(&fx, "fresh");
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(hook(&fx, "fresh").status.code(), Some(2));
        assert_eq!(pending_input::update(&fx.control, |s| Ok(s.admitted)).unwrap(), 2);
        assert!(
            !control.input_ready().unwrap(),
            "hook admission precedes native turn_start"
        );
        control.stop_delivery().unwrap();
        assert!(control.authorize_input("after teardown").is_err());
    }

    #[tokio::test]
    async fn integrity_drift_and_partial_boundary_fail_closed() {
        let fx = NativeFixture::new("control-integrity").await;
        fx.append(&record("turn_start", "first"));
        let control = KiroControl(fx.run.clone());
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
        let plan = driver.spawn_invocation(request());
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
