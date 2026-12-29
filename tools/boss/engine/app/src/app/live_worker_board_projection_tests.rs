use super::*;
use crate::app::tests::test_server_state_with_fakes;
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product, seed_review_guide_series};
use boss_protocol::{FamilyEnrolmentStatus, RequestExecutionInput};
use boss_work_db::ExecutionLaunchRecord;

#[test]
fn requested_experiment_population_refreshes_the_whole_family() {
    let (server, _dir) = test_server_state_with_fakes();
    let db = &server.work_db;
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id.clone(), "root");
    let a = db
        .request_execution(RequestExecutionInput::builder().work_item_id(root.id.clone()).build())
        .unwrap();
    let b = db
        .request_execution(RequestExecutionInput::builder().work_item_id(root.id.clone()).build())
        .unwrap();
    for (id, arms) in [(&a.id, r#"{"a":"control"}"#), (&b.id, r#"{"b":"treatment"}"#)] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET experiment_arms = ?1 WHERE id = ?2",
                rusqlite::params![arms, id],
            )
            .unwrap();
    }
    let projection = LiveWorkerBoardProjection::default();
    projection.attach(db).unwrap();
    for ids in [
        vec![a.id.as_str()],
        vec![a.id.as_str(), b.id.as_str()],
        vec![a.id.as_str()],
    ] {
        let expected = db
            .execution_experiments(&ids, &super::super::executions::experiment_applicable_drivers, true)
            .unwrap();
        let ids = ids.into_iter().map(str::to_owned).collect();
        assert_eq!(*projection.experiments(db, &ids, true).unwrap(), expected);
        // An overlapping snapshot can prune a sibling after this population
        // was cached. A partial miss must still query the complete population.
        projection.state.lock().unwrap().experiments.remove(&b.id);
        assert_eq!(*projection.experiments(db, &ids, true).unwrap(), expected);
    }
}

#[test]
fn failed_identity_and_owner_reads_are_retried_without_a_write() {
    let (server, _dir) = test_server_state_with_fakes();
    let db = &server.work_db;
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id.clone(), "root");
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(root.id.clone()).build())
        .unwrap();
    let (_, comparison) = seed_review_guide_series(db, &root.id);
    let projection = LiveWorkerBoardProjection::default();
    projection.attach(db).unwrap();
    let ids = HashSet::from([execution.id.clone()]);
    let owners = HashSet::from([comparison.clone()]);
    db.connect()
        .unwrap()
        .authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
            if matches!(ctx.action, rusqlite::hooks::AuthAction::Read { .. }) {
                rusqlite::hooks::Authorization::Deny
            } else {
                rusqlite::hooks::Authorization::Allow
            }
        }));
    assert!(projection.execution_identities(db, &ids)[&execution.id].is_none());
    assert_eq!(projection.owners(db, &owners)[&comparison], comparison);
    db.connect()
        .unwrap()
        .authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>);
    assert_eq!(
        projection.execution_identities(db, &ids)[&execution.id]
            .as_ref()
            .unwrap()
            .work_item_id,
        root.id
    );
    assert_eq!(projection.owners(db, &owners)[&comparison], root.id);
}

#[test]
fn launch_ledger_and_task_writes_refresh_experiment_attribution() {
    let (server, _dir) = test_server_state_with_fakes();
    let db = &server.work_db;
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id.clone(), "root");
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(root.id.clone()).build())
        .unwrap();
    let projection = LiveWorkerBoardProjection::default();
    projection.attach(db).unwrap();
    let ids = BTreeSet::from([execution.id.clone()]);
    assert!(
        projection.experiments(db, &ids, true).unwrap()[&execution.id]
            .launch
            .is_none()
    );
    db.connect().unwrap().execute(
        "INSERT INTO worker_launch_evidence(execution_id, driver, model, transport, created_at, prompt_bytes, applications)
         VALUES (?1, 'codex', 'model', 'cli', '1', 0, '{}')", [&execution.id]).unwrap();
    assert!(
        projection.experiments(db, &ids, true).unwrap()[&execution.id]
            .launch
            .is_some()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
    assert!(
        !projection.experiments(db, &ids, true).unwrap()[&execution.id]
            .family
            .as_ref()
            .unwrap()
            .report_eligible
    );
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_family_outcomes(work_item_id, opened_at) VALUES (?1, '1')",
            [&root.id],
        )
        .unwrap();
    assert!(
        projection.experiments(db, &ids, true).unwrap()[&execution.id]
            .family
            .as_ref()
            .unwrap()
            .report_eligible
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&root.id])
        .unwrap();
    assert!(
        !projection.experiments(db, &ids, true).unwrap()[&execution.id]
            .family
            .as_ref()
            .unwrap()
            .report_eligible
    );
}

#[test]
fn comparison_rebinding_refreshes_its_owner() {
    let (server, _dir) = test_server_state_with_fakes();
    let db = &server.work_db;
    let product = create_test_product(db);
    let first = create_test_chore_manual(db, product.id.clone(), "first");
    let second = create_test_chore_manual(db, product.id.clone(), "second");
    let (_, comparison) = seed_review_guide_series(db, &first.id);
    let (series, _) = boss_engine_runtime::test_support::seed_review_guide_series_for_pr(
        db,
        &second.id,
        "https://github.com/acme/widget/pull/10",
        "other-base",
        "head",
    );
    let projection = LiveWorkerBoardProjection::default();
    projection.attach(db).unwrap();
    let ids = HashSet::from([comparison.clone()]);
    assert_eq!(projection.owners(db, &ids)[&comparison], first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_source_comparisons SET series_id = ?1 WHERE id = ?2",
            rusqlite::params![series, comparison],
        )
        .unwrap();
    assert_eq!(projection.owners(db, &ids)[&comparison], second.id);
}

#[test]
fn flipping_kiro_enrolment_refreshes_cached_experiments_without_a_write() {
    let (server, _dir) = test_server_state_with_fakes();
    let db = &server.work_db;
    let product = create_test_product(db);
    let kiro_task = create_test_chore_manual(db, product.id.clone(), "kiro");
    let claude_task = create_test_chore_manual(db, product.id.clone(), "claude");
    let kiro = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(kiro_task.id.clone())
                .build(),
        )
        .unwrap();
    let claude = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(claude_task.id.clone())
                .build(),
        )
        .unwrap();
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&kiro.id)
            .driver("kiro")
            .model("model")
            .experiment_arms(r#"{"exp_a":"treatment"}"#)
            .build(),
    )
    .unwrap();
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&claude.id)
            .driver("claude")
            .model("model")
            .experiment_arms(r#"{"exp_a":"treatment"}"#)
            .build(),
    )
    .unwrap();
    let projection = LiveWorkerBoardProjection::default();
    projection.attach(db).unwrap();
    let ids = BTreeSet::from([kiro.id.clone(), claude.id.clone()]);
    let on = projection.experiments(db, &ids, true).unwrap();
    assert_eq!(
        on[&kiro.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );
    assert_eq!(
        on[&claude.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );

    let off = projection.experiments(db, &ids, false).unwrap();
    assert_eq!(
        off[&kiro.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::NotApplicable
    );
    assert_eq!(
        off[&claude.id].family.as_ref().unwrap().experiments["exp_a"].status,
        FamilyEnrolmentStatus::Enrolled
    );
}
