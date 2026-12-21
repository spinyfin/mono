use crate::conflict_watch::on_conflict_detected;
use crate::merge_poller::{OpenPrStatus, PrLifecycleProbe, PrLifecycleState};
use crate::test_support::{RecordingPublisher, create_test_chore_manual, create_test_product_with_repo};
use crate::work::{PendingMergeCheck, WorkDb, WorkItemPatch};
use std::sync::Arc;
use tempfile::tempdir;

fn make_in_review(db: &WorkDb, name: &str, pr_url: &str) -> (String, String) {
    let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    (product.id, chore.id)
}

fn candidate(product_id: &str, work_item_id: &str, pr_url: &str) -> PendingMergeCheck {
    PendingMergeCheck {
        work_item_id: work_item_id.to_owned(),
        product_id: product_id.to_owned(),
        pr_url: pr_url.to_owned(),
    }
}

fn probe(pr_url: &str, state: PrLifecycleState) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url.to_owned())
        .state(state)
        .base_ref_oid("abc123")
        .head_ref_oid("head456")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(crate::merge_poller::PrReviewState::Unknown)
        .build()
}

fn open_checker() -> crate::work::FakePrStateChecker {
    crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open)
}

fn probe_with_head(pr_url: &str, state: PrLifecycleState, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe {
        head_ref_oid: Some(head_sha.to_owned()),
        ..probe(pr_url, state)
    }
}

fn seed_lockfile_failure(db: &WorkDb, product: &str, chore: &str, pr: &str, head: &str, base: &str) -> String {
    db.mark_chore_blocked_merge_conflict(chore, pr).unwrap();
    let attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.to_owned(),
            work_item_id: chore.to_owned(),
            pr_url: pr.into(),
            pr_number: 81,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some(base.into()),
            head_sha_before: Some(head.into()),
        })
        .unwrap()
        .expect("fresh lockfile-failure attempt");
    db.mark_conflict_resolution_failed(&attempt.id, "lockfile_regeneration_failed: MODULE.bazel.lock")
        .unwrap()
        .expect("stamp lockfile failure");
    attempt.id
}

/// Failure on head A, re-arm on head B, failure again: exactly one open
/// attention item remains, carrying the latest reason.
#[tokio::test]
async fn repeated_lockfile_failures_keep_one_open_attention_item() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/86";
    let (product, chore) = make_in_review(&db, "C-lockfile-dup-attention", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    seed_lockfile_failure(&db, &product, &chore, pr, "head-a", "abc123");
    let kind = crate::conflict_ladder::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND;
    let candidate_row = candidate(&product, &chore, pr);
    let file = vec!["MODULE.bazel.lock".to_owned()];
    let file_ref = &file;

    for (round, reason) in [(1, "first failure"), (2, "second failure")] {
        let attempt = if round == 1 {
            db.latest_conflict_resolution_for_work_item(&chore).unwrap().unwrap()
        } else {
            // Re-arm on a moved head, then fail that fresh attempt too.
            let retried = on_conflict_detected(
                &db,
                pub_.as_ref(),
                None,
                &open_checker(),
                &candidate_row,
                &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-b"),
            )
            .await;
            assert!(retried);
            db.active_conflict_resolution_for_work_item(&chore)
                .unwrap()
                .expect("fresh attempt")
        };
        crate::conflict_ladder::halt_attempt_for_lockfile_failure(
            &db,
            pub_.as_ref(),
            &candidate_row,
            &attempt,
            file_ref,
            reason,
        )
        .await;
    }

    let open: Vec<_> = db
        .list_attention_items_for_work_item(&chore)
        .unwrap()
        .into_iter()
        .filter(|i| i.kind == kind && i.status == "open")
        .collect();
    assert_eq!(open.len(), 1, "one open item, not a pile: {open:?}");
    assert!(
        open[0].body_markdown.contains("second failure"),
        "{:?}",
        open[0].body_markdown
    );
}
