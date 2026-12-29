//! Persisted reviewer-pair setting and non-substitution of the authored row driver.
use boss_protocol::{ReviewDrivers, WorkItemPatch};

use super::*;

fn dispatched_leaf_roles(db: &WorkDb, batch_id: &str) -> Vec<(ReviewBatchMemberRole, String)> {
    db.review_batch_members(batch_id)
        .unwrap()
        .into_iter()
        .filter(|member| member.role.leaf_driver_slug().is_some())
        .map(|member| (member.role, member.requested_driver))
        .collect()
}

#[test]
fn review_drivers_default_to_claude_and_codex_and_reject_invalid_pairs() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-validate")).unwrap();
    assert_eq!(db.get_review_drivers().unwrap(), ReviewDrivers::default());
    assert_eq!(
        db.get_metadata("review_drivers").unwrap(),
        None,
        "default must not write a metadata row"
    );

    let stored = db.set_review_drivers(ReviewDrivers::new("codex", "agy")).unwrap();
    assert_eq!(stored.drivers, ["codex".to_owned(), "agy".to_owned()]);
    assert_eq!(db.get_review_drivers().unwrap(), stored);

    for bad in [
        ReviewDrivers::new("claude", "claude"),
        ReviewDrivers::new("claude", "grok"),
        ReviewDrivers::new("unknown", "claude"),
        ReviewDrivers::new("claude", ""),
    ] {
        let err = db.set_review_drivers(bad).unwrap_err();
        assert!(err.to_string().contains("review_drivers"), "unexpected error: {err:#}");
        assert_eq!(db.get_review_drivers().unwrap(), stored);
    }

    db.set_metadata("review_drivers", "{not json").unwrap();
    assert!(db.get_review_drivers().unwrap_err().to_string().contains("unparseable"));
}

