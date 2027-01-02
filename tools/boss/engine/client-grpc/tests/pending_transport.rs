use super::*;
use boss_protocol_client::negotiate::PENDING_WORK_CAPABILITY;

#[tokio::test]
async fn paired_device_must_negotiate_and_switch_controls_both_calls() {
    let mut f = Fixture::start(None).await;
    let list = ListPendingWorkRequest {
        product_id: "product".into(),
    };
    let start = StartWorkItemRequest {
        work_item_id: "task".into(),
    };
    assert_eq!(
        f.remote_board
            .list_pending_work(request(list.clone(), None))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    assert_eq!(
        f.board
            .start_work_item(request(start.clone(), None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let paired = f.pair().await;
    let token = Some(paired.bearer_token.as_str());
    assert_eq!(
        f.remote_board
            .list_pending_work(request(list.clone(), token))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert_eq!(
        f.remote_board
            .start_work_item(request(start.clone(), token))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let handshake = HandshakeRequest {
        min_wire_epoch: 1,
        max_wire_epoch: 1,
        client_platform: "ios".into(),
        client_version: "test".into(),
        client_capabilities: vec![PENDING_WORK_CAPABILITY.into()],
    };
    let reply = f
        .remote_session
        .handshake(request(handshake.clone(), token))
        .await
        .unwrap()
        .into_inner();
    let Some(handshake_response::Outcome::Accepted(accepted)) = reply.outcome else {
        panic!("handshake rejected")
    };
    assert!(
        accepted
            .server_capabilities
            .iter()
            .any(|c| c == PENDING_WORK_CAPABILITY)
    );
    f.remote_board
        .list_pending_work(request(list.clone(), token))
        .await
        .unwrap();
    let started = f
        .remote_board
        .start_work_item(request(start.clone(), token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(started.outcome(), StartWorkOutcome::Queued);
    assert_eq!(started.reason, "All workers are busy.");
    assert_eq!(
        f.remote_board
            .start_work_item(request(StartWorkItemRequest::default(), token))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    f.flags.set("client_pending_work", false).unwrap();
    assert_eq!(
        f.remote_board
            .list_pending_work(request(list.clone(), token))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        f.remote_board
            .start_work_item(request(start.clone(), token))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    let reply = f
        .remote_session
        .handshake(request(handshake.clone(), token))
        .await
        .unwrap()
        .into_inner();
    let Some(handshake_response::Outcome::Accepted(accepted)) = reply.outcome else {
        panic!("handshake rejected")
    };
    assert!(
        !accepted
            .server_capabilities
            .iter()
            .any(|c| c == PENDING_WORK_CAPABILITY)
    );
    f.flags.set("client_pending_work", true).unwrap();
    let old_phone = HandshakeRequest {
        client_capabilities: vec![],
        ..handshake
    };
    f.remote_session.handshake(request(old_phone, token)).await.unwrap();
    assert_eq!(
        f.remote_board
            .start_work_item(request(start, token))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
}
