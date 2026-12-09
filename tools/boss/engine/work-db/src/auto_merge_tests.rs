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
        self.db.accept_auto_merge_decision(input).unwrap()
    }

    fn origin(&self, intent_id: &str) -> String {
        self.db.merge_intent_origin(intent_id).unwrap().unwrap()
    }

    fn insert_revision(&self, created_via: &str) {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.task)
                    .description(format!("Follow-up from {created_via}"))
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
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
    let db = WorkDb::open(path).unwrap();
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
fn automatic_requests_end_on_any_revision_and_any_head_move() {
    let f = fixture();
    f.propose();
    let accepted = f.accept();
    assert_eq!(f.origin(&accepted.intent.id), MERGE_INTENT_ORIGIN_AUTOMATIC);
    f.insert_revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );

    let f = fixture();
    f.propose();
    f.accept();
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&f.task])
        .unwrap();
    assert!(f.active_intent().is_none());
    assert_eq!(
        f.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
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
    let err = f.db.accept_auto_merge_decision(input.clone()).unwrap_err();
    assert_eq!(err, AutoMergeAcceptError::Stale { field: "head_sha" });
    assert!(f.active_intent().is_none());

    let f = fixture();
    f.propose();
    (input, _) = f.snapshot();
    input.expected_evidence_generation += 1;
    assert_eq!(
        f.db.accept_auto_merge_decision(input).unwrap_err(),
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
        f.db.accept_auto_merge_decision(input).unwrap_err(),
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
    let writer = WorkDb::open(path.clone()).unwrap();
    let competitor = WorkDb::open(path).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _ = writer.accept_auto_merge_decision(input.clone());
        });
        scope.spawn(|| {
            competitor.set_auto_merge_pr_veto(PR, "owner", Some("stop")).unwrap();
        });
    });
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
        f.db.accept_auto_merge_decision(input).unwrap_err(),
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
        f.db.accept_auto_merge_decision(input).unwrap_err(),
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
        f.db.accept_auto_merge_decision(input).unwrap_err(),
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
