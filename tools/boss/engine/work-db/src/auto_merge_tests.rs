use super::*;
use crate::test_support::{create_test_chore_manual, create_test_product_named, open_db};
use crate::{
    CreateRevisionInput, FakePrStateChecker, GithubMergeIntentInsertInput, MERGE_INTENT_ORIGIN_AUTOMATIC,
    MERGE_INTENT_ORIGIN_HUMAN, MERGE_INTENT_ORIGIN_UNKNOWN, PrOpenState, TrunkMergeIntentInsertInput, WorkDb,
    WorkItemPatch,
};
use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, MERGE_INTENT_ACTIVE, MergeIntent};

const PR: &str = "https://github.com/example/repo/pull/42";
const OTHER_PR: &str = "https://github.com/example/repo/pull/43";
const OTHER_REPO_PR: &str = "https://github.com/example/other/pull/1";
const HEAD: &str = "head-1";
const POLICY: &str = "policy-digest-v1";

struct Fixture {
    dir: tempfile::TempDir,
    db: WorkDb,
    product: String,
    task: String,
}

fn fixture() -> Fixture {
    let (dir, db) = open_db();
    let product = create_test_product_named(&db, "Auto merge storage");
    let task = create_test_chore_manual(&db, product.id.clone(), "Qualify");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![task.id, HEAD],
        )
        .unwrap();
    Fixture {
        dir,
        db,
        product: product.id,
        task: task.id,
    }
}

impl Fixture {
    fn generation(&self) -> i64 {
        self.db.pr_head_observation_generation(&self.task).unwrap()
    }

    fn propose(&self) -> AutoMergeDecision {
        self.record(AUTO_MERGE_VERDICT_PROPOSE, HEAD, self.generation())
    }

    fn record(&self, verdict: &str, head: &str, generation: i64) -> AutoMergeDecision {
        self.db
            .record_auto_merge_decision(
                RecordAutoMergeDecisionInput::builder()
                    .work_item_id(&self.task)
                    .pr_url(PR)
                    .head_sha(head)
                    .policy_version("1")
                    .policy_digest(POLICY)
                    .policy_bytes("{}")
                    .criterion_results_json("[]")
                    .verdict(verdict)
                    .reason("small documentation change")
                    .mode(AUTO_MERGE_MODE_ENFORCE)
                    .evidence_generation(generation)
                    .build(),
            )
            .unwrap()
    }

    fn snapshot(&self) -> (AcceptAutoMergeInput, AutoMergeControlSnapshot) {
        let controls = self.db.auto_merge_controls_for_pr(PR).unwrap();
        let decision = self.db.current_auto_merge(PR).unwrap().unwrap();
        (
            AcceptAutoMergeInput::builder()
                .decision_id(&decision.decision_id)
                .expected_head_sha(&decision.head_sha)
                .expected_policy_digest(&decision.policy_digest)
                .expected_evidence_generation(decision.evidence_generation)
                .expected_veto_generation(controls.veto_generation)
                .expected_hold_generation(controls.hold_generation)
                .expected_control_epoch(controls.control_epoch)
                .build(),
            controls,
        )
    }

    fn accept(&self) -> AutoMergeAccept {
        let (input, _) = self.snapshot();
        self.db.accept_auto_merge_decision(input).unwrap().unwrap()
    }

    fn origin(&self, intent_id: &str) -> String {
        self.db.merge_intent_origin(intent_id).unwrap().unwrap()
    }

    fn insert_revision(&self, created_via: &str) -> String {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.task)
                    .description(format!("Follow-up from {created_via}"))
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap()
            .id
    }

    fn intent(&self, id: &str) -> MergeIntent {
        crate::merge_intent::query_intent_by_id(&self.db.connect().unwrap(), id)
            .unwrap()
            .unwrap()
    }

    fn active_intent(&self) -> Option<MergeIntent> {
        self.db.active_merge_intent(&self.task, PR).unwrap()
    }
}

