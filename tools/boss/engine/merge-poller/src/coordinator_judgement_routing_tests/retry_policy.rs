use super::*;

#[tokio::test]
async fn coordinator_infrastructure_answer_cannot_retry_a_worker_retried_check() {
    let (db, candidate) = seed(0);
    let failures = [failure("crash")];
    let triage = || {
        ci_infra_triage::triage_infra_failures_before_dispatch(
            &db,
            &CoordinatorOn,
            &candidate,
            "head-1",
            &failures,
            stub_factory,
        )
    };
    assert_eq!(triage().await, ci_infra_triage::InfraTriageOutcome::HandledByInfraRetry);
    let event = db
        .list_gatekeeper_events_for_item(&candidate.work_item_id)
        .unwrap()
        .into_iter()
        .find(|e| e.disposition.is_none())
        .unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("spawn"))
        .unwrap()
        .unwrap();
    db.resolve_gatekeeper_event(
        &GatekeeperBinding {
            event_id: event.id,
            spawn_token: "spawn".into(),
        },
        "provider failure",
        GatekeeperResolution::CiClassify {
            classification: boss_protocol::CiCoordinatorClassification::Infrastructure,
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(crate::work::CiRemediationInsertInput {
            product_id: candidate.product_id.clone(),
            work_item_id: candidate.work_item_id.clone(),
            pr_url: PR.into(),
            pr_number: 4402,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: serde_json::json!([{"name":"crash", "target_url":failures[0].target_url}]).to_string(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_ci_remediation_retriggered(&attempt.id).unwrap();
    assert!(matches!(
        triage().await,
        ci_infra_triage::InfraTriageOutcome::FallbackToFix { .. }
    ));
    let rows = db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 20)
        .unwrap();
    assert!(rows.iter().all(|row| row.retry_job_id.is_none()));
}
