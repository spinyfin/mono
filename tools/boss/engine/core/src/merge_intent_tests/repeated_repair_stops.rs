use super::*;
use boss_engine_completion::tests::{MergeableInFlightProbe, StubBranchVerifier, StubPrDetector, TestHarness};
use boss_engine_completion::{StopOutcome, pr_url_capture::StagedRevisionPushCache};
use boss_observation_contracts::MergeProbe;
use std::sync::Arc;

struct RepairHeadProbe(String);

#[async_trait::async_trait]
impl MergeProbe for RepairHeadProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<boss_observation_contracts::PrLifecycleProbe> {
        let mut probe = MergeableInFlightProbe.probe(url).await?;
        probe.head_ref_oid = Some(self.0.clone());
        Ok(probe)
    }
}

/// Exercise the real Stop handler against the same DB the merge reconciler
/// reads. Finalization fails twice after the one push event was consumed.
async fn repair_stops(f: &Fixture, revision: &Task, before: &str, pushed: &str, outside: Option<&str>) {
    let workspace = tempfile::tempdir().unwrap();
    let run = f.start_running(revision);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET repo_remote_url = 'git@github.com:example/repo.git',
         pr_url = ?2, workspace_path = ?3 WHERE id = ?1",
            rusqlite::params![run.id, PR, workspace.path().to_str().unwrap()],
        )
        .unwrap();
    boss_engine_completion::test_support::preserve_test_workspace(&f.db, &run.id);
    f.db.set_execution_pr_head_before(&run.id, before).unwrap();
    f.db.pin_execution_pr_head_before(&run.id).unwrap();
    f.db.set_execution_stop_seen(&run.id).unwrap();
    let pushes = Arc::new(StagedRevisionPushCache::new());
    pushes.record_head(&run.id, pushed);
    let verifier = StubBranchVerifier::ok("feature");
    verifier.set_head_oid(Ok(pushed.into())).await;
    verifier.set_fresh_head_oid(Ok(pushed.into())).await;
    *verifier.remote_head_result.lock().await = Ok(pushed.into());
    let handler = TestHarness::new(Arc::new(f.db.clone()), StubPrDetector::ok(None))
        .handler
        .with_staged_revision_pushes(pushes)
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(RepairHeadProbe(pushed.into())))
        .with_feature_flags(boss_engine_completion::test_support::legacy_inference_flags(
            workspace.path(),
        ));
    f.db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_repair_completion BEFORE UPDATE OF status ON work_executions
         WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT, 'test finalization failure'); END;",
        )
        .unwrap();
    for _ in 0..2 {
        assert_eq!(handler.on_stop(&run.id).await, StopOutcome::DbError);
        assert_eq!(
            f.db.get_execution(&run.id).unwrap().pr_head_before.as_deref(),
            Some(before)
        );
        assert!(!f.db.execution_pr_head_baseline_absorbed(&run.id).unwrap());
        assert!(f.standing().is_some());
    }
    f.db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_repair_completion")
        .unwrap();
    if let Some(outside) = outside {
        verifier.set_head_oid(Ok(outside.into())).await;
        verifier.set_fresh_head_oid(Ok(outside.into())).await;
        assert_eq!(handler.on_stop(&run.id).await, StopOutcome::AwaitingInput);
        assert!(f.db.execution_pr_head_baseline_absorbed(&run.id).unwrap());
        assert_eq!(
            f.db.get_revision_stop_contributed_head(&run.id).unwrap().as_deref(),
            Some(pushed)
        );
        // A later completion recording the live head must not turn this
        // outside movement into the repair's contribution.
        f.finish_pushing(&run, revision, outside);
    } else {
        assert!(matches!(handler.on_stop(&run.id).await, StopOutcome::PrDetected { .. }));
        f.deliver(revision);
    }
}

#[tokio::test]
async fn repeated_stops_keep_one_or_two_chained_repairs_authorized_through_merge() {
    for chained in [false, true] {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let conflict = conflict_attempt(&f, APPROVED, "base");
        let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{conflict}"));
        f.db.set_conflict_resolution_revision_task_id(&conflict, &revision.id)
            .unwrap();
        repair_stops(&f, &revision, APPROVED, RESOLVED, None).await;
        f.db.mark_conflict_resolution_succeeded(&conflict, Some(RESOLVED))
            .unwrap();
        let head = if chained {
            let ci = ci_attempt(&f, RESOLVED);
            let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{ci}"));
            f.db.set_ci_remediation_revision_task_id(&ci, &revision.id).unwrap();
            repair_stops(&f, &revision, RESOLVED, FIXED, None).await;
            f.db.mark_ci_remediation_succeeded(&ci, Some(FIXED)).unwrap();
            FIXED
        } else {
            RESOLVED
        };
        assert!(
            f.db.merge_bounce_has_automatic_chain(&f.standing().unwrap(), head)
                .unwrap()
        );
        f.probe(head, "success");
        settle(&f.db, &f.candidate, &f.github, &EquivalentReview).await.unwrap();
        assert_eq!(f.github.merges(), [head]);
        assert!(f.standing().is_some());
    }
}

#[tokio::test]
async fn an_outside_push_during_repair_still_ends_the_request() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let ci = ci_attempt(&f, APPROVED);
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{ci}"));
    f.db.set_ci_remediation_revision_task_id(&ci, &revision.id).unwrap();
    repair_stops(&f, &revision, APPROVED, FIXED, Some(RESOLVED)).await;
    f.db.mark_ci_remediation_succeeded(&ci, Some(FIXED)).unwrap();
    assert!(
        !f.db
            .merge_bounce_has_automatic_chain(&f.standing().unwrap(), RESOLVED)
            .unwrap()
    );
    f.probe(RESOLVED, "success");
    settle(&f.db, &f.candidate, &f.github, &EquivalentReview).await.unwrap();
    assert!(f.github.merges().is_empty());
    assert!(f.standing().is_none());
    assert_eq!(
        f.on_card().unwrap().reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
}
