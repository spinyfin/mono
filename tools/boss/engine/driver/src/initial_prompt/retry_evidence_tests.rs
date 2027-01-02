use super::*;

#[test]
fn retry_requires_positive_evidence_before_any_brief_paste() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert!(!brief_was_not_attempted(home));
    fs::write(home.join(UNDELIVERED_MARKER), "").unwrap();
    assert!(
        !brief_was_not_attempted(home),
        "legacy undelivered includes partial pastes"
    );
    for attempted in [
        serde_json::Value::Null,
        serde_json::json!(true),
        serde_json::json!(false),
    ] {
        let failure = serde_json::json!({"step": "startup_failed", "at_ms": 1, "brief_attempted": attempted});
        fs::write(home.join(DELIVERY_LOG), format!("{failure}\n")).unwrap();
        assert_eq!(brief_was_not_attempted(home), attempted == false);
    }
    fs::write(home.join(DELIVERED_MARKER), "").unwrap();
    assert!(!brief_was_not_attempted(home));
    fs::remove_file(home.join(DELIVERED_MARKER)).unwrap();
    for step in ["ready", "paste_sent", "submit_sent"] {
        let earlier = serde_json::json!({"step": step, "at_ms": 1});
        let failure = serde_json::json!({"step": "startup_failed", "at_ms": 2, "brief_attempted": false});
        fs::write(home.join(DELIVERY_LOG), format!("{earlier}\n{failure}\n")).unwrap();
        assert!(!brief_was_not_attempted(home), "{step} must prevent a retry");
    }
}

#[test]
fn agy_launch_config_uses_composer_frame_for_both_quota_groups_only() {
    use crate::AgentDriver;
    for driver in [
        crate::AgyDriver::default(),
        crate::AgyDriver::new(crate::agy::AgyQuotaGroup::ThirdParty),
    ] {
        let config: serde_json::Value = serde_json::from_str(&launcher_config(&driver).unwrap()).unwrap();
        assert_eq!(config["composer_ready_marker"], "────\n>\n────");
        assert_eq!(
            config["composer_ready_flag"],
            crate::flags::COMPOSER_FRAME_READINESS.name
        );
        assert!(
            driver
                .launcher_starting_markers()
                .contains(&crate::agy::SELECT_LOGIN_METHOD.to_owned())
        );
    }
    let config: serde_json::Value = serde_json::from_str(&launcher_config(&crate::ClaudeDriver).unwrap()).unwrap();
    assert!(config["composer_ready_marker"].is_null());
}
