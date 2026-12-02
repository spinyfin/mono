//! A Merge press on a PR that conflicts starts resolution and keeps the
//! request standing, whichever signal revealed the conflict.

use async_trait::async_trait;
use boss_engine_merge_poller::{
    MergeProbe, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_engine_runtime::merge_when_ready::MergeFailure;

use super::*;

const MERGE_REQUESTED: &str = "merge_requested";

/// Answers every probe with one PR state.
struct FixedMergeProbe(OpenPrMergeability);

#[async_trait]
impl MergeProbe for FixedMergeProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(pr_url)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: self.0,
                ci: boss_engine_merge_poller::OpenPrCiStatus::Clean,
            }))
            .base_ref_oid("base-sha")
            .head_ref_oid("head-after-fix")
            .head_ref_name("feature")
            .base_ref_name("main")
            .labels(Vec::new())
            .review(PrReviewState::Approved {
                reviewers: vec!["reviewer".to_owned()],
            })
            .build())
    }
}

fn state_with(
    executor: Option<Arc<dyn boss_engine_runtime::merge_when_ready::DirectMergeExecutor>>,
    probe: Option<Arc<dyn MergeProbe>>,
    trunk_client: TrunkClient,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides {
            trunk_client: Some(trunk_client),
            direct_merge_executor: executor,
            merge_probe: probe,
            ..Default::default()
        },
    )
    .unwrap();
    (state, temp)
}

fn in_review_chore(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> String {
    let chore = create_test_chore_manual(db, product_id.to_owned(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    chore.id
}

async fn press_merge(state: &Arc<ServerState>, work_item_id: &str) -> FrontendEvent {
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(state, &sink),
        FrontendRequest::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.to_owned(),
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), sink.next())
        .await
        .expect("the press must be answered")
        .expect("a response should be enqueued")
        .payload
}

fn chore(state: &ServerState, id: &str) -> boss_protocol::Task {
    let WorkItem::Chore(task) = state.work_db.get_work_item(id).unwrap() else {
        panic!("expected a chore");
    };
    task
}

fn assert_accepted(event: FrontendEvent) {
    match event {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, MERGE_REQUESTED),
        other => panic!("a conflict must start resolution, not be reported: {other:?}"),
    }
}

/// A conflict GitHub reports before the request, or in its refusal of it
/// (including when mergeability was still being computed at the first press),
/// starts resolution even though nothing was deferred, and keeps the request.
#[tokio::test]
async fn a_conflict_refusal_with_nothing_deferred_starts_resolution() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::failing(MergeFailure::Conflict));
    let (state, _temp) = state_with(Some(executor.clone()), None, trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "conflict-merge-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2143";
    let id = in_review_chore(&state.work_db, &product.id, "conflicting-chore", pr);
    let mut reconcile = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    assert_accepted(press_merge(&state, &id).await);

    match reconcile.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => assert_eq!(pr_url, pr),
        other => panic!("the merge poller must be woken so resolution starts, got {other:?}"),
    }
    let task = chore(&state, &id);
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(
        task.merge_intent.as_ref().is_some_and(|intent| intent.is_active()),
        "the request stands so the merge continues once the conflict is resolved"
    );
    let detail = task.merge_queue_detail.expect("a status label");
    assert!(detail.contains("Resolving conflicts with main"), "{detail}");
    assert!(
        !detail.to_lowercase().contains("resolve the pr conflicts"),
        "no error banner: {detail}"
    );

    // Pressing again while it resolves is accepted and keeps one request.
    assert_accepted(press_merge(&state, &id).await);
    let task = chore(&state, &id);
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));
    assert_eq!(executor.calls.lock().unwrap().len(), 2);
}