fn table_exists(db: &WorkDb, name: &str) -> bool {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn bootstrap_installs_indexed_tables_origin_and_zero_epoch() {
    let f = fixture();
    for table in [
        "auto_merge_decisions",
        "auto_merge_decision_lifecycle",
        "auto_merge_current",
        "auto_merge_controls",
        "auto_merge_control_epoch",
    ] {
        assert!(table_exists(&f.db, table), "{table}");
    }
    let conn = f.db.connect().unwrap();
    let origin_columns: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('merge_intents') WHERE name IN ('origin', 'decision_id')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(origin_columns, 2);
    let epoch: i64 = conn
        .query_row(
            "SELECT epoch FROM auto_merge_control_epoch WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, 0);
    let indexed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
             AND name IN (
                'auto_merge_decisions_dedup',
                'auto_merge_current_active',
                'auto_merge_controls_active_scope',
                'merge_intents_automatic_active_idx',
                'merge_intents_by_decision'
             )",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 5);
    drop(f.dir);
}

#[test]
fn upgrade_backfills_unknown_origin_and_keeps_legacy_repair_continuation() {
    let f = fixture();
    let path = f.db.path().to_path_buf();
    {
        let conn = f.db.connect().unwrap();
        crate::auto_merge_migration::drop_for_upgrade_test(&conn);
        conn.execute(
            "INSERT INTO merge_intents (id, work_item_id, pr_url, status, approved_head_sha, created_at)
             VALUES ('mi_legacy', ?1, ?2, 'active', ?3, '1')",
            rusqlite::params![f.task, PR, HEAD],
        )
        .unwrap();
    }
    drop(f.db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let origin: String = db
        .connect()
        .unwrap()
        .query_row("SELECT origin FROM merge_intents WHERE id = 'mi_legacy'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(origin, MERGE_INTENT_ORIGIN_UNKNOWN);
    db.create_revision(
        CreateRevisionInput::builder()
            .parent_task_id(&f.task)
            .description("CI repair")
            .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"))
            .build(),
        &FakePrStateChecker::always(PrOpenState::Open),
    )
    .unwrap();
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM merge_intents WHERE id = 'mi_legacy'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, MERGE_INTENT_ACTIVE);
    drop(f.dir);
}

#[test]
fn human_requests_keep_ci_and_conflict_repairs() {
    let f = fixture();
    let intent = f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
    assert_eq!(f.origin(&intent.id), MERGE_INTENT_ORIGIN_HUMAN);
    f.insert_revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
    f.insert_revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt-2"));
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().is_active());
}

#[test]
fn review_fix_hold_preserves_only_human_pre_merge_requests() {
    for automatic in [false, true] {
        for source in ["pr_review:findings", "pr_review:scope", "pr_review:post_merge:findings"] {
            let f = fixture();
            if automatic {
                f.propose();
                f.accept();
            } else {
                f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
            }
            f.db.create_review_finding_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&f.task)
                    .description("Review fix")
                    .created_via(source)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
                true,
            )
            .unwrap();
            assert_eq!(
                f.active_intent().is_some(),
                !automatic && source == "pr_review:findings",
                "automatic={automatic}, source={source}"
            );
        }
    }
}

#[test]
fn delta_review_holds_keep_only_human_findings_revisions() {
    for automatic in [false, true] {
        for reason in [
            boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
            boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
        ] {
            for source in ["pr_review:findings", "pr_review:scope", "pr_review:post_merge:findings"] {
                let f = fixture();
                if automatic {
                    f.propose();
                    f.accept();
                } else {
                    f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
                }
                f.db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE merge_intents SET reason = ?1 WHERE work_item_id = ?2 AND status = 'active'",
                        rusqlite::params![reason, f.task],
                    )
                    .unwrap();
                f.db.create_review_finding_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(&f.task)
                        .description("Review fix")
                        .created_via(source)
                        .build(),
                    &FakePrStateChecker::always(PrOpenState::Open),
                    true,
                )
                .unwrap();
                assert_eq!(
                    f.active_intent().is_some(),
                    !automatic && source == "pr_review:findings",
                    "automatic={automatic}, reason={reason}, source={source}"
                );
            }
        }
    }
}

