//! Exercise the real progress-event adapter, including its structured status gate.
use super::*;
use boss_engine_completion::tests::{StubBranchVerifier, StubWorkspaceDiffVerifier};

#[tokio::test]
async fn progress_result_records_only_successful_attributed_ref_updates() {
    const BEFORE: &str = "1111111111111111111111111111111111111111";
    const AFTER: &str = "2222222222222222222222222222222222222222";
    const OUTSIDE: &str = "3333333333333333333333333333333333333333";
    for case in [
        "updated",
        "noop",
        "failed",
        "outside_start",
        "remote",
        "remote_no_sha",
        "disabled",
    ] {
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_fresh_head_oid(Ok(AFTER.into())).await;
        let fx = PrFixture::new_with_overrides(
            ServerStateOverrides::builder()
                .branch_verifier(verifier)
                .workspace_diff_verifier(StubWorkspaceDiffVerifier::dirty())
                .build(),
        );
        let db = &fx.server_state.work_db;
        let product = match db.get_work_item(&fx.task_id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task.product_id,
            other => panic!("{other:?}"),
        };
        let revision = boss_engine_runtime::test_support::create_test_chore(db, product, "Repair");
        db.connect().unwrap().execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'pr_review:verification' WHERE id = ?1",
            rusqlite::params![revision.id, fx.task_id],
        ).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET work_item_id = ?2, kind = 'revision_implementation', status = 'running' WHERE id = ?1",
                rusqlite::params![fx.execution_id, revision.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
                rusqlite::params![fx.task_id, BEFORE],
            )
            .unwrap();
        let intent = db.record_merge_intent(&fx.task_id, &fx.pr_url, Some(BEFORE)).unwrap();
        db.connect().unwrap().execute(
            "UPDATE work_executions SET repo_remote_url = 'https://github.com/example/repo.git', workspace_path = ?2, pr_head_before = ?3 WHERE id = ?1",
            rusqlite::params![fx.execution_id, fx._dir.path().display().to_string(), BEFORE],
        ).unwrap();
        if case.starts_with("remote") {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET host_id = 'remote-worker' WHERE id = ?1",
                    [&fx.execution_id],
                )
                .unwrap();
        }
        if case == "disabled" {
            db.record_verified_execution_ref_update(&fx.execution_id, &fx.pr_url, BEFORE, OUTSIDE)
                .unwrap()
                .unwrap();
            db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
        }
        fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 1);
        fx.server_state
            .feature_flags
            .set("work_item_history_plain_timeline", false)
            .unwrap();
        let output = match case {
            "noop" => format!("{}\nhead {AFTER}\nEverything up-to-date", fx.pr_url),
            "outside_start" => format!("cube ref-update {OUTSIDE} {AFTER}\n{}\nhead {AFTER}", fx.pr_url),
            "remote_no_sha" => fx.pr_url.clone(),
            _ => format!("cube ref-update {BEFORE} {AFTER}\n{}\nhead {AFTER}", fx.pr_url),
        };
        // The shapes a Claude Bash hook really produces: no exit code on
        // success, and the normalizer's failure shape otherwise.
        let tool_response = if case == "failed" {
            json!({"is_error":true,"error":output,"terminal_hook":"PostToolUseFailure"})
        } else {
            json!({"stdout":output,"stderr":"","interrupted":false,"isImage":false,"noOutputExpected":false})
        };
        let event = boss_engine_app_fixtures::hook_event(
            boss_protocol::WorkerEvent::PostToolUse {
                session_id: "sess".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"cube pr update --branch my-feature"}),
                tool_response,
            },
            Some(fx.execution_id.clone()),
            None,
        );
        dispatch_live_worker_state(&fx.server_state, &event).await;
        let push = db.latest_verified_execution_push(&fx.execution_id).unwrap();
        if case == "updated" {
            assert_eq!(push.unwrap().head_after, AFTER);
        } else if case == "disabled" {
            assert_eq!(push.unwrap().head_after, OUTSIDE);
        } else {
            db.record_worker_failure(&fx.execution_id, "command did not establish attribution")
                .unwrap();
            assert!(push.is_none(), "{case}");
            assert!(
                !db.merge_intent_review_fix_head_accounted(&intent, AFTER).unwrap(),
                "{case}"
            );
        }
    }
}
