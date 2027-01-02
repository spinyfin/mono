use super::*;
use boss_work_db::WorkDbTestCreators;

async fn staged_design_requires_plan(revision: bool) {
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
        .create_project(boss_protocol::CreateProjectInput {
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
    let branch = expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None);
    let handler = handler
        .with_enable_revision_triggered_reviews(true)
        .with_review_batch_enqueuer(Arc::new(PlanReviewEnqueuer))
        .with_feature_flags(flags)
        .with_staged_pr_urls(staged)
        .with_branch_verifier(StubBranchVerifier::ok(&branch));
    if revision {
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
    // Stamp delivered without going through apply_run_done, whose design-plan
    // gate would reject the same completion this helper is asserting on Stop.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET run_done_outcome = 'delivered', run_done_declared_at = '1' WHERE id = ?1",
            rusqlite::params![execution],
        )
        .unwrap();
    let outcome = handler.on_stop(&execution).await;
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
    staged_design_requires_plan(true).await;
}

#[tokio::test]
async fn staged_primary_design_requires_project_plan() {
    staged_design_requires_plan(false).await;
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

/// GitHub reads of one PR whose design document goes from `base` to `head`.
struct StubBreakdownSource {
    head: &'static str,
}

#[async_trait::async_trait]
impl crate::BreakdownSource for StubBreakdownSource {
    async fn revisions(&self, _pr_url: &str) -> anyhow::Result<crate::PrRevisions> {
        Ok(crate::PrRevisions {
            base_sha: "base-sha".into(),
            head_sha: "head-sha".into(),
            files: vec!["docs/design.md".into()],
        })
    }

    async fn file_at(&self, _pr_url: &str, _path: &str, sha: &str) -> anyhow::Result<Option<String>> {
        let body = if sha == "base-sha" {
            "### Implement storage"
        } else {
            self.head
        };
        Ok(Some(format!(
            "# Design\n\n## Proposed implementation task breakdown\n\n{body}\n"
        )))
    }
}

/// A follow-up chore in a project whose design already has a materialized plan,
/// driven through the production PR completion path.
async fn follow_up_breakdown_gate(head_section: &'static str, expect_refusal: bool) {
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/827";
    let (_dir, db, product, work_item, execution) = fixture(workspace.path());
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.clone(),
            name: "Corrected plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = create_test_chore(&db, product, "Design storage").id;
    let plan = serde_json::json!({
        "entries": [{"title": "Implement storage", "kind": "project_task", "deliverables": ["Store records"],
            "likely_changed_files": ["src/storage.rs"], "estimated_changed_files": 1, "estimated_changed_lines": 100,
            "effort": "small", "reasoning": "One bounded storage change", "description": "Implement record storage"}],
        "edges": [], "merge_order_hints": [], "confidence": "high", "notes": "One bounded change"
    });
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'design', project_id = ?2, status = 'done', pr_url = ?3 WHERE id = ?1",
        rusqlite::params![design, project.id, "https://github.com/spinyfin/mono/pull/826"],
    )
    .unwrap();
    conn.execute(
        "UPDATE projects SET design_doc_path = 'docs/design.md' WHERE id = ?1",
        [&project.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
        rusqlite::params![work_item, project.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_plan_proposals (design_task_id, proposal_id, submitted_execution_id, plan_json,
             applied_plan_json, review_status, created_at, updated_at)
         VALUES (?1, 'first-plan', ?2, ?3, ?3, 'approved', '1', '1')",
        rusqlite::params![design, execution, plan.to_string()],
    )
    .unwrap();
    drop(conn);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let branch = expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None);
    let handler = handler
        .with_breakdown_source(Arc::new(StubBreakdownSource { head: head_section }))
        .with_branch_verifier(StubBranchVerifier::ok(&branch));
    let complete = || {
        handler.finalize_pr_transition(
            &execution,
            pr_url.to_owned(),
            WorkerPrCompletionTarget::InReview,
            "test",
        )
    };

    let outcome = complete().await;
    assert!(!matches!(outcome, StopOutcome::DbError), "{outcome:?}");
    if !expect_refusal {
        assert!(
            db.get_execution(&execution).unwrap().status.is_terminal(),
            "{outcome:?}"
        );
        return;
    }
    assert!(db.get_execution(&execution).unwrap().status.is_live(), "{outcome:?}");
    assert!(
        probes
            .snapshot()
            .iter()
            .any(|(_, text)| text.contains("propose project-plan")),
        "{:?}",
        probes.snapshot()
    );

    let payload = serde_json::json!({
        "design_task_id": design,
        "submitted_execution_id": execution,
        "pr_url": pr_url,
        "pr_head_sha": "head-sha",
        "plan": plan,
    });
    let proposal = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &work_item,
            kind: boss_protocol::ProposalKind::ProjectPlan,
            payload_json: &payload.to_string(),
            idempotency_key: "corrected-plan",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(proposal.state, boss_protocol::ProposalState::Applied, "{proposal:?}");
    let outcome = complete().await;
    assert!(
        db.get_execution(&execution).unwrap().status.is_terminal(),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn follow_up_changing_the_breakdown_needs_an_updated_plan() {
    follow_up_breakdown_gate("### Implement storage and an index", true).await;
}

#[tokio::test]
async fn follow_up_leaving_the_breakdown_alone_completes() {
    follow_up_breakdown_gate("### Implement storage", false).await;
}

#[tokio::test]
async fn follow_up_that_does_not_change_the_breakdown_releases_holds_while_the_pr_is_open() {
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/827";
    let design_pr = "https://github.com/spinyfin/mono/pull/826";
    let (_dir, db, product, work_item, execution) = fixture(workspace.path());
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.clone(),
            name: "Corrected plan".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = create_test_chore(&db, product.clone(), "Design storage").id;
    let mapped = create_test_chore_manual(&db, product, "Implement storage");
    let plan = serde_json::json!({
        "entries": [{"id": "storage", "title": "Implement storage", "kind": "project_task", "deliverables": ["Store records"],
            "likely_changed_files": ["src/storage.rs"], "estimated_changed_files": 1, "estimated_changed_lines": 100,
            "effort": "small", "reasoning": "One bounded storage change", "description": "Implement record storage"}],
        "edges": [], "merge_order_hints": [], "confidence": "high", "notes": "One bounded change"
    });
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE projects SET design_doc_path = 'docs/design.md' WHERE id = ?1",
        [&project.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'design', project_id = ?2, status = 'done', pr_url = ?3 WHERE id = ?1",
        rusqlite::params![design, project.id, design_pr],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET project_id = ?2, description = ?3, pr_url = ?4 WHERE id = ?1",
        rusqlite::params![work_item, project.id, format!("Follow-up of {design_pr}"), pr_url],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET project_id = ?2, status = 'todo' WHERE id = ?1",
        rusqlite::params![mapped.id, project.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_plan_proposals (design_task_id, proposal_id, submitted_execution_id, plan_json,
             applied_plan_json, review_status, created_at, updated_at)
         VALUES (?1, 'first-plan', ?2, ?3, ?3, 'approved', '1', '1')",
        rusqlite::params![design, execution, plan.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_plan_entry_tasks
             (design_task_id, entry_key, task_id, last_engine_name, last_engine_description, last_engine_priority)
         VALUES (?1, 'id:storage', ?2, 'Implement storage', 'Implement record storage', 'medium')",
        rusqlite::params![design, mapped.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
        [&execution],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_item_creation_triggers (work_item_id, kind, trigger_json, recorded_at)
         VALUES (?1, 'review_findings', ?2, '1')
         ON CONFLICT(work_item_id) DO UPDATE SET kind = excluded.kind, trigger_json = excluded.trigger_json",
        rusqlite::params![
            work_item,
            serde_json::to_string(&boss_protocol::CreationTrigger::ReviewFindings {
                pr: boss_protocol::TriggerPullRequest {
                    url: Some(design_pr.into()),
                    ..Default::default()
                },
                review_batch_id: None,
                proposal_id: None,
                review_run_id: None,
                post_merge: true,
            })
            .unwrap()
        ],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution).unwrap(),
        boss_work_db::DispatchClaimOutcome::Won
    );
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        [&execution],
    )
    .unwrap();
    let held: i64 = conn
        .query_row("SELECT COUNT(*) FROM project_plan_holds", [], |row| row.get(0))
        .unwrap();
    drop(conn);
    assert!(held > 0, "starting the follow-up holds unstarted mapped tasks");

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let branch = expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None);
    let handler = handler
        .with_breakdown_source(Arc::new(StubBreakdownSource {
            head: "### Implement storage",
        }))
        .with_branch_verifier(StubBranchVerifier::ok(&branch));
    let outcome = handler
        .finalize_pr_transition(
            &execution,
            pr_url.to_owned(),
            WorkerPrCompletionTarget::InReview,
            "test",
        )
        .await;
    assert!(!matches!(outcome, StopOutcome::DbError), "{outcome:?}");
    assert!(
        db.get_execution(&execution).unwrap().status.is_terminal(),
        "{outcome:?}"
    );
    let conn = db.connect().unwrap();
    let held: i64 = conn
        .query_row("SELECT COUNT(*) FROM project_plan_holds", [], |row| row.get(0))
        .unwrap();
    let follow_pr: Option<String> = conn
        .query_row("SELECT pr_url FROM tasks WHERE id = ?1", [&work_item], |row| row.get(0))
        .unwrap();
    drop(conn);
    assert_eq!(held, 0);
    assert_eq!(follow_pr.as_deref(), Some(pr_url));
}