#[test]
fn automatic_requests_end_on_any_revision_and_any_head_move() {
    let f = fixture();
    let decision = f.propose();
    let accepted = f.accept();
    assert_eq!(f.origin(&accepted.intent.id), MERGE_INTENT_ORIGIN_AUTOMATIC);
    f.insert_revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
    assert!(f.active_intent().is_none());
    let ended = f.intent(&accepted.intent.id);
    assert_eq!(ended.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
    assert_eq!(
        ended.detail.as_deref(),
        Some(crate::auto_merge_migration::REVISION_DETAIL)
    );
    assert_eq!(ended.decided_head_sha, None);
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );
    let last_event = f.db.auto_merge_lifecycle(&decision.id).unwrap().pop().unwrap();
    assert_eq!(
        last_event.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
    assert_eq!(
        last_event.detail.as_deref(),
        Some(crate::auto_merge_migration::REVISION_DETAIL)
    );

    let f = fixture();
    let decision = f.propose();
    let accepted = f.accept();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&f.task])
        .unwrap();
    assert!(f.active_intent().is_none());
    let ended = f.intent(&accepted.intent.id);
    assert_eq!(ended.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(
        ended.detail.as_deref(),
        Some(crate::auto_merge_migration::HEAD_MOVE_DETAIL)
    );
    assert_eq!(ended.decided_head_sha.as_deref(), Some("head-2"));
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );
    let last_event = f.db.auto_merge_lifecycle(&decision.id).unwrap().pop().unwrap();
    assert_eq!(
        last_event.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(
        last_event.detail.as_deref(),
        Some(crate::auto_merge_migration::HEAD_MOVE_DETAIL)
    );
}

#[test]
fn leaving_review_invalidates_the_current_automatic_decision() {
    let f = fixture();
    f.propose();
    f.accept();
    f.db.update_work_item(
        &f.task,
        WorkItemPatch {
            status: Some("todo".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );
}

#[test]
fn accept_is_compare_and_swap_against_head_and_generations() {
    let f = fixture();
    f.propose();
    let (mut input, _) = f.snapshot();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&f.task])
        .unwrap();
    let err = f.db.accept_auto_merge_decision(input.clone()).unwrap().unwrap_err();
    assert_eq!(
        err,
        AutoMergeAcceptError::AlreadyInvalid {
            status: AUTO_MERGE_STATUS_INVALIDATED.into()
        }
    );
    assert!(f.active_intent().is_none());

    let f = fixture();
    f.propose();
    (input, _) = f.snapshot();
    input.expected_evidence_generation += 1;
    assert_eq!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale {
            field: "evidence_generation"
        }
    );
}

#[test]
fn veto_survives_rebind_and_a_new_head_and_human_supersede_does_not_clear_it() {
    let f = fixture();
    f.propose();
    f.accept();
    f.db.set_auto_merge_pr_veto(PR, "owner", Some("require a human merge"))
        .unwrap();
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_VETOED
    );
    f.db.update_work_item(
        &f.task,
        WorkItemPatch {
            pr_url: Some(OTHER_PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let other = create_test_chore_manual(&f.db, f.product.clone(), "Rebound");
    f.db.update_work_item(
        &other.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-rebound' WHERE id = ?1",
            [&other.id],
        )
        .unwrap();
    let snapshot = f.db.auto_merge_controls_for_pr(PR).unwrap();
    assert!(snapshot.veto.as_ref().unwrap().active);
    f.db.record_merge_intent(&other.id, PR, Some("head-rebound")).unwrap();
    let after_human = f.db.auto_merge_controls_for_pr(PR).unwrap();
    assert!(after_human.veto.as_ref().unwrap().active);
    assert_eq!(after_human.veto_generation, snapshot.veto_generation);
}

#[test]
fn duplicate_decision_identity_is_idempotent() {
    let f = fixture();
    let first = f.propose();
    let second = f.record(AUTO_MERGE_VERDICT_DECLINE, HEAD, first.evidence_generation);
    assert_eq!(first.id, second.id);
    assert_eq!(second.verdict, AUTO_MERGE_VERDICT_PROPOSE);
}

#[test]
fn failed_accept_rolls_back_the_standing_request() {
    let f = fixture();
    f.propose();
    let (mut input, _) = f.snapshot();
    input.expected_control_epoch += 1;
    assert!(matches!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale { field: "control_epoch" }
    ));
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_PROPOSED
    );
    assert_eq!(
        f.db.connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM merge_intents", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn two_connections_serialize_accept_against_a_veto() {
    let f = fixture();
    f.propose();
    let (input, _) = f.snapshot();
    let path = f.db.path().to_path_buf();
    let writer = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let competitor = crate::test_support::open_with_cached_schema(path).unwrap();
    let outcome = std::thread::scope(|scope| {
        let accept = scope.spawn(|| writer.accept_auto_merge_decision(input.clone()).unwrap());
        scope.spawn(|| {
            competitor.set_auto_merge_pr_veto(PR, "owner", Some("stop")).unwrap();
        });
        accept.join().unwrap()
    });
    let count: i64 =
        f.db.connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM merge_intents", [], |row| row.get(0))
            .unwrap();
    match outcome {
        Ok(accepted) => {
            assert_eq!(count, 1);
            assert!(
                !crate::merge_intent::query_intent_by_id(&f.db.connect().unwrap(), &accepted.intent.id)
                    .unwrap()
                    .unwrap()
                    .is_active()
            );
        }
        Err(
            AutoMergeAcceptError::Stale {
                field: "control_epoch" | "veto_generation",
            }
            | AutoMergeAcceptError::Vetoed { .. },
        ) => assert_eq!(count, 0),
        Err(AutoMergeAcceptError::AlreadyInvalid { status }) if status == AUTO_MERGE_STATUS_VETOED => {
            assert_eq!(count, 0)
        }
        other => panic!("unexpected acceptance outcome: {other:?}"),
    }
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_VETOED
    );
    let snapshot = f.db.auto_merge_controls_for_pr(PR).unwrap();
    assert!(snapshot.veto.as_ref().is_some_and(|row| row.active));
    assert!(f.active_intent().is_none());
}

