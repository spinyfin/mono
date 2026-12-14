use super::*;

#[test]
fn legacy_reset_requests_require_handoff_and_force_is_explicit() {
    for force in [None, Some(false), Some(true)] {
        let mut value = serde_json::json!({
            "type": "recreate_coordinator", "expected_spawn_token": "token",
        });
        if let Some(force) = force {
            value["force_without_handoff"] = serde_json::json!(force);
        }
        let request: FrontendRequest = serde_json::from_value(value).unwrap();
        assert!(matches!(request, FrontendRequest::RecreateCoordinator {
            force_without_handoff, reason: CoordinatorRecreateReason::ModelMismatch, ..
        } if force_without_handoff == force.unwrap_or(false)));
    }
}

#[test]
fn context_size_rotation_reason_round_trips_on_the_wire() {
    let serialized = serde_json::to_value(CoordinatorRecreateReason::ContextSizeRotation).unwrap();
    assert_eq!(serialized, serde_json::json!("context_size_rotation"));
    let decoded: CoordinatorRecreateReason = serde_json::from_value(serialized).unwrap();
    assert_eq!(decoded, CoordinatorRecreateReason::ContextSizeRotation);
}
