//! An Antigravity reviewer leaf driven through the real proposal RPC seam:
//! batch dispatch with a configured `claude` + `agy` pair, non-empty leaf
//! reports delivered over `SubmitProposal` with socket-peer attribution, the
//! supervisor's consolidated verdict citing the agy leaf's finding id, and the
//! driver the transcript reader resolves for the agy leaf. The runtime is the
//! suite's fake app runtime, so no live agy session is launched.
use super::*;
use boss_protocol::{ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchStatus, ReviewDrivers};

fn finding(title: &str) -> Value {
    json!({
        "severity": "high", "category": "correctness", "confidence": "high",
        "file": "src/lib.rs", "title": title, "problem": "p", "impact": "i",
        "suggested_fix": "f", "static_evidence": "e", "needs_runtime_verification": false
    })
}

fn report_with(batch_id: &str, findings: Vec<Value>) -> Value {
    json!({
        "batch_id": batch_id,
        "target_sha": "head-sha",
        "report": {
            "batch_id": batch_id,
            "pr_url": "https://github.com/example/repo/pull/42",
            "target_sha": "head-sha",
            "phase": "pre_merge",
            "summary": "Reported.",
            "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
            "findings": findings
        }
    })
}

async fn submit_as(state: &Arc<ServerState>, execution_id: &str, kind: ProposalKind, payload: Value) -> WorkerProposal {
    state
        .worker_registry
        .register(std::process::id() as libc::pid_t, execution_id.to_owned());
    submitted(
        call_with_peer(
            state,
            Some(std::process::id() as libc::pid_t),
            submit_request(execution_id, kind, payload),
        )
        .await,
    )
    .0
}

#[tokio::test]
async fn agy_leaf_findings_flow_through_the_rpc_seam_to_a_supervisor_verdict() {
    let (state, dir) = test_server_state_with_fakes();
    state
        .work_db
        .set_review_drivers(ReviewDrivers::new("claude", "agy"))
        .unwrap();
    let (_ordinary_execution_id, root_id) = new_execution(&state, "Review target");
    let boss_work_db::ReviewBatchDispatch::Created { batch, executions } = state
        .work_db
        .create_pre_merge_review_batch(
            boss_work_db::ReviewBatchCreateInput::builder()
                .cycle_root_id(root_id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected a fresh review batch")
    };
    let members = state.work_db.review_batch_members(&batch.id).unwrap();
    let agy_member = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::AgyReviewer)
        .expect("the configured pair must mint an agy leaf");
    let agy_execution = agy_member.execution_id.clone().unwrap();
    let claude_execution = members
        .iter()
        .find(|member| member.role == ReviewBatchMemberRole::ClaudeReviewer)
        .and_then(|member| member.execution_id.clone())
        .unwrap();
    assert!(executions.iter().any(|execution| execution.id == agy_execution));
    for (execution_id, run_id) in [(&agy_execution, "review-1"), (&claude_execution, "review-2")] {
        state
            .work_db
            .start_execution_run(
                execution_id,
                run_id,
                "repo",
                &format!("lease-{run_id}"),
                &format!("workspace-{run_id}"),
                dir.path().to_str().unwrap(),
            )
            .unwrap();
    }
    assert_eq!(
        boss_engine_completion::driver_transcript::resolve_execution_driver_slug(&state.work_db, &agy_execution)
            .as_deref(),
        Some("agy"),
        "the agy leaf's transcript must be read with the agy driver, not the review-pool Claude override",
    );

    let agy_report = submit_as(
        &state,
        &agy_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![finding("agy-found defect")]),
    )
    .await;
    assert_eq!(agy_report.state, ProposalState::Applied);
    let stored: Value = serde_json::from_str(&agy_report.payload_json).unwrap();
    assert_eq!(stored["report"]["findings"][0]["id"], "agy-1");
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );

    let claude_report = submit_as(
        &state,
        &claude_execution,
        ProposalKind::ReviewReport,
        report_with(&batch.id, vec![]),
    )
    .await;
    assert_eq!(claude_report.state, ProposalState::Applied);
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Supervising
    );

    let supervisor = state
        .work_db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let supervisor_execution = supervisor.execution_id.unwrap();
    state
        .work_db
        .start_execution_run(
            &supervisor_execution,
            "review-3",
            "repo",
            "lease-review-3",
            "workspace-review-3",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let verdict = submit_as(
        &state,
        &supervisor_execution,
        ProposalKind::ReviewVerdict,
        json!({
            "batch_id": batch.id,
            "verdict": {
                "batch_id": batch.id,
                "pr_url": "https://github.com/example/repo/pull/42",
                "target_sha": "head-sha",
                "phase": "pre_merge",
                "summary": "One confirmed defect.",
                "revision_warranted": true,
                "findings": [{
                    "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
                    "file": "src/lib.rs", "title": "Consolidated defect", "detail": "Merged.",
                    "sources": ["agy-1"]
                }],
                "rejected": [],
                "contradictions": []
            }
        }),
    )
    .await;
    assert_eq!(verdict.state, ProposalState::Proposed, "{verdict:?}");
    assert_eq!(
        state.work_db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
    let members = state.work_db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .filter(|member| member.role.leaf_driver_slug().is_some())
            .all(|member| member.status == ReviewBatchMemberStatus::Reported)
    );
}