#[test]
fn github_head_advance_and_dequeue_end_automatic_requests_only() {
    let f = fixture();
    let human = f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE github_merge_intents SET created_at = '100'", [])
        .unwrap();
    f.db.retire_github_merge_intent_on_dequeue(&f.task, PR, HEAD, 200)
        .unwrap();
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().is_active());
    assert_eq!(f.origin(&human.id), MERGE_INTENT_ORIGIN_HUMAN);

    let f = fixture();
    f.propose();
    f.accept();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.retire_github_merge_intent(&f.task, PR, "head_advanced").unwrap();
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );

    let f = fixture();
    f.propose();
    f.accept();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE github_merge_intents SET created_at = '100'", [])
        .unwrap();
    f.db.retire_github_merge_intent_on_dequeue(&f.task, PR, HEAD, 200)
        .unwrap();
    assert!(f.active_intent().is_none());
}

#[test]
fn trunk_cancel_ends_automatic_requests_only() {
    let f = fixture();
    let human = f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
    let trunk =
        f.db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .repo("example/repo")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.retire_trunk_merge_intent(&trunk.id, "cancelled").unwrap();
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().is_active());
    assert_eq!(f.origin(&human.id), MERGE_INTENT_ORIGIN_HUMAN);

    let f = fixture();
    f.propose();
    f.accept();
    let trunk =
        f.db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .repo("example/repo")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.retire_trunk_merge_intent(&trunk.id, "cancelled").unwrap();
    assert!(f.active_intent().is_none());
}

#[test]
fn control_epoch_increments_on_active_change_and_repo_hold_blocks_accept() {
    let f = fixture();
    let before = f.db.auto_merge_controls_for_pr(PR).unwrap().control_epoch;
    f.db.set_auto_merge_repo_hold(PR, "owner", Some("incident")).unwrap();
    let held = f.db.auto_merge_controls_for_pr(PR).unwrap();
    assert_eq!(held.control_epoch, before + 1);
    assert!(held.hold.as_ref().unwrap().active);
    f.db.set_auto_merge_repo_hold(PR, "owner", Some("incident")).unwrap();
    assert_eq!(
        f.db.auto_merge_controls_for_pr(PR).unwrap().control_epoch,
        held.control_epoch
    );

    f.propose();
    let (input, _) = f.snapshot();
    assert!(matches!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::RepositoryHold { .. }
    ));

    let other_repo = create_test_chore_manual(&f.db, f.product.clone(), "Other repo");
    f.db.update_work_item(
        &other_repo.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(OTHER_REPO_PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let other_hold = f.db.auto_merge_controls_for_pr(OTHER_REPO_PR).unwrap();
    assert!(other_hold.hold.is_none() || !other_hold.hold.unwrap().active);
}

#[test]
fn human_intent_blocks_automatic_accept_and_audit_records_origin() {
    let f = fixture();
    let human = f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
    f.propose();
    let (input, _) = f.snapshot();
    assert_eq!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::HumanIntentStands {
            intent_id: human.id.clone()
        }
    );

    let mut events = Vec::new();
    f.db.emit_merge_intent_audit(|event| {
        events.push(event.clone());
        Ok(())
    })
    .unwrap();
    let accepted = events.iter().find(|event| event["event"] == "accepted").unwrap();
    assert_eq!(accepted["origin"], MERGE_INTENT_ORIGIN_HUMAN);
    assert!(accepted["decision_id"].is_null());

    let f = fixture();
    f.propose();
    let accepted = f.accept();
    let mut events = Vec::new();
    f.db.emit_merge_intent_audit(|event| {
        events.push(event.clone());
        Ok(())
    })
    .unwrap();
    let recorded = events.iter().find(|event| event["event"] == "accepted").unwrap();
    let decision_id = f.db.current_auto_merge(PR).unwrap().unwrap().decision_id;
    assert_eq!(recorded["origin"], MERGE_INTENT_ORIGIN_AUTOMATIC);
    assert_eq!(recorded["decision_id"].as_str(), Some(decision_id.as_str()));
    assert_eq!(recorded["intent_id"].as_str(), Some(accepted.intent.id.as_str()));
}

