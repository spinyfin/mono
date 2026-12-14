//! Fixture tests for unanswered Kiro approvals. Native rows come from the
//! committed terminal evidence; adapter-reported failures exercise the
//! production `boss-event` hook path and durable sidecar fallback.

use super::approval_watch::{
    self, ApprovalWatch, PermissionRelayCause, PermissionRelayFailure, RELAY_FAILURE_FILENAME,
    pane_text_corroborates_approval_prompt, record_adapter_failure,
};
use super::classify_error::classify_kiro_error;
use super::profile::KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS;
use super::progress::KiroProgress;
use super::progress_tests::{NativeFixture, record};
use super::turn_end_recovery::KiroControl;
use crate::{BoundaryControl, ProgressSessionConfig, ProgressSessionNormalizer, WorkerErrorClass};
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
        KiroControl::new(fx.run.clone()).check_health().unwrap_err(),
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
        KiroControl::new(fx.run.clone()).check_health().unwrap_err(),
        PermissionRelayCause::UnansweredDeadline,
    );
}

#[tokio::test]
async fn pane_text_alone_does_not_fail_health() {
    let fx = NativeFixture::new("approval-pane-only").await;
    fx.append(&record("turn_start", "first"));
    fx.append(&record("turn_end", "first"));
    assert!(KiroControl::new(fx.run.clone()).check_health().is_ok());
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
        KiroControl::new(fx.run.clone()).check_health().is_ok(),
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
    let error = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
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

#[test]
fn evidence_fixtures_enforce_exact_deadline_boundary_and_early_resolution() {
    for (name, contents) in [
        ("missing", include_str!("testdata/pending-approval-missing.jsonl")),
        ("timeout", include_str!("testdata/pending-approval-timeout.jsonl")),
    ] {
        let mut watch = ApprovalWatch::default();
        let mut pending_ms = None;
        for (i, line) in contents.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            let row: Value = serde_json::from_str(line).unwrap();
            if row["source"] != "native" {
                continue;
            }
            let wrapped = json!({"id": i.to_string(), "timestamp": row["timestamp"], "payload": row});
            watch.observe(&wrapped, Some("identity-3")).unwrap();
            if row["type"] == "pending_interaction" {
                pending_ms = Some(
                    chrono::DateTime::parse_from_rfc3339(row["timestamp"].as_str().unwrap())
                        .unwrap()
                        .timestamp_millis(),
                );
            }
        }
        let pending_ms = pending_ms.expect("fixture must contain pending_interaction");
        let deadline_ms = pending_ms + KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS as i64 * 1000;
        assert!(
            watch.check(deadline_ms - 1).is_ok(),
            "{name}: must not fail 1ms before deadline"
        );
        assert_unanswered_read(
            watch.check(deadline_ms).unwrap_err(),
            PermissionRelayCause::UnansweredDeadline,
        );

        let mut resolved_early = watch.clone();
        let before_deadline = chrono::DateTime::from_timestamp_millis(deadline_ms - 1)
            .unwrap()
            .to_rfc3339();
        resolved_early
            .observe(
                &json!({
                    "id": "resolved-early",
                    "timestamp": before_deadline,
                    "payload": {
                        "type": "interaction_resolved",
                        "executionId": "identity-3",
                        "toolCallId": "identity-4",
                    }
                }),
                Some("identity-3"),
            )
            .unwrap();
        assert!(
            resolved_early.check(deadline_ms).is_ok(),
            "{name}: resolution before deadline must clear pending approval"
        );
        assert!(resolved_early.check(deadline_ms + 60_000).is_ok());

        let mut resolved_at_deadline = watch;
        let at_deadline = chrono::DateTime::from_timestamp_millis(deadline_ms)
            .unwrap()
            .to_rfc3339();
        resolved_at_deadline
            .observe(
                &json!({
                    "id": "resolved-late",
                    "timestamp": at_deadline,
                    "payload": {
                        "type": "interaction_resolved",
                        "executionId": "identity-3",
                        "toolCallId": "identity-4",
                    }
                }),
                Some("identity-3"),
            )
            .unwrap();
        assert_unanswered_read(
            resolved_at_deadline.check(deadline_ms).unwrap_err(),
            PermissionRelayCause::UnansweredDeadline,
        );
    }
}

#[tokio::test]
async fn hook_callback_permission_relay_failure_fails_health_without_sidecar() {
    let fx = NativeFixture::new("approval-hook-only").await;
    fx.append(&record("turn_start", "first"));
    let future = "2099-01-01T00:00:00Z";
    fx.append(&json!({
        "id": "tool",
        "timestamp": future,
        "payload": {
            "type": "tool_call",
            "toolName": "read_file",
            "turnId": "first",
            "executionId": "first",
            "toolCallId": "call-1",
        }
    }));
    fx.append(&json!({
        "id": "pending",
        "timestamp": future,
        "payload": {
            "type": "pending_interaction",
            "interactionType": "tool_approval",
            "executionId": "first",
            "toolCallId": "call-1",
        }
    }));
    assert!(KiroControl::new(fx.run.clone()).check_health().is_ok());

    let mut progress = KiroProgress::new(&ProgressSessionConfig {
        run_id: Some(fx.run.clone()),
        ..ProgressSessionConfig::default()
    });
    let events = progress
        .normalize_progress_events(&json!({
            "hook_event_name": "PermissionRelayFailure",
            "permission_relay_failed": true,
            "tool_name": "read_file",
            "permission": {"capability": "fs_read"},
            "turnId": "first",
            "toolCallId": "call-1",
            "detail": "adapter raised RuntimeError",
            "run_id": fx.run,
        }))
        .unwrap();
    assert!(events.is_empty(), "relay failure must not emit awaiting_input");
    // Remove the durable sidecar to prove the in-memory ApprovalWatch hook path
    // alone fails health immediately.
    let _ = std::fs::remove_file(fx.control.join(RELAY_FAILURE_FILENAME));
    let error = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
    let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.cause, PermissionRelayCause::AdapterReported);
    assert_eq!(failure.tool, "read_file");
    assert_eq!(failure.capability, "fs_read");
    assert!(failure.to_string().contains("adapter raised RuntimeError"));
}