/// Refusals that are not conflicts stay what they were: reported, with no
/// resolution started.
#[tokio::test]
async fn refusals_that_are_not_conflicts_are_still_reported() {
    for failure in [
        MergeFailure::Closed,
        MergeFailure::Permission,
        MergeFailure::BranchRules,
    ] {
        let server = MockServer::start().await;
        let executor = Arc::new(FakeDirectMergeExecutor::failing(failure.clone()));
        let (state, _temp) = state_with(Some(executor), None, trunk_client_for(server.uri()));
        let product = create_test_product_with_repo(
            &state.work_db,
            "non-conflict-product",
            Some("git@github.com:brianduff/flunge.git"),
        );
        let id = in_review_chore(
            &state.work_db,
            &product.id,
            "refused-chore",
            "https://github.com/brianduff/flunge/pull/2144",
        );

        match press_merge(&state, &id).await {
            FrontendEvent::WorkError { message } => {
                assert!(!message.is_empty(), "{failure:?}");
            }
            other => panic!("{failure:?} must still be reported, got {other:?}"),
        }
        let task = chore(&state, &id);
        assert_ne!(
            task.merge_queue_state.as_deref(),
            Some("resolving_conflicts"),
            "{failure:?}"
        );
        assert!(task.merge_intent.is_none(), "{failure:?}");
    }
}

fn parked_by_conflict(state: &ServerState, name: &str, number: u32) -> (String, String) {
    let pr = format!("https://github.com/brianduff/flunge/pull/{number}");
    let (_, id) = seed_trunk_queue_chore(&state.work_db, name, &pr);
    seed_active_trunk_intent(
        &state.work_db,
        &id,
        &pr,
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    (id, pr)
}

async fn trunk_state_eventually(state: &ServerState, id: &str, want: &str) -> bool {
    for _ in 0..100 {
        let current = state
            .work_db
            .get_active_trunk_merge_intent(id)
            .unwrap()
            .and_then(|intent| intent.last_trunk_state);
        if current.as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Trunk rejected the PR for a conflict and the intent is parked. A press
/// while the PR still conflicts starts resolution and keeps the parked intent
/// so the resolution's landing resubmits it; it is never answered with "not in
/// the queue".
#[tokio::test]
async fn a_press_on_a_queue_parked_conflict_starts_resolution() {
    let server = MockServer::start().await;
    let probe: Arc<dyn MergeProbe> = Arc::new(FixedMergeProbe(OpenPrMergeability::Conflict));
    let (state, _temp) = state_with(None, Some(probe), trunk_client_for(server.uri()));
    let (id, pr) = parked_by_conflict(&state, "parked-conflicting", 2145);

    assert_accepted(press_merge(&state, &id).await);

    let attempts = loop_until(|| {
        state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .map(|rows| rows.len())
            .unwrap_or(0)
            > 0
    })
    .await;
    assert!(attempts, "the conflict lane must be asked for a resolution");
    let parked = state.work_db.get_active_trunk_merge_intent(&id).unwrap().unwrap();
    assert_eq!(
        parked.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "the resolution, not the press, resubmits"
    );
    assert_eq!(parked.pr_url, pr);
    assert!(chore(&state, &id).merge_intent.is_some_and(|intent| intent.is_active()));
}

async fn loop_until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// The case from the field: Trunk rejected the PR for a conflict, nothing was
/// resolving it, and later commits left it mergeable. A press resubmits it to
/// Trunk instead of reporting that it is not in the queue.
#[tokio::test]
async fn a_press_on_a_queue_parked_pr_that_is_mergeable_again_resubmits_it() {
    let server = MockServer::start().await;
    let probe: Arc<dyn MergeProbe> = Arc::new(FixedMergeProbe(OpenPrMergeability::Clean));
    let (state, _temp) = state_with(None, Some(probe), trunk_client_for(server.uri()));
    let (id, _pr) = parked_by_conflict(&state, "parked-mergeable", 2146);

    assert_accepted(press_merge(&state, &id).await);

    assert!(
        trunk_state_eventually(
            &state,
            &id,
            boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT
        )
        .await,
        "the queue poller must be told to submit the PR again"
    );
    assert!(
        chore(&state, &id).merge_intent.is_some_and(|intent| intent.is_active()),
        "the press is a fresh approval of the PR as it is now"
    );
    assert!(
        state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .unwrap()
            .is_empty(),
        "a PR that no longer conflicts does not get a resolution"
    );
}
