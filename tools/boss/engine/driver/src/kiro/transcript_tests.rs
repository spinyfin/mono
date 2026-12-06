use super::*;
use crate::kiro::home::{kiro_home_for_run, reclaim_kiro_run};
use crate::kiro::native_records;
use crate::kiro::progress::{KiroBinding, KiroProgress};
use crate::kiro::progress_tests::NativeFixture;
use crate::kiro::tests::KiroTestFixture;
use crate::kiro::{KiroDriver, KiroRuntimeState};
use crate::transcript_store::persistable_transcript_path;
use crate::{AgentDriver, ProgressSessionNormalizer};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;

const CAPTURED: &str = include_str!("testdata/transcript.jsonl");

fn rows(jsonl: &str) -> Vec<Value> {
    jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("fixture row is JSON"))
        .collect()
}

fn normalized(jsonl: &str) -> Vec<Value> {
    let mut session = KiroTranscriptSession::default();
    rows(jsonl).into_iter().map(|row| session.normalize(row)).collect()
}

fn kinds(entries: &[Value]) -> Vec<&str> {
    entries.iter().filter_map(|entry| entry["type"].as_str()).collect()
}

#[test]
fn captured_terminal_records_reshape_to_canonical_entries() {
    let entries = normalized(CAPTURED);
    assert_eq!(entries[0]["type"], "system");
    assert_eq!(entries[0]["subtype"], "hook");
    assert_eq!(
        entries[1],
        json!({
            "type": "user",
            "text": "Read the workspace marker file",
            "timestamp": "2026-12-03T17:31:13.158Z",
            "id": "missing-user",
        })
    );
    assert_eq!(entries[2]["subtype"], "turn_start");

    let call = &entries[3]["content"][0];
    assert_eq!(call["type"], "tool_use");
    assert_eq!(call["name"], "Read");
    assert_eq!(call["input"]["file_path"], "/tmp/KIRO_TERMINAL_AUTHORIZED_READ");
    assert_eq!(call["input"]["kiro_tool_name"], "read_file");

    assert_eq!(entries[5]["type"], "system");
    assert_eq!(entries[5]["subtype"], "pending_interaction");
    assert_eq!(entries[5]["interactionType"], "tool_approval");
    assert_eq!(entries[5]["toolCallId"], "identity-4");
    assert!(
        entries[5].get("awaiting_input").is_none(),
        "pending_interaction is evidence, never AwaitingInputSignal: {}",
        entries[5]
    );

    assert_eq!(entries[6]["subtype"], "interaction_resolved");
    assert_eq!(entries[6]["outcome"], "selected");
    assert_eq!(entries[6]["selectedOption"], "accept");

    let result = &entries[7];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_name"], "Read");
    assert_eq!(result["tool_input"]["file_path"], "/tmp/KIRO_TERMINAL_AUTHORIZED_READ");
    assert_eq!(result["content"], "KIRO_TERMINAL_AUTHORIZED_READ");
    assert_eq!(result["is_error"], false);

    assert_eq!(entries[9]["content"][0]["text"], "KIRO_TERMINAL_AUTHORIZED_READ");
    assert_eq!(entries[9]["type"], "assistant");

    let usage = entries
        .iter()
        .find(|entry| entry["subtype"] == "usage_summary")
        .expect("usage_summary");
    assert_eq!(usage["unit"], "credit");
    assert_eq!(usage["promptTurnSummaries"][0]["unit"], "credit");
    assert_eq!(usage["promptTurnSummaries"][0]["usage"], 0.05240020187396351);
    assert!(usage.get("input_tokens").is_none());
    assert!(usage.get("output_tokens").is_none());

    let split = entries
        .iter()
        .find(|entry| entry["subtype"] == "credit_split")
        .expect("creditSplit");
    assert_eq!(split["unit"], "credit");
    assert_eq!(split["credits"]["main"], 0.0891193294527363);
    assert_eq!(split["credits"]["auxiliary"], 0.0058450264013267);
    assert_eq!(split["credits"]["delegated"], 0);
    assert!(split.get("tokens").is_none());

    assert_eq!(
        kinds(&entries),
        [
            "system",
            "user",
            "system",
            "assistant",
            "system",
            "system",
            "system",
            "tool_result",
            "system",
            "assistant",
            "system",
            "system",
            "system",
            "system",
        ]
    );
}

#[test]
fn isolated_normalize_still_surfaces_assistant_text() {
    let raw = json!({
        "id": "a1",
        "timestamp": "2026-12-03T17:31:21.609Z",
        "payload": {
            "type": "assistant",
            "content": [{"type": "text", "text": "[blocked] reason=\"native-dialect fixture needs a coordinator decision\""}]
        }
    });
    let out = normalize_native_record(raw);
    assert_eq!(out["type"], "assistant");
    assert_eq!(
        out["content"][0]["text"],
        "[blocked] reason=\"native-dialect fixture needs a coordinator decision\""
    );
}

#[test]
fn already_canonical_rows_pass_through() {
    let raw = json!({"type": "user", "text": "hello"});
    assert_eq!(normalize_native_record(raw.clone()), raw);
}

#[test]
fn unmatched_tool_result_keeps_body_without_inventing_a_call() {
    let raw = json!({
        "id": "orphan",
        "payload": {
            "type": "tool_result",
            "toolCallId": "missing",
            "success": false,
            "content": "no matching call"
        }
    });
    let out = normalize_native_record(raw);
    assert_eq!(out["type"], "tool_result");
    assert_eq!(out["content"], "no matching call");
    assert_eq!(out["is_error"], true);
    assert!(out.get("tool_name").is_none());
}

