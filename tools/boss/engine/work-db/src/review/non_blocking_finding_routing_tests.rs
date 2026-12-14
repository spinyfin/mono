use super::*;
use crate::board_caches::BoardCaches;
use crate::test_support::create_test_chore_manual;
use boss_metrics::population_timing::{PopulationTrace, segment};
use boss_pr_review::{
    ConsolidatedFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingSeverity, SupervisorVerdict,
};
use boss_protocol::{
    CreateProductInput, DependencyDirection, ListDependenciesInput, ProposalKind, ReviewBatchPhase,
    ReviewFindingDisposition, ReviewFindingOutcome, ReviewOutcomesProposalPayload,
};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn temp_db_path(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("boss-nb-routing-{label}-{}", next_id("dir")));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.db")
}

fn make_revision_product(db: &WorkDb, label: &str) -> String {
    db.create_product(
        CreateProductInput::builder()
            .name(format!("Product {label}"))
            .repo_remote_url("https://github.com/spinyfin/mono.git")
            .build(),
    )
    .unwrap()
    .id
}

fn sample_finding(id: Option<&str>, severity: ReviewFindingSeverity, title: &str) -> ConsolidatedFinding {
    ConsolidatedFinding::builder()
        .maybe_id(id)
        .severity(severity)
        .category(ReviewFindingCategory::Correctness)
        .confidence(ReviewFindingConfidence::High)
        .file("tools/boss/engine/work-db/src/lib.rs")
        .location("L42")
        .title(title)
        .detail(format!("Detailed explanation for {title}."))
        .sources(vec!["claude-1".into()])
        .build()
}

fn seed_non_blocking_verdict(
    db: &WorkDb,
    product_id: &str,
    pr_number: u32,
    head_sha: &str,
    findings: Vec<ConsolidatedFinding>,
    gate_outcome: &'static str,
    revision_warranted: bool,
) -> (Task, String) {
    let root = create_test_chore_manual(db, product_id.to_owned(), format!("Owner PR #{pr_number}"));
    let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET status = 'in_review',
                 pr_url = ?2,
                 pr_head_sha = ?3,
                 ci_required_state = 'success',
                 pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root.id, pr_url, head_sha],
        )
        .unwrap();

    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();

    let verdict_obj = SupervisorVerdict::builder()
        .batch_id(format!("rb_{pr_number}"))
        .pr_url(&pr_url)
        .target_sha(head_sha)
        .phase(ReviewBatchPhase::PreMerge)
        .summary("Non-blocking findings summary")
        .revision_warranted(revision_warranted)
        .findings(findings.clone())
        .contradictions(vec![])
        .build();
    let payload = ReviewVerdictProposalPayload {
        batch_id: format!("rb_{pr_number}"),
        verdict: serde_json::to_value(&verdict_obj).unwrap(),
    };
    let proposal_id = next_id("prp");
    let now = now_string();
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, idempotency_key, payload_json, state, created_at, decided_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'applied', ?7, ?7)",
        params![
            proposal_id,
            exec.id,
            root.id,
            ProposalKind::ReviewVerdict.as_str(),
            format!("key-{proposal_id}"),
            serde_json::to_string(&payload).unwrap(),
            now,
        ],
    )
    .unwrap();

    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &exec.id,
        &root.id,
        &ReviewVerdictInput {
            head_sha: Some(head_sha.to_owned()),
            findings_count: findings.len() as i64,
            revision_warranted,
            gate_outcome,
        },
    )
    .unwrap();
    let verdict_id: String = conn
        .query_row(
            "SELECT id FROM pr_review_verdicts WHERE execution_id = ?1 ORDER BY rowid DESC LIMIT 1",
            params![exec.id],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE pr_review_verdicts SET proposal_id = ?2 WHERE id = ?1",
        params![verdict_id, proposal_id],
    )
    .unwrap();

    let updated_root = query_task(&conn, &root.id).unwrap().unwrap();
    (updated_root, verdict_id)
}

fn route_input(
    work_item_id: &str,
    verdict_id: &str,
    head_sha: Option<&str>,
    finding_ids: Option<Vec<&str>>,
    action: NonBlockingFindingRouteAction,
) -> RouteNonBlockingFindingsInput {
    RouteNonBlockingFindingsInput::builder()
        .work_item_id(work_item_id)
        .verdict_id(verdict_id)
        .maybe_head_sha(head_sha)
        .maybe_finding_ids(finding_ids.map(|v| v.into_iter().map(str::to_owned).collect()))
        .action(action)
        .actor("human")
        .build()
}

