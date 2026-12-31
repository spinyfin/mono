use super::*;
use boss_protocol_client_operator::v1::*;

fn request(target: RetentionTarget, dry_run: bool) -> RunRetentionPassRequest {
    RunRetentionPassRequest {
        target: target as i32,
        policy: Some(RetentionPolicy {
            max_age_secs: 86_400,
            max_total_bytes: 123_456,
            keep_per_work_item: 7,
        }),
        dry_run,
    }
}

#[tokio::test]
async fn every_retention_target_forwards_policy_and_dry_run() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    *fixture.retention_report.lock().unwrap() = RetentionPassReport {
        scanned: 10,
        deleted: 3,
        deleted_bytes: 4,
        skipped_live: 1,
        kept_in_policy: 2,
        errors: 5,
        already_absent: 6,
        kept_for_transcripts: 7,
        kept_for_transcripts_bytes: 8,
        reclaimed_rows: 9,
        deleted_blobs: 11,
        reclaimed_bytes: 12,
        orphans_deleted: 13,
        driver_homes_reclaimed: 14,
    };
    for (index, target) in [
        RetentionTarget::Executions,
        RetentionTarget::Attachments,
        RetentionTarget::CodexHomes,
        RetentionTarget::GrokHomes,
        RetentionTarget::AgyHomes,
    ]
    .into_iter()
    .enumerate()
    {
        let dry_run = index % 2 == 0;
        let response = clients
            .hosts
            .run_retention_pass(req(request(target, dry_run), None))
            .await
            .unwrap()
            .into_inner();
        let report = response.report.unwrap();
        assert_eq!(report.scanned, 10);
        assert_eq!(report.deleted, 3);
        assert_eq!(report.deleted_bytes, 4);
        assert_eq!(report.skipped_live, 1);
        assert_eq!(report.kept_in_policy, 2);
        assert_eq!(report.errors, 5);
        assert_eq!(report.already_absent, 6);
        assert_eq!(report.kept_for_transcripts, 7);
        assert_eq!(report.kept_for_transcripts_bytes, 8);
        assert_eq!(report.reclaimed_rows, 9);
        assert_eq!(report.deleted_blobs, 11);
        assert_eq!(report.reclaimed_bytes, 12);
        assert_eq!(report.orphans_deleted, 13);
        assert_eq!(report.driver_homes_reclaimed, 14);
    }

    {
        let calls = fixture.retention_calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        for (index, (_, policy, dry_run)) in calls.iter().enumerate() {
            let policy = policy.expect("bossctl always sends its policy");
            assert_eq!(policy.max_age_secs, 86_400);
            assert_eq!(policy.max_total_bytes, 123_456);
            assert_eq!(policy.keep_per_work_item, 7);
            assert_eq!(*dry_run, index % 2 == 0);
        }
        assert_eq!(calls[0].0, RetentionPassTarget::Executions);
        assert_eq!(calls[1].0, RetentionPassTarget::Attachments);
        assert_eq!(calls[2].0, RetentionPassTarget::CodexHomes);
        assert_eq!(calls[3].0, RetentionPassTarget::GrokHomes);
        assert_eq!(calls[4].0, RetentionPassTarget::AgyHomes);
    }
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn retention_pass_switch_refuses_before_calling_the_runtime() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    fixture
        .flags
        .set(boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG, false)
        .unwrap();
    let status = clients
        .hosts
        .run_retention_pass(req(request(RetentionTarget::Executions, true), None))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
        boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG
    );
    assert!(fixture.retention_calls.lock().unwrap().is_empty());

    // The general operator API switch still gates the operation too.
    fixture
        .flags
        .set(boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG, true)
        .unwrap();
    fixture.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    let status = clients
        .hosts
        .run_retention_pass(req(request(RetentionTarget::Executions, true), None))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
        CLIENT_OPERATOR_API_FLAG
    );
    assert!(fixture.retention_calls.lock().unwrap().is_empty());
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn background_coordinator_may_not_run_a_retention_pass() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Coordinator, Some(std::process::id() as i32)).await;
    let status = clients
        .hosts
        .run_retention_pass(req(request(RetentionTarget::Attachments, false), None))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert!(fixture.retention_calls.lock().unwrap().is_empty());
    fixture.server.shutdown().await;
}
