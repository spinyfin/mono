//! The merge-queue CI evidence gate on `done` applies to runs that push code, not
//! to a progression run. A progression run is bound to the same work item as the
//! CI-fix revision but holds no checkout, so it cannot produce rebased build
//! evidence; if the gate covered it, every outcome would be refused and the run
//! would end `no disposition`.
use super::*;
use crate::queue_ci_evidence::REQUIRED;
use crate::test_support::create_test_chore;

/// `item` with an unresolved merge-queue CI attempt bound to it, the shape of a
/// CI-fix revision whose failure was captured from the queue.
fn queue_ci_failure(fx: &Fx, item: &str) {
    let attempt = fx
        .db
        .insert_ci_remediation_with_queue_base(
            CiRemediationInsertInput {
                product_id: fx.product.clone(),
                work_item_id: item.to_owned(),
                pr_url: "https://github.com/spinyfin/mono/pull/4022".into(),
                pr_number: 4022,
                head_branch: "feature".into(),
                head_sha_at_trigger: "b".repeat(40),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: json!([{
                    "name": "buildkite/mono/bazel-build-test",
                    "target_url": "https://buildkite.com/flunge/mono/builds/20619#failed-job"
                }])
                .to_string(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("c".repeat(40)),
            },
            Some(&"d".repeat(40)),
        )
        .unwrap()
        .unwrap();
    fx.db.set_ci_remediation_revision_task_id(&attempt.id, item).unwrap();
}

fn worker_run(fx: &Fx, item: &str) -> String {
    fx.db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(item)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap()
        .id
}

#[test]
fn a_progression_run_that_filed_a_child_revision_ends_progressed_despite_failing_queue_ci() {
    let fx = fx();
    let item = fx.pr_item("Fix queue CI", "failure");
    queue_ci_failure(&fx, &item);
    let run = fx.run(&item, FINGERPRINT, "S1_ci_failure");
    fx.applied(
        &run,
        ProposalKind::Revise,
        json!({"brief": "Cut the clippy analysis cost."}),
    );

    let outcome = done(
        &fx,
        &run,
        json!({"outcome": "delivered", "summary": "Filed a child revision for the lint timeout."}),
        "end",
    );

    assert_eq!(
        outcome.proposal.state,
        ProposalState::Applied,
        "{:?}",
        outcome.proposal.decision_reason
    );
    assert_eq!(
        fx.db.progression_disposition(&run).unwrap(),
        Some(ProgressionDisposition::Progressed)
    );
    let finished = fx.db.finish_progression_declared(&run).unwrap().expect("finished");
    assert_eq!(
        finished.execution.status,
        ExecutionStatus::Completed,
        "a run that declared is completed, never `failed: no disposition`"
    );
}

#[test]
fn a_progression_run_that_takes_no_action_still_records_an_explicit_reason() {
    let fx = fx();
    let item = fx.pr_item("Fix queue CI", "failure");
    queue_ci_failure(&fx, &item);
    let run = fx.run(&item, FINGERPRINT, "S1_ci_failure");

    let outcome = done(
        &fx,
        &run,
        json!({"outcome": "no_changes_needed", "summary": "The failing check is an infrastructure timeout; no verb addresses it."}),
        "end",
    );

    assert_eq!(
        outcome.proposal.state,
        ProposalState::Applied,
        "{:?}",
        outcome.proposal.decision_reason
    );
    assert_eq!(
        fx.db.progression_disposition(&run).unwrap(),
        Some(ProgressionDisposition::NoAction)
    );
    fx.db.finish_progression_declared(&run).unwrap().expect("finished");
    // The reason is the declaration's recorded summary, which finalization copies to the run.
    let summary: Option<String> = fx
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT json_extract(payload_json, '$.summary') FROM worker_proposals
             WHERE execution_id = ?1 AND kind = 'run_done' AND state = 'applied'",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    assert!(summary.unwrap().contains("infrastructure timeout"));
}

#[test]
fn a_code_pushing_worker_on_the_same_item_is_still_refused_without_evidence() {
    let fx = fx();
    let item = fx.pr_item("Fix queue CI", "failure");
    queue_ci_failure(&fx, &item);
    let worker = worker_run(&fx, &item);

    for outcome in ["delivered", "no_changes_needed"] {
        let refused = done(
            &fx,
            &worker,
            json!({"outcome": outcome, "summary": "Fixed it."}),
            &format!("worker-{outcome}"),
        );
        assert_eq!(refused.proposal.state, ProposalState::Rejected, "{outcome}");
        assert!(
            refused.proposal.decision_reason.unwrap().contains(REQUIRED),
            "{outcome} must name the verification requirement"
        );
    }
    assert_eq!(fx.db.execution_run_done_outcome(&worker).unwrap(), None);

    // Reporting that it cannot finish claims no repair, so it needs no evidence.
    let blocked = done(
        &fx,
        &worker,
        json!({"outcome": "blocked", "summary": "Waiting on another change."}),
        "worker-blocked",
    );
    assert_eq!(
        blocked.proposal.state,
        ProposalState::Applied,
        "{:?}",
        blocked.proposal.decision_reason
    );
}

#[test]
fn a_progression_run_on_an_item_without_queue_failure_is_unaffected() {
    let fx = fx();
    let item = create_test_chore(&fx.db, fx.product.clone(), "Plain item").id;
    let run = fx.run(&item, FINGERPRINT, STUCK);
    let outcome = done(&fx, &run, json!({"outcome": "delivered", "summary": "Looked."}), "end");
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
}
