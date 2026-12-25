//! The rebase made before queueing a requested merge, run through the real
//! ladder on a card that is still in review. Only Cube and the PR probe are
//! faked.

use boss_engine_merge_freshness::{QueueHost, UpdateOutcome};
use boss_observation_contracts::{MergeProbe, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState};

use super::*;
use crate::merge_freshness_wiring::EngineHost;

const PUSHED: &str = "head333";

struct Probe;

#[async_trait::async_trait]
impl MergeProbe for Probe {
    async fn probe(&self, _pr_url: &str) -> Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(PR)
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .head_ref_oid("head222")
            .head_ref_name("feature")
            .base_ref_name("main")
            .base_ref_oid("base111")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build())
    }
}

/// An in-review chore with a person's standing request to merge its PR.
fn requested(dir: &tempfile::TempDir) -> (Arc<WorkDb>, PendingMergeCheck) {
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let product = create_test_product_with_repo(&db, "Freshness", Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "merge me");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.record_waiting_merge_intent(&chore.id, PR, "head222").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: chore.id,
        product_id: product.id,
        pr_url: PR.to_owned(),
    };
    (Arc::new(db), candidate)
}

fn host(db: &Arc<WorkDb>, cube: ScriptCube) -> EngineHost {
    EngineHost {
        work_db: db.clone(),
        publisher: Arc::new(RecordingPublisher::default()),
        cube_client: Arc::new(cube),
        probe: Arc::new(Probe),
        feature_flags: Arc::new(boss_feature_flags::FeatureFlagsStore::new(
            std::env::temp_dir().join("unused-freshness-flags.toml"),
        )),
    }
}

fn pushing(script: Script) -> ScriptCube {
    ScriptCube {
        pushed_head: Some(PUSHED.to_owned()),
        ..ScriptCube::new(script)
    }
}

#[tokio::test]
async fn a_tripwire_hit_on_an_in_review_card_blocks_it_for_signoff() {
    let dir = tempdir().unwrap();
    let (db, candidate) = requested(&dir);
    let cube = ScriptCube {
        tripwire_findings: vec!["`gone.rs` — added by a merged parent, removed by this resolution".to_owned()],
        ..pushing(Script::CleanPushed)
    };

    let outcome = host(&db, cube).update(&candidate, "head222").await;

    assert_eq!(
        outcome,
        UpdateOutcome::HaltedForSignoff {
            new_head_sha: Some(PUSHED.into())
        }
    );
    let (status, reason) = chore_state(&db, &candidate.work_item_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("deletion_signoff"));
    let items = db.list_attention_items_for_work_item(&candidate.work_item_id).unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.kind == crate::merge_parent_deletion::SIGNOFF_ATTENTION_KIND),
        "{items:?}"
    );
    assert!(
        db.active_merge_intent(&candidate.work_item_id, PR).unwrap().is_none(),
        "the request must not carry on past the sign-off"
    );
    let WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("expected a chore");
    };
    let request = task.merge_intent.unwrap();
    assert_eq!(request.status, boss_protocol::MERGE_INTENT_INVALIDATED);
    assert_eq!(
        request.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_BLOCKED)
    );
}

#[tokio::test]
async fn a_refused_workspace_leaves_the_card_and_the_request_as_they_were() {
    let dir = tempdir().unwrap();
    let (db, candidate) = requested(&dir);

    let outcome = host(&db, pushing(Script::GotoDivergence))
        .update(&candidate, "head222")
        .await;

    assert!(matches!(outcome, UpdateOutcome::NotUpdated(_)), "{outcome:?}");
    let (status, reason) = chore_state(&db, &candidate.work_item_id);
    assert_eq!(status, "InReview");
    assert_eq!(reason, None);
    assert!(
        db.list_attention_items_for_work_item(&candidate.work_item_id)
            .unwrap()
            .is_empty()
    );
    assert!(db.active_merge_intent(&candidate.work_item_id, PR).unwrap().is_some());
}

#[tokio::test]
async fn a_rung0_resolved_update_reports_the_head_it_pushed() {
    let dir = tempdir().unwrap();
    let (db, candidate) = requested(&dir);
    std::fs::write(dir.path().join("conflict-recipes.toml"), KEEP_BOTH_RULE).unwrap();
    let ws = conflicted_list_workspace();
    let cube = ScriptCube {
        workspace_path: ws.path().to_path_buf(),
        ..pushing(Script::Conflicts(vec!["registry.list".to_owned()]))
    };

    // Rung 0 reclassifies the attempt away from the merge-rebase source.
    let outcome = host(&db, cube).update(&candidate, "head222").await;

    assert_eq!(
        outcome,
        UpdateOutcome::Pushed {
            new_head_sha: Some(PUSHED.into())
        }
    );
}

fn flags_with_carry_forward(dir: &tempfile::TempDir, enabled: bool) -> Arc<boss_feature_flags::FeatureFlagsStore> {
    let flags = Arc::new(boss_feature_flags::FeatureFlagsStore::new(
        dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::DRAFT_PR_ENGINE_REBASE_CARRY_FORWARD_FLAG, enabled)
        .unwrap();
    flags
}

#[tokio::test]
async fn queue_rebase_honours_the_carry_forward_kill_switch() {
    for (enabled, expected) in [(true, PUSHED), (false, "head222")] {
        let dir = tempdir().unwrap();
        let (db, candidate) = requested(&dir);
        db.record_draft_pr_created(PR, &candidate.work_item_id, false).unwrap();
        db.accept_draft_pr_delivery(PR, "head222", Some("exec-1")).unwrap();
        db.record_draft_pr_published_head(PR, "exec-1", "head222").unwrap();
        let flags = flags_with_carry_forward(&dir, enabled);
        let host = EngineHost {
            feature_flags: flags,
            ..host(&db, pushing(Script::CleanPushed))
        };

        let outcome = host.update(&candidate, "head222").await;

        assert_eq!(
            outcome,
            UpdateOutcome::Pushed {
                new_head_sha: Some(PUSHED.into())
            }
        );
        assert_eq!(
            db.draft_publication(PR).unwrap().unwrap().delivered_head.as_deref(),
            Some(expected),
            "carry_forward enabled={enabled}"
        );
    }
}
