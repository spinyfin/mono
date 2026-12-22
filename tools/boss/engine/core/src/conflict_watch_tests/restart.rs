use super::helpers::*;
use crate::work::{CHURN_GUARD_THRESHOLD, CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND, CONFLICT_RESTART_ORPHAN_REASON};

const PR: &str = "https://github.com/foo/bar/pull/42";

fn start_inline_attempt(db: &WorkDb, product: &str, chore: &str, base: &str) -> crate::work::ConflictResolution {
    db.mark_chore_blocked_merge_conflict(chore, PR).unwrap();
    let attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.into(),
            work_item_id: chore.into(),
            pr_url: PR.into(),
            pr_number: 42,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some(base.into()),
            head_sha_before: Some("head456".into()),
        })
        .unwrap()
        .unwrap();
    assert_eq!(attempt.status, "pending");
    db.stamp_conflict_resolution_mechanical_rung(&attempt.id, 0, "interrupted-lease", "interrupted-workspace")
        .unwrap();
    attempt
}

fn assert_no_stop(db: &WorkDb, chore: &str) {
    assert!(
        db.list_attention_items_for_work_item(chore)
            .unwrap()
            .iter()
            .all(|a| { a.kind != CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND || a.status != "open" })
    );
    let parent = card(db, chore);
    assert!(parent.blocked_detail.is_none());
    assert!(
        parent
            .merge_blocking_state
            .is_none_or(|state| !state.badge_label.contains("fix failed"))
    );
}

fn card(db: &WorkDb, chore: &str) -> crate::work::Task {
    match db.get_work_item(chore).unwrap() {
        WorkItem::Chore(parent) => parent,
        other => panic!("expected chore, got {other:?}"),
    }
}

async fn detect(db: &WorkDb, product: &str, chore: &str) {
    on_conflict_detected(
        db,
        &RecordingPublisher::default(),
        None,
        &open_checker(),
        &candidate(product, chore, PR),
        &probe(PR, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
}

#[tokio::test]
async fn restart_mid_ladder_schedules_fresh_revision_without_spending_retries() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let mut db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let (product, chore) = make_in_review(&db, "Restart recovery", PR);
    let mut retired = Vec::new();
    // More interruptions than the normal limit must still admit a real attempt.
    for _ in 0..=CHURN_GUARD_THRESHOLD {
        let attempt = start_inline_attempt(&db, &product, &chore, "abc123");
        drop(db);
        db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
        let recovered = db.reconcile_orphaned_conflict_ladder_attempts().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].attempt_id.as_deref(), Some(attempt.id.as_str()));
        assert!(!db.ensure_conflict_stop_visible(&attempt.id).unwrap());
        assert_no_stop(&db, &chore);
        retired.push(attempt.id);
    }
    // Exercise the pre-blocked detection branch as well as startup recovery.
    db.mark_chore_blocked_merge_conflict(&chore, PR).unwrap();
    detect(&db, &product, &chore).await;
    let fresh = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    assert!(!retired.contains(&fresh.id));
    let revision = fresh
        .revision_task_id
        .expect("fresh conflict revision must be scheduled");
    assert!(db.is_conflict_revision_running_or_queued(&revision).unwrap());
    for id in retired {
        let old = db.get_conflict_resolution(&id).unwrap().unwrap();
        assert_eq!(old.status, "abandoned");
        assert_eq!(old.failure_reason.as_deref(), Some(CONFLICT_RESTART_ORPHAN_REASON));
    }
    assert_no_stop(&db, &chore);
    detect(&db, &product, &chore).await;
    assert_eq!(
        db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap().id,
        fresh.id
    );
}

#[tokio::test]
async fn restart_repairs_previously_surfaced_orphan_and_clean_pr_closes_attention() {
    for still_conflicting in [true, false] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("boss.db");
        let db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
        let (product, chore) = make_in_review(&db, "Legacy restart recovery", PR);
        let attempt = start_inline_attempt(&db, &product, &chore, "abc123");
        db.reconcile_orphaned_conflict_ladder_attempts().unwrap();
        // Model an older engine surfacing the restart as a terminal stop.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict',
                 blocked_attempt_id = ?2, blocked_detail = ?3 WHERE id = ?1",
                rusqlite::params![chore, attempt.id, CONFLICT_RESTART_ORPHAN_REASON],
            )
            .unwrap();
        db.upsert_refreshing_work_item_attention(
            &chore,
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
            "Conflict remediation stopped",
            CONFLICT_RESTART_ORPHAN_REASON,
        )
        .unwrap();
        drop(db);
        let db = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
        assert_eq!(db.reconcile_orphaned_conflict_ladder_attempts().unwrap().len(), 1);
        assert!(db.reconcile_orphaned_conflict_ladder_attempts().unwrap().is_empty());
        if still_conflicting {
            detect(&db, &product, &chore).await;
            assert!(
                db.active_conflict_resolution_for_work_item(&chore)
                    .unwrap()
                    .unwrap()
                    .revision_task_id
                    .is_some()
            );
        } else {
            on_resolved(
                &db,
                &RecordingPublisher::default(),
                None,
                &candidate(&product, &chore, PR),
                &[],
                "MERGEABLE",
                "CLEAN",
            )
            .await;
            assert!(db.active_conflict_resolution_for_work_item(&chore).unwrap().is_none());
            assert_eq!(chore_status(&db, &chore), (TaskStatus::InReview, None));
        }
        assert_no_stop(&db, &chore);
    }
}

#[tokio::test]
async fn restart_does_not_erase_genuine_exhaustion_and_card_requires_human_action() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let (product, chore) = make_in_review(&db, "Exhausted conflict recovery", PR);
    let orphan = start_inline_attempt(&db, &product, &chore, "abc123");
    db.reconcile_orphaned_conflict_ladder_attempts().unwrap();
    for n in 0..CHURN_GUARD_THRESHOLD {
        let failed = start_inline_attempt(&db, &product, &chore, &format!("base-{n}"));
        db.abandon_conflict_resolution_for_supersede(&failed.id, "unresolved semantic conflict")
            .unwrap();
    }
    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
    assert!(db.reconcile_orphaned_conflict_ladder_attempts().unwrap().is_empty());
    detect(&db, &product, &chore).await;
    let parent = card(&db, &chore);
    assert_eq!(parent.status, TaskStatus::Blocked);
    assert!(
        parent
            .blocked_detail
            .unwrap()
            .contains("repeated unsuccessful attempts")
    );
    assert!(parent.merge_blocking_state.unwrap().badge_label.contains("fix failed"));
    assert!(db.active_conflict_resolution_for_work_item(&chore).unwrap().is_none());
    assert_eq!(
        db.get_conflict_resolution(&orphan.id)
            .unwrap()
            .unwrap()
            .failure_reason
            .as_deref(),
        Some(CONFLICT_RESTART_ORPHAN_REASON)
    );
}
