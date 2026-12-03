//! Diagnostics for withdrawal service failures and an unresponsive service.
use super::*;
use boss_engine_coordinator_chat::ChatError;
use serde_json::Value;

#[test]
fn withdrawal_failure_and_timeout_have_distinct_redacted_audit_reasons() {
    let _audit = crate::audit::lock_audit_globals_for_tests();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let audit_path = crate::audit::default_audit_log_path().unwrap();
        let before_len = std::fs::read_to_string(&audit_path).map(|s| s.len()).unwrap_or(0);
        let stages = Stages::new(DELIVERY_TIMEOUT, "tok-withdraw-diagnostics");
        let error = stages
            .await_withdrawal(async {
                Err(ChatError::NotRunning(
                    "connection closed; password=private-value".into(),
                ))
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection closed"));
        assert!(!error.to_string().contains("private-value"));
        let error = stages.await_withdrawal(std::future::pending()).await.unwrap_err();
        assert_eq!(error.to_string(), "withdrawal timed out after 6000 ms");
        let log = std::fs::read_to_string(audit_path).unwrap();
        let events: Vec<Value> = log[before_len..]
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|v| v["event"] == CHAT_DELIVERY_STAGE_EVENT && v["spawn_token"] == "tok-withdraw-diagnostics")
            .collect();
        assert_eq!(events.len(), 2);
        for event in &events {
            assert_eq!(event["stage"], "prompt_withdraw_failed");
        }
        let reason = events[0]["reason"].as_str().unwrap();
        assert!(
            reason.contains("the chat backend is not running: connection closed"),
            "{reason}"
        );
        assert!(!reason.contains("private-value"), "{reason}");
        assert_eq!(events[1]["reason"], "withdrawal timed out after 6000 ms");
    });
}
