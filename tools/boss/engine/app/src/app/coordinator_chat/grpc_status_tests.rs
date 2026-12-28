use super::*;

#[test]
fn typed_errors_keep_their_codes_and_internal_failures_are_opaque() {
    let stale = grpc_status(
        CoordinatorInstanceError::StaleGeneration {
            expected: "old".into(),
            current: "new".into(),
        }
        .into(),
    );
    assert_eq!(stale.code(), boss_client_grpc::Status::failed_precondition("x").code());
    assert!(stale.message().contains("expected_generation_id"));

    let invalid = grpc_status(CoordinatorInstanceError::InvalidArgument("bad id".into()).into());
    assert_eq!(invalid.code(), boss_client_grpc::Status::invalid_argument("x").code());
    assert_eq!(invalid.message(), "bad id");

    let revoked = grpc_status(CoordinatorInstanceError::DeviceRevoked.into());
    assert_eq!(
        revoked.code(),
        boss_client_grpc::Status::failed_precondition("x").code()
    );

    for precondition in [
        CoordinatorInstanceError::ResetInProgress,
        CoordinatorInstanceError::SessionChanged,
        CoordinatorInstanceError::ReplacementBusy,
    ] {
        let status = grpc_status(precondition.into());
        assert_eq!(status.code(), boss_client_grpc::Status::failed_precondition("x").code());
    }

    let internal = grpc_status(anyhow::anyhow!("tmux socket vanished"));
    assert_eq!(internal.code(), boss_client_grpc::Status::internal("x").code());
    assert_eq!(internal.message(), "coordinator instance operation failed");
    assert!(!internal.message().contains("tmux"));
}