#[test]
fn fix_in_pr_dedups_identical_reordered_and_overlapping_selections_and_sequences_revisions() {
    let db = WorkDb::open(temp_db_path("nb-fix-dedup")).unwrap();
    let product_id = make_revision_product(&db, "nb-fix-dedup");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        101,
        "head_101",
        vec![
            sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Tighten log message"),
            sample_finding(Some("f2"), ReviewFindingSeverity::Medium, "Avoid extra clone"),
            sample_finding(Some("f3"), ReviewFindingSeverity::Low, "Clarify doc comment"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let open = FakePrStateChecker::always(PrOpenState::Open);

    // 1. Route subset [f1, f2] into a revision.
    let first = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_101"),
                Some(vec!["f1", "f2"]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    assert_eq!(first.routed_finding_ids, vec!["f1", "f2"]);
    assert!(first.already_routed_finding_ids.is_empty());
    assert_eq!(first.destinations.len(), 1);
    assert!(first.destinations[0].created);
    assert_eq!(first.destinations[0].kind, TaskKind::Revision);
    assert_eq!(first.summary.routed_count, 2);
    assert_eq!(first.summary.remaining_count, 1);

    let rev1_id = first.created_work_item_id.clone().unwrap();
    let rev1 = query_task(&db.connect().unwrap(), &rev1_id).unwrap().unwrap();
    assert_eq!(rev1.parent_task_id.as_deref(), Some(root.id.as_str()));
    assert!(rev1.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX));
    assert!(rev1.description.contains("Tighten log message"));
    assert!(rev1.description.contains("Avoid extra clone"));
    assert!(!rev1.description.contains("Clarify doc comment"));
    assert!(rev1.description.contains(boss_pr_review::REVISION_HARD_RULE_HEADING));

    // 2. Identical and reordered retry returns existing destination without creating a duplicate.
    let reordered = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_101"),
                Some(vec!["f2", "f1"]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    assert!(reordered.routed_finding_ids.is_empty());
    assert_eq!(reordered.already_routed_finding_ids, vec!["f2", "f1"]);
    assert!(reordered.created_work_item_id.is_none());
    assert_eq!(reordered.destinations.len(), 1);
    assert!(!reordered.destinations[0].created);
    assert_eq!(reordered.destinations[0].work_item_id, rev1_id);

    // 3. Overlapping selection [f2, f3] reuses rev1 for f2 and creates a sequenced rev2 for ONLY f3.
    let overlap = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_101"),
                Some(vec!["f2", "f3"]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    assert_eq!(overlap.routed_finding_ids, vec!["f3"]);
    assert_eq!(overlap.already_routed_finding_ids, vec!["f2"]);
    let rev2_id = overlap.created_work_item_id.clone().unwrap();
    assert_ne!(rev2_id, rev1_id);
    assert_eq!(overlap.destinations.len(), 2);
    assert_eq!(overlap.summary.routed_count, 3);
    assert_eq!(overlap.summary.remaining_count, 0);

    // rev2 is gated on rev1 by normal revision sequencing.
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: rev2_id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(
        deps.prerequisites
            .iter()
            .map(|e| e.prerequisite_id.as_str())
            .collect::<Vec<_>>(),
        vec![rev1_id.as_str()]
    );
    let rev2 = query_task(&db.connect().unwrap(), &rev2_id).unwrap().unwrap();
    assert_eq!(rev2.status, TaskStatus::Blocked);
    assert!(rev2.description.contains("Clarify doc comment"));
    assert!(!rev2.description.contains("Avoid extra clone"));
}

#[test]
fn cross_action_conflict_rejects_without_partial_writes_and_omitted_selection_routes_remaining() {
    let db = WorkDb::open(temp_db_path("nb-cross-action")).unwrap();
    let product_id = make_revision_product(&db, "nb-cross-action");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        102,
        "head_102",
        vec![
            sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Finding one"),
            sample_finding(Some("f2"), ReviewFindingSeverity::Low, "Finding two"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let open = FakePrStateChecker::always(PrOpenState::Open);

    // Route f1 to FixInPr.
    db.route_non_blocking_review_findings(
        route_input(
            &root.id,
            &verdict_id,
            None,
            Some(vec!["f1"]),
            NonBlockingFindingRouteAction::FixInPr,
        ),
        &open,
    )
    .unwrap()
    .unwrap();

    // Explicit cross-action selection [f1, f2] -> FollowUpAfterMerge is rejected with ZERO partial writes.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                None,
                Some(vec!["f1", "f2"]),
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(err.reason, NonBlockingReviewRoutingRejectionReason::ConflictingRoute);
    // f2 must still be unassigned!
    let view = db
        .get_non_blocking_review_findings(&root.id, Some(&verdict_id))
        .unwrap()
        .unwrap();
    assert_eq!(view.routed_count, 1);
    assert_eq!(view.remaining_count, 1);

    // Omitted selection (`None`) for FollowUpAfterMerge routes ONLY the remaining unassigned f2.
    let remaining = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                None,
                None,
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    assert_eq!(remaining.routed_finding_ids, vec!["f2"]);
    assert!(remaining.already_routed_finding_ids.is_empty());
    assert_eq!(remaining.summary.routed_count, 2);
    assert_eq!(remaining.summary.remaining_count, 0);
    assert_eq!(remaining.summary.destinations.len(), 2);
}

#[test]
fn follow_up_after_merge_sets_provenance_and_gates_dispatch_until_root_done() {
    let db = WorkDb::open(temp_db_path("nb-followup-gating")).unwrap();
    let product_id = make_revision_product(&db, "nb-followup-gating");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        103,
        "head_103",
        vec![sample_finding(
            Some("f1"),
            ReviewFindingSeverity::Low,
            "Extract helper later",
        )],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let open = FakePrStateChecker::always(PrOpenState::Open);

    let outcome = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_103"),
                None,
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    let followup_id = outcome.created_work_item_id.unwrap();
    let followup = query_task(&db.connect().unwrap(), &followup_id).unwrap().unwrap();
    assert_eq!(followup.kind, TaskKind::Followup);
    assert_eq!(followup.origin_pr_number, Some(103));
    assert_eq!(followup.origin_task_short_id, root.short_id);
    assert!(followup.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX));
    assert!(followup.description.contains(REVIEW_FINDINGS_FOLLOWUP_CLOSE_SENTENCE));
    assert!(!followup.description.contains(REVIEW_FINDINGS_REVISION_CLOSE_SENTENCE));
    assert!(followup.autostart);

    // Gated on chain root before merge: blocked + WaitingDependency execution (undispatchable).
    assert_eq!(followup.status, TaskStatus::Blocked);
    let deps = db
        .list_dependencies(ListDependenciesInput {
            work_item: followup_id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(
        deps.prerequisites
            .iter()
            .map(|e| e.prerequisite_id.as_str())
            .collect::<Vec<_>>(),
        vec![root.id.as_str()]
    );
    let exec_before = db.latest_execution_for_work_item(&followup_id).unwrap().unwrap();
    assert_eq!(exec_before.status, ExecutionStatus::WaitingDependency);

    // Once the PR owner completes (merges), the follow-up becomes dispatchable (todo + Ready).
    db.update_work_item(
        &root.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let followup_after = query_task(&db.connect().unwrap(), &followup_id).unwrap().unwrap();
    assert_eq!(followup_after.status, TaskStatus::Todo);
    let exec_after = db.latest_execution_for_work_item(&followup_id).unwrap().unwrap();
    assert_eq!(exec_after.status, ExecutionStatus::Ready);
}

#[test]
fn closed_and_merged_pr_refuse_fix_in_pr_with_rollback_and_no_orphan_revision() {
    let db = WorkDb::open(temp_db_path("nb-closed-merged")).unwrap();
    let product_id = make_revision_product(&db, "nb-closed-merged");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        104,
        "head_104",
        vec![sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Small cleanup")],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );

    for state in [PrOpenState::ClosedUnmerged, PrOpenState::Merged] {
        let checker = FakePrStateChecker::always(state);
        let err = db
            .route_non_blocking_review_findings(
                route_input(
                    &root.id,
                    &verdict_id,
                    Some("head_104"),
                    None,
                    NonBlockingFindingRouteAction::FixInPr,
                ),
                &checker,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(err.reason, NonBlockingReviewRoutingRejectionReason::PrNotOpen);
    }

    // Zero orphan revisions and zero route rows were persisted.
    let conn = db.connect().unwrap();
    let rev_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
            params![root.id],
            |r| r.get(0),
        )
        .unwrap();
    let route_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pr_review_finding_routes WHERE verdict_id = ?1",
            params![verdict_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev_count, 0);
    assert_eq!(route_count, 0);
}

#[test]
fn validates_invalid_stale_foreign_non_blocking_and_legacy_verdicts() {
    let db = WorkDb::open(temp_db_path("nb-validation")).unwrap();
    let product_id = make_revision_product(&db, "nb-validation");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        105,
        "head_105",
        vec![sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Note")],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let (other_root, other_verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        106,
        "head_106",
        vec![sample_finding(Some("f9"), ReviewFindingSeverity::Low, "Other note")],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let (blocking_root, blocking_verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        107,
        "head_107",
        vec![sample_finding(Some("fb"), ReviewFindingSeverity::High, "Blocking bug")],
        REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        true,
    );
    let open = FakePrStateChecker::always(PrOpenState::Open);

    // Empty explicit selection.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_105"),
                Some(vec![]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(err.reason, NonBlockingReviewRoutingRejectionReason::EmptySelection);

    // Unknown finding ID.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_105"),
                Some(vec!["does-not-exist"]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.reason,
        NonBlockingReviewRoutingRejectionReason::InvalidFindingSelection
    );

    // Stale expected head SHA.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("wrong_sha"),
                None,
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(err.reason, NonBlockingReviewRoutingRejectionReason::StaleHead);

    // Foreign verdict from another PR family.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &other_verdict_id,
                Some("head_106"),
                None,
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(err.reason, NonBlockingReviewRoutingRejectionReason::ForeignVerdict);
    let _ = other_root;

    // Blocking verdict is rejected as not non-blocking.
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &blocking_root.id,
                &blocking_verdict_id,
                Some("head_107"),
                None,
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.reason,
        NonBlockingReviewRoutingRejectionReason::NotNonBlockingReview
    );

    // Legacy verdict with `id: None` on findings gets deterministic `legacy-1` / `legacy-2` identity.
    let (legacy_root, legacy_verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        108,
        "head_108",
        vec![
            sample_finding(None, ReviewFindingSeverity::Low, "Legacy finding A"),
            sample_finding(None, ReviewFindingSeverity::Low, "Legacy finding B"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let view = db
        .get_non_blocking_review_findings(&legacy_root.id, Some(&legacy_verdict_id))
        .unwrap()
        .unwrap();
    assert_eq!(view.findings.len(), 2);
    assert_eq!(view.findings[0].id, "legacy-1");
    assert!(view.findings[0].legacy_identity);
    assert_eq!(view.findings[1].id, "legacy-2");

    let routed = db
        .route_non_blocking_review_findings(
            route_input(
                &legacy_root.id,
                &legacy_verdict_id,
                Some("head_108"),
                Some(vec!["legacy-1"]),
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    assert_eq!(routed.routed_finding_ids, vec!["legacy-1"]);
    assert_eq!(routed.summary.remaining_count, 1);

    // Pre-proposal legacy verdict (no proposal_id) returns LegacyVerdictUnsupported.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_verdicts SET proposal_id = NULL WHERE id = ?1",
            params![verdict_id],
        )
        .unwrap();
    let err = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_105"),
                None,
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.reason,
        NonBlockingReviewRoutingRejectionReason::LegacyVerdictUnsupported
    );
}

#[test]
fn concurrent_retries_create_only_one_destination_work_item() {
    let db = Arc::new(WorkDb::open(temp_db_path("nb-concurrent")).unwrap());
    let product_id = make_revision_product(&db, "nb-concurrent");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        109,
        "head_109",
        vec![
            sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Concurrent finding 1"),
            sample_finding(Some("f2"), ReviewFindingSeverity::Low, "Concurrent finding 2"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let db = Arc::clone(&db);
        let root_id = root.id.clone();
        let vid = verdict_id.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let checker = FakePrStateChecker::always(PrOpenState::Open);
            barrier.wait();
            db.route_non_blocking_review_findings(
                route_input(
                    &root_id,
                    &vid,
                    Some("head_109"),
                    Some(vec!["f1", "f2"]),
                    NonBlockingFindingRouteAction::FixInPr,
                ),
                &checker,
            )
            .unwrap()
            .unwrap()
        }));
    }

    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let created_count = outcomes.iter().filter(|o| o.created_work_item_id.is_some()).count();
    assert_eq!(
        created_count, 1,
        "exactly one concurrent caller must create the revision"
    );
    let dest_ids: HashSet<_> = outcomes
        .iter()
        .flat_map(|o| o.destinations.iter().map(|d| d.work_item_id.clone()))
        .collect();
    assert_eq!(dest_ids.len(), 1, "every caller must converge on the same destination");
}

#[test]
fn subset_remediation_accounting_tracks_only_selected_findings_per_destination() {
    let db = WorkDb::open(temp_db_path("nb-outcomes")).unwrap();
    let product_id = make_revision_product(&db, "nb-outcomes");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        110,
        "head_110",
        vec![
            sample_finding(Some("f1"), ReviewFindingSeverity::Low, "Fix in PR finding"),
            sample_finding(Some("f2"), ReviewFindingSeverity::Low, "Follow-up finding"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let open = FakePrStateChecker::always(PrOpenState::Open);

    let rev_out = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_110"),
                Some(vec!["f1"]),
                NonBlockingFindingRouteAction::FixInPr,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    let rev_id = rev_out.created_work_item_id.unwrap();
    let rev_exec = db.latest_execution_for_work_item(&rev_id).unwrap().unwrap();

    let fu_out = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_110"),
                Some(vec!["f2"]),
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    let fu_id = fu_out.created_work_item_id.unwrap();
    let fu_exec = db.latest_execution_for_work_item(&fu_id).unwrap().unwrap();

    // Each destination requires ONLY its own selected subset, never the whole verdict.
    assert_eq!(db.assigned_review_finding_ids(&rev_exec.id).unwrap(), vec!["f1"]);
    assert_eq!(db.assigned_review_finding_ids(&fu_exec.id).unwrap(), vec!["f2"]);

    // Submitting outcomes for only f1 on rev_exec satisfies require_complete on rev_exec.
    assert!(crate::review_outcomes::require_complete(&db.connect().unwrap(), &rev_exec.id).is_err());
    let rev_payload = serde_json::to_string(&ReviewOutcomesProposalPayload {
        outcomes: vec![ReviewFindingOutcome {
            finding_id: "f1".into(),
            outcome: ReviewFindingDisposition::Fixed,
            commit_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            reason: None,
        }],
    })
    .unwrap();
    let res = db
        .submit_review_outcomes(
            SubmitWorkerProposalInput {
                execution_id: &rev_exec.id,
                work_item_id: &rev_id,
                kind: ProposalKind::ReviewOutcomes,
                idempotency_key: "rev-outcomes-1",
                payload_json: &rev_payload,
            },
            &|_, _| Ok(true),
        )
        .unwrap();
    assert!(res.is_ok(), "subset outcomes should be accepted: {res:?}");
    assert!(crate::review_outcomes::require_complete(&db.connect().unwrap(), &rev_exec.id).is_ok());

    // Follow-up still requires its own outcome for f2 (not satisfied by rev_exec).
    assert!(crate::review_outcomes::require_complete(&db.connect().unwrap(), &fu_exec.id).is_err());
}

#[test]
fn badge_and_board_review_cache_refresh_on_routing_destination_updates_and_reload() {
    let path = temp_db_path("nb-badge-cache");
    let db = WorkDb::open(path.clone()).unwrap();
    let product_id = make_revision_product(&db, "nb-badge-cache");
    let (root, verdict_id) = seed_non_blocking_verdict(
        &db,
        &product_id,
        111,
        "head_111",
        vec![
            sample_finding(Some("f1"), ReviewFindingSeverity::Low, "First non-blocking"),
            sample_finding(Some("f2"), ReviewFindingSeverity::Low, "Second non-blocking"),
        ],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let (untouched, _) = seed_non_blocking_verdict(
        &db,
        &product_id,
        112,
        "head_112",
        vec![sample_finding(Some("u1"), ReviewFindingSeverity::Low, "Untouched")],
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        false,
    );
    let caches = BoardCaches::default();
    let assert_cached_eq_uncached = |db: &WorkDb, caches: &BoardCaches| -> (Task, u64) {
        let misses_before = caches.reviews.stats().misses;
        let mut trace = PopulationTrace::new(product_id.clone(), "nb-cache", None, Instant::now());
        let cached = db.get_work_tree_cached(&product_id, &mut trace, caches).unwrap();
        let uncached = db.get_work_tree(&product_id).unwrap();
        assert_eq!(
            serde_json::to_value((&cached.tasks, &cached.chores)).unwrap(),
            serde_json::to_value((&uncached.tasks, &uncached.chores)).unwrap(),
        );
        let _ = trace.segment_counts(segment::DB_AI_REVIEW_STATE);
        let card = cached
            .tasks
            .into_iter()
            .chain(cached.chores)
            .find(|t| t.id == root.id)
            .unwrap();
        (card, caches.reviews.stats().misses - misses_before)
    };

    // Initial cold build: unrouted non-blocking findings preserve exact badge copy and non-blocking state.
    let (card0, misses0) = assert_cached_eq_uncached(&db, &caches);
    assert_eq!(misses0, 2);
    assert_eq!(
        card0.ai_review_state.as_deref(),
        Some(AI_REVIEW_STATE_REVIEWED_ALL_CLEAR)
    );
    let badge0 = card0.ai_review_badge.as_ref().unwrap();
    assert_eq!(badge0.label, "AI review: 2 non-blocking findings");
    let summary0 = badge0.non_blocking_routing.as_ref().unwrap();
    assert_eq!(summary0.total_count, 2);
    assert_eq!(summary0.routed_count, 0);
    assert_eq!(summary0.remaining_count, 2);

    // Warm pass hits cache for both families.
    let (_, misses_warm) = assert_cached_eq_uncached(&db, &caches);
    assert_eq!(misses_warm, 0);

    // Route f1 to FollowUpAfterMerge -> invalidates ONLY root's family, not untouched!
    let open = FakePrStateChecker::always(PrOpenState::Open);
    let fu = db
        .route_non_blocking_review_findings(
            route_input(
                &root.id,
                &verdict_id,
                Some("head_111"),
                Some(vec!["f1"]),
                NonBlockingFindingRouteAction::FollowUpAfterMerge,
            ),
            &open,
        )
        .unwrap()
        .unwrap();
    let fu_id = fu.created_work_item_id.unwrap();

    let (card1, misses1) = assert_cached_eq_uncached(&db, &caches);
    assert_eq!(misses1, 1, "only the routed family should invalidate");
    let badge1 = card1.ai_review_badge.as_ref().unwrap();
    assert_eq!(badge1.label, "AI review: 1 remaining (1 routed)");
    assert!(badge1.tooltip.contains("Queued follow-up:"));
    let summary1 = badge1.non_blocking_routing.as_ref().unwrap();
    assert_eq!(summary1.routed_count, 1);
    assert_eq!(summary1.remaining_count, 1);
    assert_eq!(summary1.destinations[0].status, TaskStatus::Blocked);

    // Updating the follow-up's status invalidates root's cache via FAMILY_KEY_SQL!
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", params![fu_id])
        .unwrap();
    let (card2, misses2) = assert_cached_eq_uncached(&db, &caches);
    assert_eq!(
        misses2, 1,
        "follow-up status change must invalidate origin family cache"
    );
    assert_eq!(
        card2
            .ai_review_badge
            .as_ref()
            .unwrap()
            .non_blocking_routing
            .as_ref()
            .unwrap()
            .destinations[0]
            .status,
        TaskStatus::Active
    );

    // Route f2 to FixInPr -> mixed destinations, all routed, still not a merge gate.
    db.route_non_blocking_review_findings(
        route_input(
            &root.id,
            &verdict_id,
            Some("head_111"),
            Some(vec!["f2"]),
            NonBlockingFindingRouteAction::FixInPr,
        ),
        &open,
    )
    .unwrap()
    .unwrap();
    let (card3, _) = assert_cached_eq_uncached(&db, &caches);
    let badge3 = card3.ai_review_badge.as_ref().unwrap();
    assert_eq!(badge3.label, "AI review: 2 findings routed");
    assert!(badge3.tooltip.contains("Queued follow-up:"));
    assert!(badge3.tooltip.contains("Revision:"));
    let summary3 = badge3.non_blocking_routing.as_ref().unwrap();
    assert_eq!(summary3.routed_count, 2);
    assert_eq!(summary3.remaining_count, 0);
    assert_eq!(summary3.destinations.len(), 2);

    // Survives reload/restart: reopen DB from disk and verify projection matches.
    drop(db);
    let reopened = WorkDb::open(path).unwrap();
    let tree = reopened.get_work_tree(&product_id).unwrap();
    let reloaded = tree
        .tasks
        .into_iter()
        .chain(tree.chores)
        .find(|t| t.id == root.id)
        .unwrap();
    assert_eq!(reloaded.ai_review_badge, card3.ai_review_badge);
    let _ = untouched;
}
