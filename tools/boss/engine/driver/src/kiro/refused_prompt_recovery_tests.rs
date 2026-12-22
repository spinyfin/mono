use super::KiroControl;
use crate::kiro::{native_records, pending_input, progress_tests::NativeFixture};
use crate::{BoundaryControl, BoundaryControlOptions};
use serde_json::json;

fn ended(fx: &NativeFixture, reason: &str) {
    fx.append(&json!({"id":"start", "payload":{"type":"turn_start", "turnId":"first"}}));
    fx.append(&json!({"id":"end", "payload":{"type":"turn_end", "turnId":"first", "stopReason":reason}}));
}

fn hook(fx: &NativeFixture, id: &str, code: i64) {
    fx.append(&json!({"id":id, "payload":{"type":"ContextualHookInvoked", "name":"boss-UserPromptSubmit", "status":"completed", "exitCode":code}}));
}

fn user(fx: &NativeFixture, id: &str) {
    fx.append(&json!({"id":id, "payload":{"type":"user", "content":[{"type":"text", "text":"continue the work"}]}}));
}

#[tokio::test]
async fn refused_text_after_error_can_cancel_and_resubmit_with_default_attribution() {
    let fx = NativeFixture::new("refused-text-cancel").await;
    ended(&fx, "error");
    hook(&fx, "refusal", 2);
    user(&fx, "refused");
    let control = KiroControl::new(&fx.run);
    let detail = control.unsettled_detail().unwrap();
    assert!(detail.contains("pending native prompt: true"), "{detail}");
    assert!(detail.contains("prompt-hook refusals: 1"), "{detail}");
    assert!(!control.input_ready().unwrap());
    control.begin_interrupt().unwrap();
    assert!(control.interrupt_settled().unwrap());
    control.finish_interrupt().unwrap();
    native_records::forget(&fx.run);
    assert!(control.input_ready().unwrap());
    control.authorize_input("continue the work").unwrap();
    control.revoke_input("continue the work").unwrap();
    // The acknowledgement cannot consume another, unrefused user record.
    user(&fx, "later");
    native_records::forget(&fx.run);
    control.begin_interrupt().unwrap();
    assert!(!control.interrupt_settled().unwrap());
}

#[tokio::test]
async fn refused_text_after_error_allows_failed_turn_retry_without_pane_evidence() {
    let fx = NativeFixture::new("refused-text-retry").await;
    ended(&fx, "error");
    hook(&fx, "refusal", 1);
    user(&fx, "refused");
    let control = KiroControl::new(&fx.run);
    control.prepare_failed_turn_retry("").unwrap();
    native_records::forget(&fx.run);
    control.prepare_failed_turn_retry("").unwrap();
    control.authorize_input("retry").unwrap();
}

async fn refused_prompt_recovery_preserves(case: &str) {
    let fx = NativeFixture::new(case).await;
    ended(&fx, if case == "success" { "end_turn" } else { "error" });
    if case == "older-input" {
        user(&fx, "older");
    }
    hook(&fx, "refusal", 2);
    if case == "passed" {
        hook(&fx, "pass", 0);
    }
    if case == "stale-refusal" {
        fx.append(&json!({"id":"blank", "payload":{"type":"user", "content":[]}}));
    }
    user(&fx, "pending");
    if case == "active" {
        fx.append(&json!({"id":"next", "payload":{"type":"turn_start", "turnId":"next"}}));
    }
    if case == "admitted" {
        pending_input::update(&fx.control, |state| {
            state.admitted = 2;
            Ok(())
        })
        .unwrap();
    }
    let control = KiroControl::with_options(
        &fx.run,
        BoundaryControlOptions {
            kiro_probe_delivery: case != "disabled",
            ..Default::default()
        },
    );
    assert!(control.prepare_failed_turn_retry("").is_err(), "{case}");
    control.begin_interrupt().unwrap();
    assert!(!control.interrupt_settled().unwrap(), "{case}");
    assert!(
        native_records::orphaned_prompt_acks(&fx.run).unwrap().is_empty(),
        "{case}"
    );
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_active_turn() {
    refused_prompt_recovery_preserves("active").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_successful_turn() {
    refused_prompt_recovery_preserves("success").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_admitted_input() {
    refused_prompt_recovery_preserves("admitted").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_passed_hook() {
    refused_prompt_recovery_preserves("passed").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_older_input() {
    refused_prompt_recovery_preserves("older-input").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_stale_refusal() {
    refused_prompt_recovery_preserves("stale-refusal").await;
}

#[tokio::test]
async fn refused_prompt_recovery_preserves_disabled_probe() {
    refused_prompt_recovery_preserves("disabled").await;
}
