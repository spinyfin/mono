//! Standing review rejection behavior across review rounds.
use super::*;

fn insert_standing_disposition(db: &WorkDb, work_item_id: &str, owner_answer: Option<&str>) {
    raw(db)
        .execute(
            "INSERT INTO pr_review_finding_dispositions
                 (id, proposal_id, work_item_id, pr_url, review_round, finding_id, severity,
                  reviewer_sources_json, disposition, evidence, triggered_confirmation,
                  owner_answer, created_at, updated_at)
             VALUES ('fdp_standing', 'wp_standing', ?1, ?2, 1, 'C1', 'high', '[]',
                     'rejected_premise', 'src/lib.rs:12 already bounds the index', 0,
                     ?3, '1', '1')",
            rusqlite::params![work_item_id, PR_URL, owner_answer],
        )
        .unwrap();
}

fn stage_reraise_verdict(db: &WorkDb, cycle_root_id: &str, target_sha: &str, detail: &str, key: &str) -> String {
    let supervisor = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let claude = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let (batch, _) = db
        .create_review_batch(
            batch_input(cycle_root_id.to_owned(), target_sha),
            &[
                member(
                    ReviewBatchMemberRole::ClaudeReviewer,
                    Some(claude.id),
                    ReviewBatchMemberStatus::Reported,
                ),
                member(
                    ReviewBatchMemberRole::Supervisor,
                    Some(supervisor.id.clone()),
                    ReviewBatchMemberStatus::Pending,
                ),
            ],
        )
        .unwrap();
    force_batch_supervising(db, &batch.id);
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &supervisor.id,
        work_item_id: cycle_root_id,
        kind: ProposalKind::ReviewVerdict,
        payload_json: &findings_verdict_payload_with_detail(&batch.id, target_sha, detail),
        idempotency_key: key,
    })
    .unwrap()
    .unwrap()
    .proposal
    .id
}

fn mint_first_revision_and_standing(db: &WorkDb, cycle_root_id: &str, owner_answer: Option<&str>) -> String {
    let (_batch, proposal_id) = stage_findings_verdict(db, cycle_root_id, "head-sha");
    let first = apply_verdict(
        db,
        &proposal_id,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha"),
    )
    .unwrap()
    .expect("first round mints a revision");
    insert_standing_disposition(db, &first, owner_answer);
    first
}

#[test]
fn re_raised_rejected_finding_is_held_back_without_new_evidence() {
    for detail in [
        "Out of bounds read.",
        "src/lib.rs:12 now removes the bounds check the worker cited; an empty input panics at line 18",
        "no new evidence; the same issue remains",
        "New evidence: none",
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let cycle_root = create_test_chore_manual(&db, product.id, "review target");
        bind_open_pr(&db, &cycle_root.id);

        let first = mint_first_revision_and_standing(&db, &cycle_root.id, Some("confirmed"));
        let first_revision = read_task(&db, &first);
        assert!(
            first_revision.description.contains("Unchecked index"),
            "{}",
            first_revision.description
        );

        let second_proposal = stage_reraise_verdict(&db, &cycle_root.id, "head-sha-2", detail, "verdict-reraise");
        let second = apply_verdict(
            &db,
            &second_proposal,
            &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-2"),
        )
        .unwrap();
        assert!(
            second.is_none(),
            "a re-raised rejected finding without new evidence must not mint another revision"
        );
        let attentions = db.list_attention_items_for_work_item(&cycle_root.id).unwrap();
        assert!(
            attentions
                .iter()
                .any(|item| item.kind == REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND && item.status == "open"),
            "all-held-back must raise attention: {attentions:?}"
        );
        let body = attentions
            .iter()
            .find(|item| item.kind == REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND)
            .unwrap()
            .body_markdown
            .clone();
        assert!(body.contains("src/lib.rs:12 already bounds the index"), "{body}");
        assert!(body.contains("`C1`"), "{body}");
        let verdicts = db.review_verdicts_for_work_item(&cycle_root.id).unwrap();
        let latest = verdicts.first().unwrap();
        assert_eq!(latest.held_back_finding_ids, vec!["C1"], "{detail}");
        assert_eq!(
            db.review_verdict_for_execution(&latest.execution_id)
                .unwrap()
                .unwrap()
                .held_back_finding_ids,
            vec!["C1"],
        );
    }
}