#[test]
fn accept_does_not_submit_to_github_or_trunk() {
    let f = fixture();
    f.propose();
    f.accept();
    let conn = f.db.connect().unwrap();
    let github: i64 = conn
        .query_row("SELECT COUNT(*) FROM github_merge_intents", [], |row| row.get(0))
        .unwrap();
    let trunk: i64 = conn
        .query_row("SELECT COUNT(*) FROM trunk_merge_intents", [], |row| row.get(0))
        .unwrap();
    assert_eq!(github, 0);
    assert_eq!(trunk, 0);
}

#[test]
fn decline_is_not_proposable_and_unknown_decision_is_rejected() {
    let f = fixture();
    f.record(AUTO_MERGE_VERDICT_DECLINE, HEAD, f.generation());
    let (input, _) = f.snapshot();
    assert!(matches!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::NotProposable { .. }
    ));
    assert_eq!(
        f.db.accept_auto_merge_decision(
            AcceptAutoMergeInput::builder()
                .decision_id("amd_missing")
                .expected_head_sha(HEAD)
                .expected_policy_digest(POLICY)
                .expected_evidence_generation(0)
                .expected_veto_generation(0)
                .expected_hold_generation(0)
                .expected_control_epoch(0)
                .build()
        )
        .unwrap()
        .unwrap_err(),
        AutoMergeAcceptError::UnknownDecision
    );
}