#[test]
fn reviewer_pair_is_independent_of_the_authored_row_driver() {
    let pairs = [
        ReviewDrivers::new("claude", "codex"),
        ReviewDrivers::new("claude", "agy"),
        ReviewDrivers::new("codex", "agy"),
    ];
    let authors = ["claude", "codex", "agy"];
    for pair in &pairs {
        let expected: Vec<(ReviewBatchMemberRole, String)> = pair
            .drivers
            .iter()
            .map(|slug| {
                (
                    ReviewBatchMemberRole::from_leaf_driver_slug(slug).expect(slug),
                    slug.clone(),
                )
            })
            .collect();
        for author in authors {
            let db = crate::test_support::open_with_cached_schema(temp_db_path(&format!(
                "pair-{}-{}",
                pair.drivers[0], author
            )))
            .unwrap();
            db.set_review_drivers(pair.clone()).unwrap();
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, product.id, format!("{author} authored"));
            db.update_work_item(
                &root.id,
                WorkItemPatch {
                    driver: Some(author.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
            let ReviewBatchDispatch::Created { batch, executions } = db
                .create_pre_merge_review_batch(
                    batch_input(root.id, "head-sha", ReviewBatchPhase::PreMerge),
                    "https://github.com/example/repo",
                )
                .unwrap()
            else {
                panic!("expected new batch for {author} + {:?}", pair.drivers)
            };
            assert_eq!(executions.len(), 2);
            let mut members = dispatched_leaf_roles(&db, &batch.id);
            members.sort_by_key(|(role, _)| role.as_str().to_owned());
            let mut expected_sorted = expected.clone();
            expected_sorted.sort_by_key(|(role, _)| role.as_str().to_owned());
            assert_eq!(members, expected_sorted, "author={author} pair={:?}", pair.drivers);
        }
    }
}

#[test]
fn changing_the_reviewer_pair_does_not_rewrite_a_running_batch() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-running-batch")).unwrap();
    let product = create_test_product(&db);
    let first = create_test_chore_manual(&db, product.id.clone(), "first");
    let ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(
            batch_input(first.id, "head-one", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected first batch")
    };
    let original = dispatched_leaf_roles(&db, &batch.id);
    assert_eq!(
        original.iter().map(|(_, driver)| driver.as_str()).collect::<Vec<_>>(),
        vec!["claude", "codex"]
    );

    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    assert_eq!(dispatched_leaf_roles(&db, &batch.id), original);

    let second = create_test_chore_manual(&db, product.id, "second");
    let ReviewBatchDispatch::Created { batch: next, .. } = db
        .create_pre_merge_review_batch(
            batch_input(second.id, "head-two", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected second batch")
    };
    let mut next_members = dispatched_leaf_roles(&db, &next.id);
    next_members.sort_by_key(|(role, _)| role.as_str().to_owned());
    assert_eq!(
        next_members,
        vec![
            (ReviewBatchMemberRole::AgyReviewer, "agy".to_owned()),
            (ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned()),
        ]
    );
}

#[test]
fn agy_leaf_reports_and_supervisor_verdict_follow_the_same_path() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("agy-review-path")).unwrap();
    db.set_review_drivers(ReviewDrivers::new("claude", "agy")).unwrap();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "agy review target");
    db.update_work_item(
        &root.id,
        WorkItemPatch {
            driver: Some("codex".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(
            batch_input(root.id.clone(), "head-sha", ReviewBatchPhase::PreMerge),
            "https://github.com/example/repo",
        )
        .unwrap()
    else {
        panic!("expected new batch")
    };
    let members = db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .any(|member| member.role == ReviewBatchMemberRole::AgyReviewer && member.requested_driver == "agy")
    );
    assert!(members.iter().any(|member| member.resolved_model.contains("gemini")));
    for (index, execution) in executions.iter().enumerate() {
        assert_eq!(
            submit_review_report(&db, &execution.id, &root.id, &batch.id, "head-sha", "report")
                .proposal
                .state,
            ProposalState::Applied
        );
        assert_eq!(
            db.review_batch(&batch.id).unwrap().unwrap().status,
            if index == 0 {
                ReviewBatchStatus::Collecting
            } else {
                ReviewBatchStatus::Supervising
            }
        );
    }
    let supervisor = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|member| member.role == ReviewBatchMemberRole::Supervisor)
        .unwrap();
    let outcome = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: supervisor.execution_id.as_deref().unwrap(),
            work_item_id: &root.id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &verdict_payload(&batch.id, "head-sha"),
            idempotency_key: "agy-verdict",
        })
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Proposed);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
}

#[test]
fn light_single_reviewer_batch_ignores_stored_pair_and_invalid_metadata() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("review-drivers-light-ignores-pair")).unwrap();
    let product = create_test_product(&db);

    // A non-default (codex, agy) pair must not affect a Light single-reviewer batch.
    db.set_review_drivers(ReviewDrivers::new("codex", "agy")).unwrap();
    let first = create_test_chore_manual(&db, product.id.clone(), "light with pair");
    let mut first_input = batch_input(first.id, "head-sha-1", ReviewBatchPhase::PreMerge);
    first_input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(first_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected new Light review batch when a custom pair is configured")
    };
    assert_eq!(executions.len(), 1);
    assert_eq!(
        dispatched_leaf_roles(&db, &batch.id),
        vec![(ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned())]
    );

    // Invalid review_drivers metadata must not block Light dispatch either.
    db.set_metadata("review_drivers", "{not json").unwrap();
    assert!(db.get_review_drivers().is_err());
    let second = create_test_chore_manual(&db, product.id, "light with invalid metadata");
    let mut second_input = batch_input(second.id, "head-sha-2", ReviewBatchPhase::PreMerge);
    second_input.single_reviewer_light = true;
    let ReviewBatchDispatch::Created { batch, executions } = db
        .create_pre_merge_review_batch(second_input, "https://github.com/example/repo")
        .unwrap()
    else {
        panic!("expected new Light review batch even when review_drivers metadata is invalid")
    };
    assert_eq!(executions.len(), 1);
    assert_eq!(
        dispatched_leaf_roles(&db, &batch.id),
        vec![(ReviewBatchMemberRole::ClaudeReviewer, "claude".to_owned())]
    );
}
