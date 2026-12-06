//! Fixture tests for unanswered Kiro approvals. Native rows come from the
//! committed terminal evidence; adapter-reported and unanswerable classes are
//! constructed on the same watch.

use super::approval_watch::{
    self, ApprovalWatch, PermissionRelayCause, PermissionRelayFailure, pane_text_corroborates_approval_prompt,
    record_adapter_failure,
};
use super::progress_tests::{NativeFixture, record};
use super::turn_end_recovery::KiroControl;
use crate::BoundaryControl;
use serde_json::{Value, json};

fn append_native_evidence(fx: &NativeFixture, contents: &str) {
    for (i, line) in contents.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(line).unwrap();
        if row["source"] != "native" {
            continue;
        }
        fx.append(&json!({"id": i.to_string(), "timestamp": row["timestamp"], "payload": row}));
    }
}

fn screen_text(contents: &str) -> String {
    contents
        .lines()
        .filter_map(|line| {
            let row: Value = serde_json::from_str(line).ok()?;
            (row["source"] == "screen").then(|| row["text"].as_str().unwrap_or_default().to_owned())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_unanswered_read(error: anyhow::Error, cause: PermissionRelayCause) {
    let failure = error
        .downcast_ref::<PermissionRelayFailure>()
        .unwrap_or_else(|| panic!("expected PermissionRelayFailure, got {error:#}"));
    assert_eq!(failure.tool, "read_file");
    assert_eq!(failure.capability, "fs_read");
    assert_eq!(failure.turn, "identity-3");
    assert_eq!(failure.call, "identity-4");
    assert_eq!(failure.cause, cause);
    let text = failure.to_string();
    assert!(text.contains("Kiro permission relay failed"), "{text}");
    assert!(text.contains("read_file"), "{text}");
    assert!(text.contains("fs_read"), "{text}");
    assert!(text.contains("never answered"), "{text}");
    assert!(!text.to_ascii_lowercase().contains("waiting"), "{text}");
    assert!(!text.to_ascii_lowercase().contains("denied by"), "{text}");
}

#[tokio::test]
async fn missing_adapter_evidence_fails_as_unanswered_permission_relay() {
    let contents = include_str!("testdata/pending-approval-missing.jsonl");
    assert!(
        pane_text_corroborates_approval_prompt(&screen_text(contents)),
        "committed pane copy must corroborate, not trigger"
    );
    let fx = NativeFixture::new("approval-missing").await;
    append_native_evidence(&fx, contents);
    assert_unanswered_read(
        KiroControl(fx.run.clone()).check_health().unwrap_err(),
        PermissionRelayCause::UnansweredDeadline,
    );
}

#[tokio::test]
async fn adapter_past_deadline_evidence_fails_as_unanswered_permission_relay() {
    let contents = include_str!("testdata/pending-approval-timeout.jsonl");
    assert!(pane_text_corroborates_approval_prompt(&screen_text(contents)));
    let fx = NativeFixture::new("approval-timeout").await;
    append_native_evidence(&fx, contents);
    assert_unanswered_read(
        KiroControl(fx.run.clone()).check_health().unwrap_err(),
        PermissionRelayCause::UnansweredDeadline,
    );
}

#[tokio::test]
async fn pane_text_alone_does_not_fail_health() {
    let fx = NativeFixture::new("approval-pane-only").await;
    fx.append(&record("turn_start", "first"));
    fx.append(&record("turn_end", "first"));
    assert!(KiroControl(fx.run.clone()).check_health().is_ok());
    assert!(pane_text_corroborates_approval_prompt(
        "Read File requires approval\n❯ Allow once\n  Deny once"
    ));
}

#[tokio::test]
async fn adapter_reported_sidecar_fails_immediately_before_native_deadline() {
    let fx = NativeFixture::new("approval-adapter-reported").await;
    fx.append(&record("turn_start", "first"));
    let future = "2099-01-01T00:00:00Z";
    fx.append(&json!({
        "id": "tool",
        "timestamp": future,
        "payload": {
            "type": "tool_call",
            "toolName": "execute_bash",
            "turnId": "first",
            "executionId": "first",
            "toolCallId": "call",
        }
    }));
    fx.append(&json!({
        "id": "pending",
        "timestamp": future,
        "payload": {
            "type": "pending_interaction",
            "interactionType": "tool_approval",
            "executionId": "first",
            "toolCallId": "call",
        }
    }));
    assert!(
        KiroControl(fx.run.clone()).check_health().is_ok(),
        "a pending approval whose deadline has not elapsed must not fail yet"
    );
    record_adapter_failure(
        &fx.control,
        &PermissionRelayFailure::adapter_reported(
            "first".into(),
            "call".into(),
            "execute_bash".into(),
            "shell".into(),
            "hook crashed".into(),
        ),
    )
    .unwrap();
    let error = KiroControl(fx.run.clone()).check_health().unwrap_err();
    let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.cause, PermissionRelayCause::AdapterReported);
    assert_eq!(failure.tool, "execute_bash");
    assert_eq!(failure.capability, "shell");
    let text = failure.to_string();
    assert!(text.contains("never answered"), "{text}");
    assert!(text.contains("permission adapter reported"), "{text}");
    assert!(text.contains("hook crashed"), "{text}");
}

#[test]
fn observe_hook_fails_immediately_without_waiting_for_deadline() {
    let mut watch = ApprovalWatch::default();
    watch.observe_hook(&json!({
        "hook_event_name": "PermissionRelayFailure",
        "tool_name": "read_file",
        "toolCallId": "identity-4",
        "session_id": "identity-3",
        "detail": "adapter stdout was rejected",
        "permission": {"capability": "fs_read"},
    }));
    let error = watch.check(0).unwrap_err();
    let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.cause, PermissionRelayCause::AdapterReported);
    assert_eq!(failure.tool, "read_file");
    assert_eq!(failure.capability, "fs_read");
    assert!(failure.to_string().contains("adapter stdout was rejected"));
}

#[tokio::test]
async fn unanswerable_prompt_classes_fail_as_named_permission_relay() {
    for (label, class) in [
        ("protected path", "protected-path"),
        ("organization policy", "organization"),
        ("administration prompt", "administration"),
        ("changed input after edit", "changed-input"),
    ] {
        let fx = NativeFixture::new(&format!("approval-unanswerable-{class}")).await;
        fx.append(&record("turn_start", "first"));
        fx.append(&json!({
            "id": "tool",
            "timestamp": "2026-12-01T00:00:00Z",
            "payload": {
                "type": "tool_call",
                "toolName": "fs_write",
                "turnId": "first",
                "executionId": "first",
                "toolCallId": "call",
            }
        }));
        fx.append(&json!({
            "id": "pending",
            "timestamp": "2026-12-01T00:00:00Z",
            "payload": {
                "type": "pending_interaction",
                "interactionType": "tool_approval",
                "executionId": "first",
                "toolCallId": "call",
                "promptClass": label,
            }
        }));
        let error = KiroControl(fx.run.clone()).check_health().unwrap_err();
        let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
        assert_eq!(failure.cause, PermissionRelayCause::Unanswerable, "{class}");
        assert_eq!(failure.tool, "fs_write", "{class}");
        assert_eq!(failure.capability, "fs_write", "{class}");
        assert_eq!(failure.prompt_class.as_deref(), Some(class), "{class}");
        let text = failure.to_string();
        assert!(text.contains("never answered"), "{text}");
        assert!(text.contains(&format!("unanswerable {class} prompt")), "{text}");
    }
}

#[test]
fn sidecar_roundtrip_preserves_adapter_reported_failure() {
    let dir = tempfile::tempdir().unwrap();
    let failure = PermissionRelayFailure::adapter_reported(
        "turn".into(),
        "call".into(),
        "read_file".into(),
        "fs_read".into(),
        "malformed hook output".into(),
    );
    record_adapter_failure(dir.path(), &failure).unwrap();
    let loaded = approval_watch::load_recorded_failure(dir.path()).unwrap().unwrap();
    assert_eq!(loaded, failure);
}