#[test]
fn queue_scan_lists_only_automatic_origin_members() {
    let f = fixture();
    f.propose();
    f.accept();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET merge_queue_state = 'queued' WHERE id = ?1", [&f.task])
        .unwrap();
    let automatic = f.db.list_automatic_origin_merge_queue_work_item_ids().unwrap();
    assert!(automatic.contains(&f.task));

    let human_task = create_test_chore_manual(&f.db, f.product.clone(), "Human queue");
    f.db.update_work_item(
        &human_task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(OTHER_PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    f.db.record_merge_intent(&human_task.id, OTHER_PR, Some(HEAD)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET merge_queue_state = 'queued' WHERE id = ?1",
            [&human_task.id],
        )
        .unwrap();
    let automatic = f.db.list_automatic_origin_merge_queue_work_item_ids().unwrap();
    assert!(automatic.contains(&f.task));
    assert!(!automatic.contains(&human_task.id));
}

#[test]
fn proposed_decisions_end_at_shared_task_and_revision_seams() {
    for update in [
        "status = 'todo'",
        "status = 'done'",
        "status = 'archived'",
        "pr_url = 'https://github.com/example/repo/pull/43'",
        "parked_at = '1'",
        "deleted_at = '1'",
        "review_required_state = 'changes_requested'",
        "pr_head_sha = 'head-2'",
    ] {
        let f = fixture();
        let decision = f.propose();
        let (input, _) = f.snapshot();
        f.db.connect()
            .unwrap()
            .execute(&format!("UPDATE tasks SET {update} WHERE id = ?1"), [&f.task])
            .unwrap();
        assert!(
            matches!(
                f.db.accept_auto_merge_decision(input).unwrap(),
                Err(AutoMergeAcceptError::AlreadyInvalid { .. })
            ),
            "{update}"
        );
        assert!(f.db.list_current_auto_merge().unwrap().is_empty());
        assert_eq!(
            f.db.auto_merge_lifecycle(&decision.id)
                .unwrap()
                .iter()
                .filter(|e| e.event == "invalidated")
                .count(),
            1
        );
        assert!(f.active_intent().is_none());
    }
    let f = fixture();
    let decision = f.propose();
    let (input, _) = f.snapshot();
    f.insert_revision("human");
    assert!(matches!(
        f.db.accept_auto_merge_decision(input).unwrap(),
        Err(AutoMergeAcceptError::AlreadyInvalid { .. })
    ));
    assert!(f.db.list_current_auto_merge().unwrap().is_empty());
    assert_eq!(
        f.db.auto_merge_lifecycle(&decision.id).unwrap().last().unwrap().event,
        "invalidated"
    );
}

#[test]
fn accept_checks_live_state_even_when_assessment_is_recorded_after_the_change() {
    for update in [
        "status = 'todo'",
        "parked_at = '1'",
        "deleted_at = '1'",
        "review_required_state = 'changes_requested'",
        "pr_url = 'https://github.com/example/repo/pull/43'",
    ] {
        let f = fixture();
        f.db.connect()
            .unwrap()
            .execute(&format!("UPDATE tasks SET {update} WHERE id = ?1"), [&f.task])
            .unwrap();
        f.propose();
        assert!(
            matches!(
                f.db.accept_auto_merge_decision(f.snapshot().0).unwrap(),
                Err(AutoMergeAcceptError::Stale { field: "task_state" })
            ),
            "{update}"
        );
        assert!(f.active_intent().is_none());
    }
    let f = fixture();
    f.insert_revision("human");
    f.propose();
    assert!(matches!(
        f.db.accept_auto_merge_decision(f.snapshot().0).unwrap(),
        Err(AutoMergeAcceptError::Stale { field: "task_state" })
    ));
}

#[test]
fn observe_proposals_cannot_write_an_intent_or_accept_event() {
    let f = fixture();
    let decision =
        f.db.record_auto_merge_decision(
            RecordAutoMergeDecisionInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .head_sha(HEAD)
                .policy_version("1")
                .policy_digest(POLICY)
                .policy_bytes("{}")
                .criterion_results_json("[]")
                .verdict(AUTO_MERGE_VERDICT_PROPOSE)
                .mode(AUTO_MERGE_MODE_OBSERVE)
                .evidence_generation(f.generation())
                .build(),
        )
        .unwrap();
    assert!(matches!(
        f.db.accept_auto_merge_decision(f.snapshot().0).unwrap(),
        Err(AutoMergeAcceptError::NotProposable { .. })
    ));
    assert!(f.active_intent().is_none());
    assert!(
        !f.db
            .auto_merge_lifecycle(&decision.id)
            .unwrap()
            .iter()
            .any(|e| e.event == "accepted")
    );
}

#[test]
fn reused_acceptance_still_compares_policy_and_live_evidence() {
    let f = fixture();
    f.propose();
    f.accept();
    let (mut input, _) = f.snapshot();
    input.expected_policy_digest = "different-policy".into();
    assert_eq!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale { field: "policy_digest" }
    );
    let (input, _) = f.snapshot();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'passed' WHERE id = ?1", [&f.task])
        .unwrap();
    assert_eq!(
        f.db.accept_auto_merge_decision(input).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale {
            field: "evidence_generation"
        }
    );
}

#[test]
fn storage_failures_are_errors_and_roll_back_acceptance() {
    let f = fixture();
    f.propose();
    f.db.connect().unwrap().execute_batch("CREATE TRIGGER fail_accept BEFORE INSERT ON auto_merge_decision_lifecycle WHEN NEW.event = 'accepted' BEGIN SELECT RAISE(ABORT, 'injected lifecycle failure'); END;").unwrap();
    let error = f.db.accept_auto_merge_decision(f.snapshot().0).unwrap_err();
    assert!(error.to_string().contains("injected lifecycle failure"));
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_PROPOSED
    );
    let (input, _) = f.snapshot();
    f.db.connect()
        .unwrap()
        .execute_batch("DROP TABLE auto_merge_control_epoch;")
        .unwrap();
    assert!(f.db.accept_auto_merge_decision(input).is_err());
}

#[test]
fn clearing_absent_controls_is_a_no_op_for_all_snapshots() {
    let f = fixture();
    f.propose();
    let (input, before) = f.snapshot();
    assert!(f.db.clear_auto_merge_pr_veto(PR, "owner").unwrap().is_none());
    assert!(f.db.clear_auto_merge_repo_hold(PR, "owner").unwrap().is_none());
    assert_eq!(f.db.auto_merge_controls_for_pr(PR).unwrap(), before);
    assert!(f.db.accept_auto_merge_decision(input).unwrap().is_ok());
}

#[test]
fn queue_audit_prefers_replacement_human_intent_on_timestamp_tie() {
    let f = fixture();
    f.propose();
    f.accept();
    f.db.record_merge_intent(&f.task, PR, Some(HEAD)).unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE merge_intents SET created_at = '100'", [])
        .unwrap();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    let mut events = Vec::new();
    f.db.emit_merge_intent_audit(|event| {
        events.push(event.clone());
        Ok(())
    })
    .unwrap();
    let queued = events.iter().find(|e| e["event"] == "enqueued").unwrap();
    assert_eq!(queued["origin"], "human");
    assert!(queued["decision_id"].is_null());
}

