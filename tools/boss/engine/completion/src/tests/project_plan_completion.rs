use super::*;
use boss_work_db_fixtures::WorkDbFixtures;

async fn staged_design_requires_plan(revision: bool, gate_enabled: bool) {
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/826";
    let (_dir, db, product, work_item, execution) = if revision {
        revision_fixture(workspace.path(), pr_url, "before")
    } else {
        fixture(workspace.path())
    };
    let conn = db.connect().unwrap();
    let design: String = if revision {
        conn.query_row("SELECT parent_task_id FROM tasks WHERE id = ?1", [&work_item], |row| {
            row.get(0)
        })
        .unwrap()
    } else {
        work_item.clone()
    };
    drop(conn);
    let project = db
        .fixture_project(boss_protocol::CreateProjectInput {
            product_id: product,
            name: "Design plan completion".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'design', project_id = ?2, pr_url = ?3 WHERE id = ?1",
        rusqlite::params![design, project.id, pr_url],
    )
    .unwrap();
    if !revision {
        conn.execute(
            "UPDATE work_executions SET kind = 'project_design' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    }
    drop(conn);
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(&execution, pr_url);
    let TestHarness {
        handler, cube, probes, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("flags.toml"),
    ));
    flags.set("worker_terminal_protocol", false).unwrap();
    flags.set("worker_proposals", revision).unwrap();
    flags.set("run_done_proposals_seam", revision).unwrap();
    flags.set("design_plan_completion_gate", gate_enabled).unwrap();
    let branch = expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None);
    let handler = handler
        .with_enable_revision_triggered_reviews(true)
        .with_review_batch_enqueuer(Arc::new(PlanReviewEnqueuer))
        .with_feature_flags(flags)
        .with_staged_pr_urls(staged)
        .with_branch_verifier(StubBranchVerifier::ok(&branch));
    if revision && gate_enabled {
        let outcome = handler
            .finalize_pr_transition(
                &execution,
                pr_url.to_owned(),
                WorkerPrCompletionTarget::InReview,
                "test",
            )
            .await;
        assert!(!matches!(outcome, StopOutcome::DbError), "{outcome:?}");
        assert!(db.get_revision_stop_contributed_head(&execution).unwrap().is_none());
        assert_eq!(
            db.connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM pr_review_batches", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    let outcome = handler.on_stop(&execution).await;
    if !gate_enabled {
        assert!(
            db.get_execution(&execution).unwrap().status.is_terminal(),
            "{outcome:?}"
        );
        return;
    }
    assert_eq!(
        db.connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM pr_review_batches", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(!matches!(outcome, StopOutcome::DbError), "{outcome:?}");
    assert!(db.get_execution(&execution).unwrap().status.is_live(), "{outcome:?}");
    assert!(cube.release_calls.lock().await.is_empty());
    assert!(
        probes
            .snapshot()
            .iter()
            .any(|(_, text)| text.contains("propose project-plan")),
        "{:?}",
        probes.snapshot()
    );
    let missing = db
        .record_worker_pr_completion(&execution, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap_err();
    assert!(missing.is::<crate::work::ProjectPlanMissing>(), "{missing:#}");
    assert!(missing.to_string().contains("propose project-plan"));
    let payload = serde_json::json!({
        "design_task_id": design,
        "submitted_execution_id": execution,
        "pr_url": pr_url,
        "plan": {
            "entries": [{"title": "Implement storage", "kind": "project_task", "deliverables": ["Store records"],
                "likely_changed_files": ["src/storage.rs"], "estimated_changed_files": 1, "estimated_changed_lines": 100,
                "effort": "small", "reasoning": "One bounded storage change", "description": "Implement record storage"}],
            "edges": [], "merge_order_hints": [], "confidence": "high", "notes": "One bounded change"
        }
    });
    let proposal = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &work_item,
            kind: boss_protocol::ProposalKind::ProjectPlan,
            payload_json: &payload.to_string(),
            idempotency_key: "accepted-plan",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(proposal.state, boss_protocol::ProposalState::Applied, "{proposal:?}");
    let outcome = handler.on_stop(&execution).await;
    assert!(
        db.get_execution(&execution).unwrap().status.is_terminal(),
        "{outcome:?}"
    );
    if revision {
        assert_eq!(
            db.connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM pr_review_batches", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.get_revision_stop_contributed_head(&execution).unwrap().as_deref(),
            Some("after")
        );
    }
}

#[tokio::test]
async fn staged_design_revision_requires_project_plan() {
    staged_design_requires_plan(true, true).await;
}

#[tokio::test]
async fn staged_primary_design_requires_project_plan_with_seam_off() {
    staged_design_requires_plan(false, true).await;
}

#[test]
fn merged_design_completion_settles_without_project_plan() {
    for target in [WorkerPrCompletionTarget::Done, WorkerPrCompletionTarget::DoneUnmerged] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, task, execution) = fixture(workspace.path());
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [&task])
                .unwrap();
            conn.execute(
                "UPDATE work_executions SET kind = 'project_design' WHERE id = ?1",
                [&execution],
            )
            .unwrap();
        }
        assert!(
            db.record_worker_pr_completion(
                &execution,
                "https://github.com/spinyfin/mono/pull/826",
                None,
                None,
                target,
                None
            )
            .unwrap()
            .is_some()
        );
        assert!(db.get_execution(&execution).unwrap().status.is_terminal());
    }
}

#[tokio::test]
async fn staged_design_revision_can_finish_without_project_plan_when_gate_disabled() {
    staged_design_requires_plan(true, false).await;
}

struct PlanReviewEnqueuer;

#[async_trait::async_trait]
impl crate::ReviewBatchEnqueuer for PlanReviewEnqueuer {
    async fn enqueue(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        let input = crate::review_batch_input_from_metadata(
            db,
            work_item_id,
            pr_url,
            serde_json::json!({"baseRefOid": "before", "headRefOid": "after",
                "files": [{"path": "src/lib.rs"}], "additions": 100, "deletions": 0}),
        )?;
        db.create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
    }
}