#[test]
fn sensitive_read_is_dropped_after_canonical_reshape() {
    let raw = json!({
        "id": "secret-read",
        "payload": {
            "type": "tool_call",
            "toolName": "read_file",
            "toolCallId": "secret",
            "args": {"path": "/Users/demo/.ssh/id_rsa"}
        }
    });
    let out = normalize_native_record(raw);
    assert_eq!(out["content"][0]["name"], "Read");
    assert_eq!(out["content"][0]["input"]["file_path"], "/Users/demo/.ssh/id_rsa");
    assert!(
        boss_engine_live_status_redact::should_drop_entry(&out),
        "canonical Read of ~/.ssh must be redacted: {out}"
    );
}

#[test]
fn error_payload_is_system_evidence_not_command_outcome() {
    let raw = json!({
        "id": "err",
        "payload": {"type": "error", "message": "the run was ended by a signal"}
    });
    let out = normalize_native_record(raw);
    assert_eq!(out["type"], "system");
    assert_eq!(out["subtype"], "error");
    assert_eq!(out["message"], "the run was ended by a signal");
    assert!(out.get("command_outcome").is_none());
}

#[tokio::test]
async fn partial_line_is_held_until_newline_then_truncation_resets() {
    let fx = NativeFixture::new("transcript-partial").await;
    let captured = rows(CAPTURED);
    let first = serde_json::to_string(&captured[1]).unwrap();
    fs::write(&fx.messages, format!("{first}\n")).unwrap();
    native_records::read(&fx.run, |records, complete| {
        assert!(complete);
        assert!(records.pending_user);
        Ok(())
    })
    .unwrap();

    let mut file = fs::OpenOptions::new().append(true).open(&fx.messages).unwrap();
    let second = serde_json::to_string(&captured[3]).unwrap();
    write!(file, "{}", &second[..second.len() / 2]).unwrap();
    native_records::read(&fx.run, |records, complete| {
        assert!(!complete, "partial last line must not be consumed");
        assert!(records.pending_user);
        Ok(())
    })
    .unwrap();
    writeln!(file, "{}", &second[second.len() / 2..]).unwrap();
    native_records::read(&fx.run, |_, complete| {
        assert!(complete, "completed line must be consumed");
        Ok(())
    })
    .unwrap();

    fs::write(&fx.messages, format!("{first}\n")).unwrap();
    native_records::read(&fx.run, |records, complete| {
        assert!(complete, "truncation/replacement must re-read from the start");
        assert!(records.pending_user);
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn bound_messages_jsonl_is_the_persistable_transcript_path() {
    let fx = NativeFixture::new("transcript-bound-path").await;
    let mut progress = KiroProgress::new(&crate::ProgressSessionConfig {
        run_id: Some(fx.run.clone()),
        source: crate::ProgressStreamSource::AgentJsonlFile,
        transcript_path: Some(fx.messages.clone()),
        ..Default::default()
    });
    let recorded = progress
        .transcript_path_for_session(&json!({}))
        .expect("bound session has a messages.jsonl path");
    let recorded_path = Path::new(&recorded);
    assert_eq!(recorded_path, persistable_transcript_path(&fx.messages).as_path());
    assert!(recorded_path.ends_with("messages.jsonl"));
    assert!(
        recorded.contains("/transcripts/kiro/sessions/"),
        "recorded path must be the durable store, got {recorded}"
    );

    let (_, bound_messages) = KiroBinding(fx.run.clone()).bound().unwrap().unwrap();
    assert_eq!(
        fs::canonicalize(&bound_messages).unwrap(),
        fs::canonicalize(&fx.messages).unwrap()
    );
}

#[tokio::test]
async fn recorded_transcript_survives_reclaim_and_home_removal() {
    let host = KiroTestFixture::new(None, true);
    let run_id = "transcript-retain";
    let driver = KiroDriver::default();
    let state = driver
        .provision_workspace(&host.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let kiro_home = kiro_home_for_run(run_id).unwrap();
    let sessions = kiro_home.join("sessions");
    assert!(
        fs::symlink_metadata(&sessions).unwrap().file_type().is_symlink(),
        "provision must link sessions into the durable store"
    );

    let sess_dir = sessions.join("ws-key").join("sess-retain");
    fs::create_dir_all(&sess_dir).unwrap();
    let stamped = sess_dir.join("messages.jsonl");
    fs::write(&stamped, CAPTURED).unwrap();

    let recorded = persistable_transcript_path(&stamped);
    assert_ne!(recorded.as_path(), stamped.as_path());
    assert_eq!(fs::read_to_string(&recorded).unwrap(), CAPTURED);

    let containment = driver
        .transcript_containment_root(run_id)
        .unwrap()
        .expect("contained kiro transcripts");
    assert!(
        recorded.starts_with(&containment),
        "recorded {} must stay under {}",
        recorded.display(),
        containment.display()
    );

    reclaim_kiro_run(&runtime).unwrap();
    assert!(
        recorded.is_file(),
        "durable transcript must survive reclaim: {}",
        recorded.display()
    );
    assert_eq!(fs::read_to_string(&recorded).unwrap(), CAPTURED);

    fs::remove_dir_all(&runtime.container_dir).unwrap();
    assert!(!stamped.exists(), "ephemeral stamp is gone with the home");
    assert!(recorded.is_file(), "durable transcript must survive home removal");
    assert_eq!(fs::read_to_string(&recorded).unwrap(), CAPTURED);
}