#[test]
fn overturned_rejection_is_not_held_back() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let cycle_root = create_test_chore_manual(&db, product.id, "review target");
    bind_open_pr(&db, &cycle_root.id);
    mint_first_revision_and_standing(&db, &cycle_root.id, Some("overturned"));

    let second_proposal = stage_reraise_verdict(
        &db,
        &cycle_root.id,
        "head-sha-2",
        "Out of bounds read.",
        "verdict-overturned",
    );
    let second = apply_verdict(
        &db,
        &second_proposal,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-2"),
    )
    .unwrap();
    let revision_id = second.expect("an overturned rejection must mint a revision");
    let description = read_task(&db, &revision_id).description;
    assert!(description.contains("Unchecked index"), "{description}");
}

#[test]
fn re_raise_with_labelled_new_evidence_mints_revision_citing_stored_evidence() {
    for detail in [
        "New evidence:\nThe guard at src/lib.rs:12 was removed; an empty input panics at line 18.",
        "New evidence: No bounds check remains at src/lib.rs:12 after the latest edit; an empty input now panics at line 18",
    ] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let cycle_root = create_test_chore_manual(&db, product.id, "review target");
        bind_open_pr(&db, &cycle_root.id);
        mint_first_revision_and_standing(&db, &cycle_root.id, Some("confirmed"));

        let second_proposal = stage_reraise_verdict(&db, &cycle_root.id, "head-sha-2", detail, "verdict-new-evidence");
        let second = apply_verdict(
            &db,
            &second_proposal,
            &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-2"),
        )
        .unwrap();
        let revision_id = second.expect("labelled new evidence must mint a revision");
        let description = read_task(&db, &revision_id).description;
        assert!(description.contains("## Previously rejected findings"), "{description}");
        assert!(
            description.contains("src/lib.rs:12 already bounds the index"),
            "{description}"
        );
        assert!(description.contains("re-filed with new evidence"), "{description}");
    }
}

#[test]
fn latest_owner_overturn_supersedes_older_confirmed_rejection() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "review target");
    bind_open_pr(&db, &root.id);
    mint_first_revision_and_standing(&db, &root.id, Some("confirmed"));
    let proposal = stage_reraise_verdict(
        &db,
        &root.id,
        "head-sha-2",
        "New evidence: src/lib.rs:12 removed the guard.",
        "verdict-fresh",
    );
    let second = apply_verdict(
        &db,
        &proposal,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-2"),
    )
    .unwrap()
    .expect("new evidence mints second revision");
    raw(&db)
        .execute(
            "INSERT INTO pr_review_finding_dispositions
         (id, proposal_id, work_item_id, pr_url, review_round, finding_id, severity,
          reviewer_sources_json, disposition, evidence, triggered_confirmation,
          owner_answer, created_at, updated_at)
         SELECT 'fdp_newer', 'wp_newer', ?1, pr_url, 2, finding_id, severity,
                reviewer_sources_json, disposition, evidence, 0, 'overturned', '2', '2'
         FROM pr_review_finding_dispositions WHERE id = 'fdp_standing'",
            [&second],
        )
        .unwrap();
    let proposal = stage_reraise_verdict(&db, &root.id, "head-sha-3", "Out of bounds read.", "verdict-repeat");
    assert!(
        apply_verdict(
            &db,
            &proposal,
            &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-3"),
        )
        .unwrap()
        .is_some(),
        "latest overturn must keep the finding in remediation"
    );
}

#[test]
fn unconfirmed_medium_rejection_does_not_silence_high_reraise() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = create_test_chore_manual(&db, product.id, "review target");
    bind_open_pr(&db, &root.id);
    mint_first_revision_and_standing(&db, &root.id, None);
    raw(&db)
        .execute(
            "UPDATE pr_review_finding_dispositions SET severity = 'medium' WHERE id = 'fdp_standing'",
            [],
        )
        .unwrap();
    let proposal = stage_reraise_verdict(&db, &root.id, "head-sha-2", "Out of bounds read.", "verdict-escalated");
    assert!(
        apply_verdict(
            &db,
            &proposal,
            &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha-2"),
        )
        .unwrap()
        .is_some(),
        "an unconfirmed medium rejection cannot silence a high finding"
    );
}
