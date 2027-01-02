use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn request() -> ClientMergeWhenReadyRequest {
    ClientMergeWhenReadyRequest {
        work_item_id: "item".into(),
        client_request_id: "request".into(),
        expected_head_sha: "head".into(),
        design_plan_consent: None,
    }
}

#[tokio::test]
async fn phone_merge_cancelled_waiter_retries_join_owned_execution_and_replay() {
    let store = PhoneMergeIdempotencyStore::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let first = {
        let store = store.clone();
        let calls = calls.clone();
        tokio::spawn(async move {
            store
                .execute("phone".into(), &request(), move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    Ok(ClientMergeWhenReadyResponse {
                        detail: "accepted once".into(),
                        ..Default::default()
                    })
                })
                .await
        })
    };
    entered_rx.await.unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let retry = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .execute("phone".into(), &request(), || async { panic!("retry must join") })
                .await
        })
    };
    release_tx.send(()).unwrap();
    let result = retry.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let replay = store
        .execute("phone".into(), &request(), || async { panic!("must replay") })
        .await
        .unwrap();
    assert_eq!(result, replay);
    assert_eq!(result.detail, "accepted once");
    let mut changed = request();
    changed.expected_head_sha = "new-head".into();
    let error = store
        .execute("phone".into(), &changed, || async { panic!("must refuse") })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::AlreadyExists);
}

#[tokio::test]
async fn phone_merge_caller_scopes_are_independent_and_errors_can_be_retried() {
    let store = PhoneMergeIdempotencyStore::default();
    let error = store
        .execute("phone-a".into(), &request(), || async {
            Err(Box::new(GrpcStatus::unavailable("storage unavailable")))
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    for scope in ["phone-a", "phone-b"] {
        let result = store
            .execute(scope.into(), &request(), || async {
                Ok(ClientMergeWhenReadyResponse {
                    detail: "executed".into(),
                    ..Default::default()
                })
            })
            .await
            .unwrap();
        assert_eq!(result.detail, "executed");
    }
}
