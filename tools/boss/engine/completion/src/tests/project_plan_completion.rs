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
        "UPDATE tasks SET kind = 'design', project_id = ?2, status = 'done' WHERE id = ?1",
        rusqlite::params![design, project.id],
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

/// Seeds a design whose current run has filed one design question. With
/// `revision`, that run is a revision of the design rather than the design
/// itself. Returns the design's id, then the running task's and execution's.
fn seed_design_with_question(
    workspace: &Path,
    pr_url: &str,
    revision: bool,
) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    let (dir, db, product, task_id, execution_id) = if revision {
        revision_fixture(workspace, pr_url, "before")
    } else {
        fixture(workspace)
    };
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product,
            name: "Design question collection".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let conn = db.connect().unwrap();
    let design_id: String = if revision {
        conn.query_row("SELECT parent_task_id FROM tasks WHERE id = ?1", [&task_id], |row| {
            row.get(0)
        })
        .unwrap()
    } else {
        task_id.clone()
    };
    conn.execute(
        "UPDATE tasks SET kind = 'design', project_id = ?2, pr_url = ?3 WHERE id = ?1",
        rusqlite::params![design_id, project.id, pr_url],
    )
    .unwrap();
    if revision {
        conn.execute(
            "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
            rusqlite::params![task_id, project.id],
        )
        .unwrap();
    } else {
        conn.execute(
            "UPDATE work_executions SET kind = 'project_design' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
    }
    drop(conn);
    let payload = serde_json::json!({
        "question_type": "yes_no",
        "prompt": "Gate behind a flag?",
        "heading": "rollout",
        "recommendation": "Yes."
    })
    .to_string();
    let res = db
        .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::DesignQuestion,
            payload_json: &payload,
            idempotency_key: "dq-1",
        })
        .unwrap()
        .unwrap();
    assert_eq!(res.proposal.state, boss_protocol::ProposalState::Applied);
    if !pr_url.is_empty() {
        let plan_payload = serde_json::json!({
            "design_task_id": design_id,
            "submitted_execution_id": execution_id,
            "pr_url": pr_url,
            "plan": {
                "entries": [{
                    "title": "Implement storage",
                    "kind": "project_task",
                    "deliverables": ["Store records"],
                    "likely_changed_files": ["src/storage.rs"],
                    "estimated_changed_files": 1,
                    "estimated_changed_lines": 100,
                    "effort": "small",
                    "reasoning": "One bounded storage change",
                    "description": "Implement record storage"
                }],
                "edges": [],
                "merge_order_hints": [],
                "confidence": "high",
                "notes": "One bounded change"
            }
        });
        let plan_res = db
            .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &task_id,
                kind: boss_protocol::ProposalKind::ProjectPlan,
                payload_json: &plan_payload.to_string(),
                idempotency_key: "plan-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(plan_res.proposal.state, boss_protocol::ProposalState::Applied);
    }
    (dir, db, project.id, design_id, task_id, execution_id)
}

fn collection_complete_at(db: &WorkDb, project_id: &str, design_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT collection_complete_at FROM attention_groups
             WHERE kind = 'question' AND source_kind = 'design_doc'
               AND association_project_id = ?1 AND source_task_id = ?2
             ORDER BY generation DESC LIMIT 1",
            rusqlite::params![project_id, design_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn finalize_pr_transition_closes_design_question_collection_only_for_open_pr() {
    for revision in [false, true] {
        let pr_url = "https://github.com/spinyfin/mono/pull/6045";
        let merged_ws = tempdir().unwrap();
        let (_merged_dir, merged_db, merged_project, merged_design, _, merged_exec) =
            seed_design_with_question(merged_ws.path(), pr_url, revision);
        let TestHarness {
            handler: merged_handler,
            ..
        } = TestHarness::new(merged_db.clone(), StubPrDetector::ok(None));
        let _ = merged_handler
            .finalize_pr_transition(&merged_exec, pr_url.to_owned(), WorkerPrCompletionTarget::Done, "test")
            .await;
        assert!(
            collection_complete_at(&merged_db, &merged_project, &merged_design).is_none(),
            "merged PR must not close design-question collection (revision: {revision})"
        );

        let open_ws = tempdir().unwrap();
        let (_open_dir, open_db, open_project, open_design, _, open_exec) =
            seed_design_with_question(open_ws.path(), pr_url, revision);
        let TestHarness {
            handler: open_handler, ..
        } = TestHarness::new(open_db.clone(), StubPrDetector::ok(None));
        let branch = expected_branch_name(&open_exec, &BranchNaming::BossExecPrefix, None);
        let open_handler = open_handler.with_branch_verifier(StubBranchVerifier::ok(&branch));
        let _ = open_handler
            .finalize_pr_transition(
                &open_exec,
                pr_url.to_owned(),
                WorkerPrCompletionTarget::InReview,
                "test",
            )
            .await;
        assert!(
            collection_complete_at(&open_db, &open_project, &open_design).is_some(),
            "open design PR must close design-question collection (revision: {revision})"
        );
    }
}

#[tokio::test]
async fn run_done_closes_design_question_collection_only_with_open_design_pr() {
    for revision in [false, true] {
        let pr_url = "https://github.com/spinyfin/mono/pull/6046";
        // A revision always has its parent's PR, so this case is design-only.
        if !revision {
            let no_pr_ws = tempdir().unwrap();
            let (_no_pr_dir, no_pr_db, no_pr_project, no_pr_design, _, no_pr_exec) =
                seed_design_with_question(no_pr_ws.path(), "", revision);
            let no_pr_flags = crate::feature_flags::FeatureFlagsStore::new(no_pr_ws.path().join("flags.toml"));
            let no_pr_collabs = CompletionCollaborators::noop();
            let TestHarness {
                publisher: no_pr_pub, ..
            } = TestHarness::new(no_pr_db.clone(), StubPrDetector::ok(None));
            let no_pr_exec_row = no_pr_db.get_execution(&no_pr_exec).unwrap();
            crate::run_done_declaration::run_declared_delivery_doc_link_detection(
                &no_pr_db,
                &no_pr_collabs,
                no_pr_pub.as_ref(),
                &no_pr_flags,
                no_pr_ws.path(),
                &no_pr_exec_row,
                "",
            )
            .await;
            assert!(
                collection_complete_at(&no_pr_db, &no_pr_project, &no_pr_design).is_none(),
                "empty PR url must not close design-question collection (revision: {revision})"
            );
        }

        let open_ws = tempdir().unwrap();
        let (_open_dir, open_db, open_project, open_design, _, open_exec) =
            seed_design_with_question(open_ws.path(), pr_url, revision);
        let open_flags = crate::feature_flags::FeatureFlagsStore::new(open_ws.path().join("flags.toml"));
        let open_collabs = CompletionCollaborators::noop();
        let TestHarness {
            publisher: open_pub, ..
        } = TestHarness::new(open_db.clone(), StubPrDetector::ok(None));
        let open_exec_row = open_db.get_execution(&open_exec).unwrap();
        crate::run_done_declaration::run_declared_delivery_doc_link_detection(
            &open_db,
            &open_collabs,
            open_pub.as_ref(),
            &open_flags,
            open_ws.path(),
            &open_exec_row,
            pr_url,
        )
        .await;
        assert!(
            collection_complete_at(&open_db, &open_project, &open_design).is_some(),
            "open design PR must close design-question collection via run_done (revision: {revision})"
        );
    }
}