#[tokio::test]
async fn malformed_sidecar_fails_as_typed_permanent_permission_relay_error() {
    for bad in ["", "{truncated", "[]", r#"{"unexpected": true}"#] {
        let fx = NativeFixture::new("approval-bad-sidecar").await;
        std::fs::write(fx.control.join(RELAY_FAILURE_FILENAME), bad).unwrap();
        let error = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
        let failure = error
            .downcast_ref::<PermissionRelayFailure>()
            .unwrap_or_else(|| panic!("malformed sidecar {bad:?} must yield PermissionRelayFailure, got {error:#}"));
        assert_eq!(failure.cause, PermissionRelayCause::AdapterReported);
        let text = failure.to_string();
        assert!(text.contains("unreadable permission-relay-failure.json"), "{text}");
        assert_eq!(classify_kiro_error(&text), WorkerErrorClass::Permanent);
    }
}

#[test]
fn sidecar_roundtrip_preserves_adapter_reported_failure_and_respects_run_scope() {
    let dir = tempfile::tempdir().unwrap();
    let mut failure = PermissionRelayFailure::adapter_reported(
        "turn".into(),
        "call".into(),
        "read_file".into(),
        "fs_read".into(),
        "malformed hook output".into(),
    );
    failure.run_id = Some("run-a".into());
    record_adapter_failure(dir.path(), &failure).unwrap();
    let loaded = approval_watch::load_recorded_failure(dir.path(), "run-a")
        .unwrap()
        .unwrap();
    assert_eq!(loaded, failure);
    assert!(
        approval_watch::load_recorded_failure(dir.path(), "run-other")
            .unwrap()
            .is_none(),
        "sidecar scoped to another run must not fail this run"
    );
}

#[tokio::test]
async fn non_default_prompt_class_pending_interaction_fails_as_unanswered_deadline() {
    // Supplemental coverage for prompt classes PermissionRequest cannot answer
    // (protected-path, organization, administration, changed-input): until live
    // terminal captures confirm their native shape, any `tool_approval`
    // `pending_interaction` carrying non-default class metadata falls through
    // the generic unanswered-approval deadline.
    for prompt_class in ["protected_path", "organization", "administration", "changed_input"] {
        let mut watch = ApprovalWatch::default();
        let pending_ts = "2026-12-03T17:31:14.359Z";
        let pending_ms = chrono::DateTime::parse_from_rfc3339(pending_ts)
            .unwrap()
            .timestamp_millis();
        let deadline_ms = pending_ms + KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS as i64 * 1000;
        watch
            .observe(
                &json!({
                    "id": "call",
                    "timestamp": "2026-12-03T17:31:14.341Z",
                    "payload": {
                        "type": "tool_call",
                        "toolName": "fs_write",
                        "turnId": "turn-1",
                        "executionId": "turn-1",
                        "toolCallId": "call-unanswerable",
                    }
                }),
                Some("turn-1"),
            )
            .unwrap();
        watch
            .observe(
                &json!({
                    "id": "pending",
                    "timestamp": pending_ts,
                    "payload": {
                        "type": "pending_interaction",
                        "interactionType": "tool_approval",
                        "promptClass": prompt_class,
                        "reason": prompt_class,
                        "executionId": "turn-1",
                        "toolCallId": "call-unanswerable",
                    }
                }),
                Some("turn-1"),
            )
            .unwrap();
        assert!(
            watch.check(deadline_ms - 1).is_ok(),
            "{prompt_class}: must not fail 1ms before deadline"
        );
        let err = watch.check(deadline_ms).unwrap_err();
        let failure = err
            .downcast_ref::<PermissionRelayFailure>()
            .unwrap_or_else(|| panic!("{prompt_class}: expected PermissionRelayFailure, got {err:#}"));
        assert_eq!(failure.cause, PermissionRelayCause::UnansweredDeadline);
        assert_eq!(failure.tool, "fs_write");
        assert_eq!(failure.capability, "fs_write");
        let text = failure.to_string();
        assert!(text.contains("never answered"), "{prompt_class}: {text}");
        assert_eq!(classify_kiro_error(&text), WorkerErrorClass::Permanent);
    }

    let fx = NativeFixture::new("approval-unanswerable-class").await;
    fx.append(&record("turn_start", "turn-1"));
    fx.append(&json!({
        "id": "tool",
        "timestamp": "2026-12-03T17:31:14.341Z",
        "payload": {
            "type": "tool_call",
            "toolName": "fs_write",
            "turnId": "turn-1",
            "executionId": "turn-1",
            "toolCallId": "call-protected",
        }
    }));
    fx.append(&json!({
        "id": "pending",
        "timestamp": "2026-12-03T17:31:14.359Z",
        "payload": {
            "type": "pending_interaction",
            "interactionType": "tool_approval",
            "promptClass": "protected_path",
            "executionId": "turn-1",
            "toolCallId": "call-protected",
        }
    }));
    let err = KiroControl::new(fx.run.clone()).check_health().unwrap_err();
    let failure = err.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.cause, PermissionRelayCause::UnansweredDeadline);
    assert_eq!(failure.tool, "fs_write");
    assert_eq!(failure.capability, "fs_write");
}