#[test]
fn writers_invalidate_proposals_and_prevent_new_acceptance_until_finished() {
    let f = fixture();
    f.propose();
    let (input, _) = f.snapshot();
    f.db.connect().unwrap().execute("INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at) VALUES ('writer', ?1, 'chore_implementation', 'running', 'repo', '1')", [&f.task]).unwrap();
    assert!(matches!(
        f.db.accept_auto_merge_decision(input).unwrap(),
        Err(AutoMergeAcceptError::AlreadyInvalid { .. })
    ));
    assert!(f.db.list_current_auto_merge().unwrap().is_empty());
    // Use a fresh evidence generation to record another assessment during the writer.
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'passed' WHERE id = ?1", [&f.task])
        .unwrap();
    f.propose();
    assert_eq!(
        f.db.accept_auto_merge_decision(f.snapshot().0).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale { field: "task_state" }
    );
    assert!(f.active_intent().is_none());
}

#[test]
fn completed_in_review_and_deleted_revisions_do_not_block_acceptance() {
    // (a) A completed ordinary revision rests in `in_review` until the root PR closes.
    let f = fixture();
    let rev_id = f.insert_revision("human");
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', created_at = '1', finished_at = '1'
         WHERE work_item_id = ?1",
        [&rev_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', created_at = '1', updated_at = '1' WHERE id = ?1",
        [&rev_id],
    )
    .unwrap();
    drop(conn);
    f.propose();
    let accepted = f.accept();
    assert!(accepted.intent.is_active());

    // (b) A deleted pre-run revision keeps its `todo` status with `deleted_at` set.
    let f = fixture();
    let rev_id = f.insert_revision("human");
    f.db.delete_work_item(&rev_id).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_at = '1', updated_at = '1' WHERE id = ?1",
            [&rev_id],
        )
        .unwrap();
    f.propose();
    let accepted = f.accept();
    assert!(accepted.intent.is_active());

    // An `in_review` revision that still has an unfinished writer execution is still rejected.
    let f = fixture();
    let rev_id = f.insert_revision("human");
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', created_at = '1', finished_at = '1'
         WHERE work_item_id = ?1",
        [&rev_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', created_at = '1', updated_at = '1' WHERE id = ?1",
        [&rev_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
         VALUES ('rev-writer', ?1, 'ci_remediation', 'running', 'repo', '1')",
        [&rev_id],
    )
    .unwrap();
    drop(conn);
    f.propose();
    assert_eq!(
        f.db.accept_auto_merge_decision(f.snapshot().0).unwrap().unwrap_err(),
        AutoMergeAcceptError::Stale { field: "task_state" }
    );
}

