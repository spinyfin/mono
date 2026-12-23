use super::*;
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, CreateRevisionInput,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
};

const PR: &str = "https://github.com/example/repo/pull/42";

/// A chore in review on [`PR`] with a standing merge request that has been
/// submitted: to GitHub's queue (or armed auto-merge), or to Trunk.
struct Fixture {
    db: WorkDb,
    task: String,
    request: String,
}

fn fixture() -> Fixture {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Withdrawal");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let request = db.record_merge_intent(&task.id, PR, Some("head-1")).unwrap().id;
    Fixture {
        db,
        task: task.id,
        request,
    }
}

impl Fixture {
    fn queued_on_github() -> Self {
        let f = fixture();
        f.db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .head_sha("head-1")
                .build(),
            "{}",
        )
        .unwrap();
        f.execute("UPDATE tasks SET merge_queue_state = 'queued' WHERE id = ?1");
        f
    }

    fn submitted_to_trunk() -> Self {
        let f = fixture();
        f.db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .repo("example/repo")
                .pr_number(42)
                .target_branch("main")
                .build(),
        )
        .unwrap();
        f.execute("UPDATE tasks SET merge_queue_state = 'queued' WHERE id = ?1");
        f
    }

    fn execute(&self, sql: &str) {
        self.db.connect().unwrap().execute(sql, [&self.task]).unwrap();
    }

    fn revision(&self, created_via: &str) {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.task)
                    .description("Change it")
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
    }

    fn request_row(&self) -> (String, Option<String>) {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status, reason FROM merge_intents WHERE id = ?1",
                [&self.request],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn github_status(&self) -> String {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status FROM github_merge_intents WHERE work_item_id = ?1",
                [&self.task],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn queue_state(&self) -> Option<String> {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT merge_queue_state FROM tasks WHERE id = ?1",
                [&self.task],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn drain_lists_it(&self) -> bool {
        self.db
            .list_pending_merge_disarms()
            .unwrap()
            .iter()
            .any(|pending| pending.work_item_id == self.task)
    }

    fn trunk_listing(&self) -> Option<Option<String>> {
        self.db
            .list_active_trunk_merge_intents()
            .unwrap()
            .into_iter()
            .find(|active| active.intent.work_item_id == self.task)
            .map(|active| active.intent.last_trunk_state)
    }
}

/// A revision the repo owner asked for, and one for a review finding when the
/// request is not held for it.
fn ending_revisions() -> [String; 2] {
    ["cli".to_owned(), format!("{CREATED_VIA_PR_REVIEW_PREFIX}finding-1")]
}

#[test]
fn a_revision_that_ends_the_request_withdraws_the_github_submission() {
    for created_via in ending_revisions() {
        let f = Fixture::queued_on_github();
        f.db.set_merge_intent_review_fix_settlement(false).unwrap();

        f.revision(&created_via);

        assert_eq!(
            f.request_row().1.as_deref(),
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
            "{created_via}"
        );
        assert_eq!(f.github_status(), "disarm_pending", "{created_via}");
        assert_eq!(f.queue_state(), None, "{created_via}");
        assert!(f.drain_lists_it(), "{created_via}");
    }
}

#[test]
fn a_revision_that_ends_the_request_withdraws_the_trunk_submission() {
    for created_via in ending_revisions() {
        let f = Fixture::submitted_to_trunk();
        f.db.set_merge_intent_review_fix_settlement(false).unwrap();

        f.revision(&created_via);

        assert_eq!(
            f.trunk_listing(),
            Some(Some(TRUNK_INTENT_WITHDRAW.to_owned())),
            "{created_via}"
        );
        assert_eq!(f.queue_state(), None, "{created_via}");
    }
}

#[test]
fn automatic_ci_and_conflict_fixes_keep_the_request_and_its_submission() {
    for prefix in [CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX] {
        let github = Fixture::queued_on_github();
        github.revision(&format!("{prefix}attempt-1"));
        assert_eq!(github.request_row().0, "active", "{prefix}");
        assert_eq!(github.github_status(), "active", "{prefix}");
        assert_eq!(github.queue_state().as_deref(), Some("queued"), "{prefix}");

        let trunk = Fixture::submitted_to_trunk();
        trunk.revision(&format!("{prefix}attempt-1"));
        assert_eq!(trunk.request_row().0, "active", "{prefix}");
        assert_eq!(trunk.trunk_listing(), Some(None), "{prefix}");
    }
}

#[test]
fn switched_off_an_ending_leaves_the_submission_alone() {
    let github = Fixture::queued_on_github();
    github.db.set_merge_request_end_withdraws_submission(false).unwrap();
    github.revision("cli");
    assert_eq!(github.request_row().0, "invalidated");
    assert_eq!(github.github_status(), "active");
    assert_eq!(github.queue_state().as_deref(), Some("queued"));

    let trunk = Fixture::submitted_to_trunk();
    trunk.db.set_merge_request_end_withdraws_submission(false).unwrap();
    trunk.revision("cli");
    assert_eq!(trunk.trunk_listing(), Some(None));
}

#[test]
fn every_way_a_task_edit_ends_a_request_withdraws_its_submission() {
    for edit in [
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/43' WHERE id = ?1",
        "UPDATE tasks SET parked_at = '1' WHERE id = ?1",
        "UPDATE tasks SET review_required_state = 'changes_requested' WHERE id = ?1",
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        "UPDATE tasks SET deleted_at = '1' WHERE id = ?1",
    ] {
        let github = Fixture::queued_on_github();
        github.execute(edit);
        assert_ne!(github.request_row().0, "active", "{edit}");
        assert_eq!(github.github_status(), "disarm_pending", "{edit}");
        assert!(github.drain_lists_it(), "{edit}");

        let trunk = Fixture::submitted_to_trunk();
        trunk.execute(edit);
        assert_eq!(
            trunk.trunk_listing(),
            Some(Some(TRUNK_INTENT_WITHDRAW.to_owned())),
            "{edit}"
        );
    }
}

#[test]
fn switched_off_archived_and_deleted_cards_are_not_drained() {
    for edit in [
        "UPDATE tasks SET status = 'archived' WHERE id = ?1",
        "UPDATE tasks SET deleted_at = '1' WHERE id = ?1",
    ] {
        let f = Fixture::queued_on_github();
        f.execute("UPDATE github_merge_intents SET status = 'disarm_pending' WHERE work_item_id = ?1");
        f.db.set_merge_request_end_withdraws_submission(false).unwrap();
        f.execute(edit);
        assert!(!f.drain_lists_it(), "{edit}");
    }
}

fn mark_done(f: &Fixture) {
    f.db.update_work_item(
        &f.task,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn marking_a_card_done_by_hand_withdraws_the_submission() {
    let github = Fixture::queued_on_github();
    mark_done(&github);
    assert_eq!(github.github_status(), "disarm_pending");
    assert!(github.drain_lists_it());

    let trunk = Fixture::submitted_to_trunk();
    mark_done(&trunk);
    assert_eq!(trunk.trunk_listing(), Some(Some(TRUNK_INTENT_WITHDRAW.to_owned())));
}

#[test]
fn switched_off_a_finished_card_is_not_drained() {
    let f = Fixture::queued_on_github();
    f.db.set_merge_request_end_withdraws_submission(false).unwrap();
    mark_done(&f);
    assert!(!f.drain_lists_it());
}

#[test]
fn a_confirmed_merge_and_a_newer_request_keep_the_submission() {
    let merged = Fixture::queued_on_github();
    merged.db.mark_chore_pr_merged(&merged.task, PR).unwrap();
    assert_eq!(merged.github_status(), "active");

    let asked_again = Fixture::queued_on_github();
    asked_again
        .db
        .record_merge_intent(&asked_again.task, PR, Some("head-2"))
        .unwrap();
    assert_eq!(asked_again.request_row().0, "superseded");
    assert_eq!(asked_again.github_status(), "active");
}