#[test]
fn accepted_automatic_intents_preserve_cause_specific_audit_reasons() {
    for (update, expected_status, expected_reason, expected_detail, expected_head) in [
        (
            "deleted_at = '1'",
            boss_protocol::MERGE_INTENT_CLOSED,
            boss_protocol::MERGE_INTENT_REASON_TASK_DELETED,
            None,
            None,
        ),
        (
            "pr_url = 'https://github.com/example/repo/pull/43'",
            boss_protocol::MERGE_INTENT_WITHDRAWN,
            boss_protocol::MERGE_INTENT_REASON_PR_REBOUND,
            None,
            None,
        ),
        (
            "status = 'done'",
            boss_protocol::MERGE_INTENT_CLOSED,
            boss_protocol::MERGE_INTENT_REASON_TASK_FINISHED,
            None,
            None,
        ),
        (
            "parked_at = '1'",
            boss_protocol::MERGE_INTENT_INVALIDATED,
            boss_protocol::MERGE_INTENT_REASON_PARKED,
            Some("Merge request ended: this item was parked. Merge again when it is ready."),
            None,
        ),
        (
            "review_required_state = 'changes_requested'",
            boss_protocol::MERGE_INTENT_INVALIDATED,
            boss_protocol::MERGE_INTENT_REASON_CHANGES_REQUESTED,
            Some("Merge request ended: a reviewer requested changes. Merge again once they are addressed."),
            None,
        ),
        (
            "status = 'blocked', blocked_reason = 'ci_failure'",
            boss_protocol::MERGE_INTENT_INVALIDATED,
            boss_protocol::MERGE_INTENT_REASON_BLOCKED,
            Some("Automatic merge ended: this item became blocked. It must qualify again."),
            None,
        ),
        (
            "pr_head_sha = 'head-2'",
            boss_protocol::MERGE_INTENT_INVALIDATED,
            boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            Some(crate::auto_merge_migration::HEAD_MOVE_DETAIL),
            Some("head-2"),
        ),
    ] {
        let f = fixture();
        let decision = f.propose();
        let accepted = f.accept();
        f.db.connect()
            .unwrap()
            .execute(&format!("UPDATE tasks SET {update} WHERE id = ?1"), [&f.task])
            .unwrap();
        let ended = f.intent(&accepted.intent.id);
        assert_eq!(ended.status, expected_status, "{update}");
        assert_eq!(ended.reason.as_deref(), Some(expected_reason), "{update}");
        assert_eq!(ended.detail.as_deref(), expected_detail, "{update}");
        assert_eq!(ended.decided_head_sha.as_deref(), expected_head, "{update}");
        let last_event = f.db.auto_merge_lifecycle(&decision.id).unwrap().pop().unwrap();
        assert_eq!(last_event.event, AUTO_MERGE_STATUS_INVALIDATED, "{update}");
        assert_eq!(last_event.reason.as_deref(), Some(expected_reason), "{update}");
        assert_eq!(last_event.detail.as_deref(), expected_detail, "{update}");
    }

    // Writer insert and writer state updates report the writer-specific detail, not revision detail.
    let f = fixture();
    let decision = f.propose();
    let accepted = f.accept();
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
             VALUES ('writer-1', ?1, 'ci_remediation', 'running', 'repo', '1')",
            [&f.task],
        )
        .unwrap();
    let ended = f.intent(&accepted.intent.id);
    assert_eq!(ended.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert_eq!(
        ended.detail.as_deref(),
        Some(crate::auto_merge_migration::WRITER_DETAIL)
    );
    let last_event = f.db.auto_merge_lifecycle(&decision.id).unwrap().pop().unwrap();
    assert_eq!(
        last_event.detail.as_deref(),
        Some(crate::auto_merge_migration::WRITER_DETAIL)
    );

    let f = fixture();
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at)
             VALUES ('writer-2', ?1, 'conflict_resolution', 'completed', 'repo', '1', '1')",
            [&f.task],
        )
        .unwrap();
    let decision = f.propose();
    let accepted = f.accept();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_after = 'head-3' WHERE id = 'writer-2'",
            [],
        )
        .unwrap();
    let ended = f.intent(&accepted.intent.id);
    assert_eq!(ended.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.detail.as_deref(),
        Some(crate::auto_merge_migration::WRITER_DETAIL)
    );
    let last_event = f.db.auto_merge_lifecycle(&decision.id).unwrap().pop().unwrap();
    assert_eq!(
        last_event.detail.as_deref(),
        Some(crate::auto_merge_migration::WRITER_DETAIL)
    );
}

#[test]
fn observed_merge_marks_automatic_decision_and_intent_merged() {
    // GitHub merge path: retire intent as merged before marking the chore PR merged.
    let f = fixture();
    let decision = f.propose();
    let accepted = f.accept();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha(HEAD)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.retire_github_merge_intent(&f.task, PR, "merged").unwrap();
    f.db.mark_chore_pr_merged(&f.task, PR).unwrap();
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_MERGED
    );
    assert_eq!(
        f.db.auto_merge_lifecycle(&decision.id).unwrap().last().unwrap().event,
        AUTO_MERGE_STATUS_MERGED
    );
    assert_eq!(f.intent(&accepted.intent.id).status, boss_protocol::MERGE_INTENT_MERGED);

    // Trunk merge path: retire trunk merge intent as merged before marking the chore PR merged.
    let f = fixture();
    let decision = f.propose();
    let accepted = f.accept();
    let trunk =
        f.db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .repo("example/repo")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.retire_trunk_merge_intent(&trunk.id, "merged").unwrap();
    f.db.mark_chore_pr_merged(&f.task, PR).unwrap();
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_MERGED
    );
    assert_eq!(
        f.db.auto_merge_lifecycle(&decision.id).unwrap().last().unwrap().event,
        AUTO_MERGE_STATUS_MERGED
    );
    assert_eq!(f.intent(&accepted.intent.id).status, boss_protocol::MERGE_INTENT_MERGED);
}
