//! A Merge press on a PR that conflicts starts resolution and keeps the
//! request standing, whichever signal revealed the conflict.

use async_trait::async_trait;
use boss_engine_merge_poller::{
    MergeProbe, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_engine_runtime::merge_when_ready::MergeFailure;
use boss_work_db::WorkDbTestCreators;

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
        boss_protocol::rpc::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: work_item_id.to_owned(),
            design_plan_consent: None,
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(15), sink.next())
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

fn assert_resolving(event: FrontendEvent) {
    match event {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "resolving_conflicts"),
        other => panic!("expected resolution acceptance, got {other:?}"),
    }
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

    assert_resolving(press_merge(&state, &id).await);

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
    assert!(detail.contains("Resolving conflicts"), "{detail}");
    assert!(
        !detail.to_lowercase().contains("resolve the pr conflicts"),
        "no error banner: {detail}"
    );

    // Pressing again while it resolves is accepted and keeps one request.
    assert_resolving(press_merge(&state, &id).await);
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
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let current = state
            .work_db
            .get_active_trunk_merge_intent(id)
            .unwrap()
            .and_then(|intent| intent.last_trunk_state);
        if current.as_deref() == Some(want) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

/// While a conflict revision is already live for a queue-parked PR, a press
/// projects the neutral resolving position (board position, status label, no
/// error banner) and keeps the parked Trunk continuation.
#[tokio::test]
async fn a_press_on_a_queue_parked_conflict_shows_the_resolving_position() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let (id, pr) = parked_by_conflict(&state, "parked-resolving", 2153);
    let product_id = state.work_db.get_work_item(&id).map(|item| match item {
        WorkItem::Chore(task) | WorkItem::Task(task) => task.product_id,
        _ => unreachable!(),
    });
    live_conflict_revision(&state, &product_id.unwrap(), &id, &pr, false);

    assert_accepted(press_merge(&state, &id).await);

    assert!(
        loop_until(|| chore(&state, &id).merge_queue_state.as_deref() == Some("resolving_conflicts")).await,
        "the card shows the resolving position"
    );
    let task = chore(&state, &id);
    assert_eq!(task.status, TaskStatus::InReview);
    let detail = task.merge_queue_detail.expect("a status label");
    assert!(detail.contains("Resolving conflicts"), "{detail}");
    assert!(!detail.to_lowercase().contains("resolve the pr conflicts"), "{detail}");
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));
    let parked = state.work_db.get_active_trunk_merge_intent(&id).unwrap().unwrap();
    assert_eq!(
        parked.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
    );
}

async fn loop_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

fn conflicting_probe() -> Option<Arc<dyn MergeProbe>> {
    Some(Arc::new(FixedMergeProbe(OpenPrMergeability::Conflict)))
}

fn defer_conflict(state: &ServerState, product_id: &str, work_item_id: &str, pr: &str, number: i64) {
    state
        .work_db
        .record_conflict_deferral(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product_id.to_owned())
                .work_item_id(work_item_id.to_owned())
                .pr_url(pr)
                .pr_number(number)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-1")
                .head_sha_before("head-1")
                .build(),
        )
        .unwrap();
}

/// GitHub's typed conflict refusal starts resolution and keeps the request
/// for a chore with a deferred conflict and for one with nothing deferred.
/// A deferred conflict is released into the request.
#[tokio::test]
async fn a_typed_conflict_refusal_releases_a_deferred_conflict_and_starts_resolution_for_a_plain_chore() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::failing(MergeFailure::Conflict));
    let (state, _temp) = state_with(Some(executor), conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "typed-conflict-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let deferred_pr = "https://github.com/brianduff/flunge/pull/995";
    let deferred = in_review_chore(&state.work_db, &product.id, "deferred-conflict-chore", deferred_pr);
    let plain = in_review_chore(
        &state.work_db,
        &product.id,
        "plain-chore",
        "https://github.com/brianduff/flunge/pull/996",
    );
    defer_conflict(&state, &product.id, &deferred, deferred_pr, 995);
    let mut reconcile = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    assert_resolving(press_merge(&state, &deferred).await);
    match reconcile.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => assert_eq!(pr_url, deferred_pr),
        other => panic!("the merge poller must be woken for the released PR, got {other:?}"),
    }
    assert!(state.work_db.open_conflict_deferral(&deferred).unwrap().is_none());
    let rows = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&deferred), None)
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, boss_work_db::CONFLICT_STATUS_DEFERRAL_ENDED);
    assert_eq!(rows[0].deferral_end_reason.as_deref(), Some("merge_requested"));

    assert_resolving(press_merge(&state, &plain).await);
    for id in [&deferred, &plain] {
        let task = chore(&state, id);
        assert_eq!(task.status, TaskStatus::InReview);
        assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
        assert!(task.merge_intent.as_ref().is_some_and(|intent| intent.is_active()));
        assert!(
            task.merge_queue_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("Resolving conflicts with main"))
        );
    }
    assert!(state.work_db.open_conflict_deferral(&plain).unwrap().is_none());
}

/// A non-conflict untyped refusal only releases a conflict that was already
/// being held back; with nothing deferred and a clean probe, the person sees
/// the refusal.
#[tokio::test]
async fn an_untyped_refusal_only_releases_a_deferred_conflict() {
    let server = MockServer::start().await;
    let refusal = "GitHub could not complete the merge. Check the PR on GitHub and try again.";
    let executor = Arc::new(FakeDirectMergeExecutor::refusing(refusal));
    let (state, _temp) = state_with(
        Some(executor),
        Some(Arc::new(FixedMergeProbe(OpenPrMergeability::Clean))),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "untyped-refusal-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let deferred_pr = "https://github.com/brianduff/flunge/pull/997";
    let deferred = in_review_chore(&state.work_db, &product.id, "deferred", deferred_pr);
    let plain = in_review_chore(
        &state.work_db,
        &product.id,
        "plain",
        "https://github.com/brianduff/flunge/pull/998",
    );
    defer_conflict(&state, &product.id, &deferred, deferred_pr, 997);

    assert_resolving(press_merge(&state, &deferred).await);
    let deferred_task = chore(&state, &deferred);
    assert_eq!(deferred_task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    let detail = deferred_task.merge_queue_detail.expect("a status label");
    assert!(detail.contains("Resolving conflicts"), "{detail}");
    let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["refusal"], refusal);

    match press_merge(&state, &plain).await {
        FrontendEvent::WorkError { message } => assert_eq!(
            message,
            "This PR could not be merged; check it on GitHub and try again."
        ),
        other => panic!("an untyped non-conflict refusal with nothing deferred is reported, got {other:?}"),
    }
    let task = chore(&state, &plain);
    assert_ne!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(task.merge_intent.is_none());
}

/// A failed conflict attempt whose revision is parked: merge press must
/// re-dispatch that revision instead of waiting for a colliding insert.
fn parked_failed_conflict_revision(state: &ServerState, product_id: &str, work_item_id: &str, pr: &str) -> String {
    state
        .work_db
        .mark_chore_blocked_merge_conflict(work_item_id, pr)
        .unwrap();
    let attempt = state
        .work_db
        .insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product_id.to_owned())
                .work_item_id(work_item_id.to_owned())
                .pr_url(pr)
                .pr_number(4276)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-2")
                .head_sha_before("head-2")
                .build(),
        )
        .unwrap()
        .expect("fresh attempt");
    let revision = state
        .work_db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(work_item_id)
                .description("Resolve merge conflict against main")
                .created_via(format!(
                    "{}{}",
                    boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                    attempt.id
                ))
                .force_duplicate(true)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    state
        .work_db
        .set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    state.work_db.reconcile_product_executions(product_id).unwrap();
    state
        .work_db
        .mark_conflict_resolution_failed(&attempt.id, "product_decision_required")
        .unwrap()
        .expect("the live attempt flips to failed");
    state.work_db.reconcile_product_executions(product_id).unwrap();
    revision.id
}

fn revision_task(state: &ServerState, id: &str) -> boss_protocol::Task {
    match state.work_db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a revision task, got {other:?}"),
    }
}

/// A failed conflict attempt whose revision is parked: merge press must
/// re-dispatch that revision instead of waiting for a colliding insert.
#[tokio::test]
async fn a_press_after_a_failed_conflict_fix_redispatches_the_parked_revision() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "retry-parked-conflict-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/4276";
    let id = in_review_chore(&state.work_db, &product.id, "retry-parked-conflict", pr);
    let revision_id = parked_failed_conflict_revision(&state, &product.id, &id, pr);

    let parked = revision_task(&state, &revision_id);
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(
        parked.blocked_reason.as_deref(),
        Some("spawning_attempt_retired_unsuccessfully")
    );
    let attempts_before = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&id), None)
        .unwrap();
    assert_eq!(attempts_before.len(), 1);
    assert_eq!(attempts_before[0].status, "failed");
    assert_eq!(
        state.work_db.open_conflict_revisions_of_ended_attempts(&id).unwrap(),
        vec![revision_id.clone()]
    );

    // Retrying the parked conflict-fix revision must not raise a spurious
    // "Merge anyway?" confirmation naming that very revision.
    assert_accepted(press_merge(&state, &id).await);

    let attempts_after = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&id), None)
        .unwrap();
    assert_eq!(attempts_after.len(), 1, "retry reopens the parked attempt");
    assert_eq!(attempts_after[0].id, attempts_before[0].id);
    assert_eq!(attempts_after[0].status, "pending");
    assert_eq!(
        attempts_after[0].revision_task_id.as_deref(),
        Some(revision_id.as_str())
    );
    assert!(
        state
            .work_db
            .open_conflict_revisions_of_ended_attempts(&id)
            .unwrap()
            .is_empty(),
        "the reopened attempt is live again"
    );

    let resumed = revision_task(&state, &revision_id);
    assert_ne!(
        resumed.blocked_reason.as_deref(),
        Some("spawning_attempt_retired_unsuccessfully")
    );
    assert!(
        matches!(resumed.status, TaskStatus::Todo | TaskStatus::Active),
        "parked revision is dispatchable again, got {:?}",
        resumed.status
    );
    let executions = state.work_db.list_executions(Some(&revision_id)).unwrap();
    assert!(
        executions.iter().any(|execution| {
            matches!(
                execution.status,
                ExecutionStatus::Ready | ExecutionStatus::Running | ExecutionStatus::Claimed
            )
        }),
        "retry must mint or reuse a live execution, got {executions:?}"
    );

    let task = chore(&state, &id);
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
}

fn live_conflict_revision(state: &ServerState, product_id: &str, work_item_id: &str, pr: &str, block: bool) -> String {
    if block {
        state
            .work_db
            .mark_chore_blocked_merge_conflict(work_item_id, pr)
            .unwrap();
    }
    let attempt = state
        .work_db
        .insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product_id.to_owned())
                .work_item_id(work_item_id.to_owned())
                .pr_url(pr)
                .pr_number(2150)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-1")
                .head_sha_before("head-1")
                .build(),
        )
        .unwrap()
        .expect("fresh attempt");
    let revision = create_test_chore_manual(&state.work_db, product_id.to_owned(), "live conflict revision").id;
    state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(revision.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .set_conflict_resolution_revision_task_id(&attempt.id, &revision)
        .unwrap();
    assert!(state.work_db.has_live_conflict_revision_for_pr(pr).unwrap());
    revision
}

/// A live or queued conflict revision already owns resolution: pressing Merge
/// attaches the request to it and starts no second one.
#[tokio::test]
async fn a_press_while_a_conflict_revision_is_live_does_not_duplicate_it() {
    let server = MockServer::start().await;
    let executor = Arc::new(FakeDirectMergeExecutor::failing(MergeFailure::Conflict));
    let (state, _temp) = state_with(Some(executor), conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "live-revision-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2150";
    let id = in_review_chore(&state.work_db, &product.id, "live-resolution-chore", pr);
    let revision = live_conflict_revision(&state, &product.id, &id, pr, true);
    // The card is back in review while the revision runs (the watcher re-arms it).
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let attempts_before = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&id), None)
        .unwrap();

    assert_resolving(press_merge(&state, &id).await);

    let attempts_after = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&id), None)
        .unwrap();
    assert_eq!(attempts_after.len(), attempts_before.len(), "no duplicate attempt");
    assert_eq!(attempts_after[0].revision_task_id.as_deref(), Some(revision.as_str()));
    assert!(state.work_db.has_live_conflict_revision_for_pr(pr).unwrap());
    let task = chore(&state, &id);
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
}

/// A card already blocked on a merge conflict is not "not in review": the
/// press keeps the request standing and makes sure resolution is running,
/// whether or not a resolution already exists.
#[tokio::test]
async fn a_press_on_a_card_blocked_on_a_merge_conflict_starts_or_joins_resolution() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "blocked-conflict-product",
        Some("git@github.com:brianduff/flunge.git"),
    );

    // No resolution yet.
    let bare_pr = "https://github.com/brianduff/flunge/pull/2151";
    let bare = in_review_chore(&state.work_db, &product.id, "blocked-bare", bare_pr);
    state.work_db.mark_chore_blocked_merge_conflict(&bare, bare_pr).unwrap();
    assert_accepted(press_merge(&state, &bare).await);
    let task = chore(&state, &bare);
    assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(task.merge_intent.is_some_and(|intent| intent.is_active()));

    // A live resolution exists: the request joins it.
    let live_pr = "https://github.com/brianduff/flunge/pull/2150";
    let live = in_review_chore(&state.work_db, &product.id, "blocked-live", live_pr);
    let revision = live_conflict_revision(&state, &product.id, &live, live_pr, true);
    let before = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&live), None)
        .unwrap();
    assert_accepted(press_merge(&state, &live).await);
    let after = state
        .work_db
        .list_conflict_resolutions(None, &[], Some(&live), None)
        .unwrap();
    assert_eq!(after.len(), before.len(), "no duplicate attempt");
    assert_eq!(after[0].revision_task_id.as_deref(), Some(revision.as_str()));
    assert!(
        chore(&state, &live)
            .merge_intent
            .is_some_and(|intent| intent.is_active())
    );
}

/// Trunk can refuse the first submission because the PR conflicts. That is
/// not an error: the intent is parked for the conflict lane, the request
/// stands, and the card shows the resolving position.
#[tokio::test]
async fn a_trunk_submission_refused_over_a_conflict_is_handed_to_resolution() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(422).set_body_string("pull request has merge conflicts"))
        .mount(&server)
        .await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let pr = "https://github.com/brianduff/flunge/pull/2152";
    let (_, id) = seed_trunk_queue_chore(&state.work_db, "trunk-first-conflict", pr);

    assert_accepted(press_merge(&state, &id).await);

    assert!(
        trunk_state_eventually(
            &state,
            &id,
            boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT
        )
        .await,
        "the refused submission is kept as a parked Trunk continuation"
    );
    assert!(
        loop_until(|| !state
            .work_db
            .list_conflict_resolutions(None, &[], Some(&id), None)
            .unwrap()
            .is_empty())
        .await,
        "the conflict lane is asked for a resolution"
    );
    assert!(chore(&state, &id).merge_intent.is_some_and(|intent| intent.is_active()));
}

/// GitHub's typed conflict refusal after the card has left Review cannot
/// start resolution. The person sees the same save-failed message as a
/// waiting request that could not be recorded.
#[tokio::test]
async fn a_conflict_refusal_after_the_card_leaves_review_does_not_show_the_typed_banner() {
    struct LeaveReviewThenConflict {
        work_db: std::sync::Mutex<Option<Arc<WorkDb>>>,
        work_item_id: std::sync::Mutex<Option<String>>,
    }

    #[async_trait]
    impl boss_engine_runtime::merge_when_ready::DirectMergeExecutor for LeaveReviewThenConflict {
        async fn execute(&self, _: &str) -> anyhow::Result<boss_engine_runtime::merge_when_ready::DirectMergeSuccess> {
            let work_db = self.work_db.lock().unwrap().clone().expect("work_db");
            let work_item_id = self.work_item_id.lock().unwrap().clone().expect("work_item_id");
            work_db
                .update_work_item(
                    &work_item_id,
                    WorkItemPatch {
                        status: Some("todo".into()),
                        ..WorkItemPatch::default()
                    },
                )
                .unwrap();
            Err(MergeFailure::Conflict.into())
        }

        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let server = MockServer::start().await;
    let executor = Arc::new(LeaveReviewThenConflict {
        work_db: std::sync::Mutex::new(None),
        work_item_id: std::sync::Mutex::new(None),
    });
    let (state, _temp) = state_with(Some(executor.clone()), None, trunk_client_for(server.uri()));
    *executor.work_db.lock().unwrap() = Some(state.work_db.clone());
    let product = create_test_product_with_repo(
        &state.work_db,
        "handoff-failed-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2160";
    let id = in_review_chore(&state.work_db, &product.id, "left-review-chore", pr);
    *executor.work_item_id.lock().unwrap() = Some(id.clone());

    match press_merge(&state, &id).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, super::super::MERGE_REQUEST_SAVE_FAILED);
            assert_plain_merge_message(&message);
            assert!(
                !message.to_lowercase().contains("resolve the pr conflicts"),
                "typed conflict banner must not reach the person: {message}"
            );
        }
        other => panic!("a failed conflict handoff must refuse without the typed banner, got {other:?}"),
    }
    let task = chore(&state, &id);
    assert_ne!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(task.merge_intent.is_none());
}

/// A Merge press on a card already blocked on a merge conflict still refuses
/// in plain language when the card can no longer enter the resolving state.
#[tokio::test]
async fn a_blocked_conflict_handoff_failure_is_plain_language() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "blocked-handoff-failed-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/2161";
    let id = in_review_chore(&state.work_db, &product.id, "blocked-ineligible", pr);
    state.work_db.mark_chore_blocked_merge_conflict(&id, pr).unwrap();
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("todo".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();
    handle_blocked_conflict_merge(
        &state,
        &state.work_db,
        &sink,
        "req-1",
        (&product.id, id.clone(), pr.to_owned()),
        boss_engine_runtime::merge_mechanism::MergeMechanism::Direct,
        &[],
    )
    .await;
    match tokio::time::timeout(Duration::from_secs(15), sink.next())
        .await
        .expect("the press must be answered")
        .expect("a response should be enqueued")
        .payload
    {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, super::super::MERGE_REQUEST_SAVE_FAILED);
            assert_plain_merge_message(&message);
            assert!(!message.contains("merge_when_ready:"));
        }
        other => panic!("a failed blocked-conflict handoff must refuse in plain language, got {other:?}"),
    }
    assert_ne!(
        chore(&state, &id).merge_queue_state.as_deref(),
        Some("resolving_conflicts")
    );
}

struct PanickingMergeProbe;

#[async_trait]
impl MergeProbe for PanickingMergeProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        panic!("full CommandMergeProbe must never block conflict-merge recording on {pr_url}");
    }
}

struct PanickingDirectMergeExecutor;

#[async_trait]
impl boss_engine_runtime::merge_when_ready::DirectMergeExecutor for PanickingDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<boss_engine_runtime::merge_when_ready::DirectMergeSuccess> {
        panic!("known-conflicting PR merge click must not invoke gh pr merge on {pr_url}");
    }

    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct ObservedConflictExecutor {
    head_sha: &'static str,
    base_branch: &'static str,
}

#[async_trait]
impl boss_engine_runtime::merge_when_ready::DirectMergeExecutor for ObservedConflictExecutor {
    async fn execute(&self, _: &str) -> anyhow::Result<boss_engine_runtime::merge_when_ready::DirectMergeSuccess> {
        Err(anyhow::Error::new(MergeFailure::Conflict).context(
            boss_engine_runtime::merge_when_ready::MergeConflictObserved {
                head_sha: self.head_sha.to_owned(),
                base_ref_name: Some(self.base_branch.to_owned()),
            },
        ))
    }

    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Reproduces `spinyfin/mono#4027`: an older `"Review before merging"` block
/// (`needs_review` or an active `awaiting_owner_decision` hold with an open
/// decision chore from an earlier head `72498e1e`) is present on the work item,
/// a later revision pushed `a73b10d5`, and the PR now conflicts again. Clicking
/// Merge must immediately record `accepted`, retire any old decision chore,
/// clear the stale block, and start conflict resolution without invoking
/// `gh pr merge` or the multi-subprocess `MergeProbe`.
#[tokio::test]
async fn merge_click_on_conflicting_pr_with_old_review_block_immediately_records_intent_and_starts_resolution() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(
        Some(Arc::new(PanickingDirectMergeExecutor)),
        Some(Arc::new(PanickingMergeProbe)),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "mono-4027-sequence",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let pr = "https://github.com/spinyfin/mono/pull/4027";
    let id = in_review_chore(&state.work_db, &product.id, "fix-merge-click", pr);

    // 1. Earlier intent approved at `e0049071` was held on `72498e1e` by repair review.
    let old_intent = state.work_db.record_merge_intent(&id, pr, Some("e0049071")).unwrap();
    state
        .work_db
        .hold_merge_intent_after_review(&old_intent.id, "72498e1e", "removed two assertions")
        .unwrap();
    let tree_before = state.work_db.get_work_tree(&product.id).unwrap();
    assert_eq!(
        tree_before
            .chores
            .iter()
            .filter(
                |c| boss_work_db::merge_intent_decision::is_merge_intent_decision_item(c)
                    && c.status == TaskStatus::Blocked
            )
            .count(),
        1,
        "repair review hold must have raised an open decision chore"
    );

    // 2. Later revision pushed `a73b10d5`, and the PR now conflicts with `main`.
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "mono_4027_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("a73b10d5"),
                ..Default::default()
            },
        )
        .unwrap();
    let before_click = chore(&state, &id);
    assert_eq!(
        before_click.merge_blocking_state.as_ref().map(|b| b.kind.as_str()),
        Some("resolving_conflict"),
        "old 72498e1e review block must not survive onto a73b10d5"
    );

    let mut reconcile = state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    // 3. Owner clicks Merge on the conflicting PR -> immediately records intent & starts resolution!
    assert_resolving(press_merge(&state, &id).await);

    match reconcile.recv().await {
        Some(boss_event_bus::Event::PrReconcileRequested { pr_url }) => assert_eq!(pr_url, pr),
        other => panic!("expected PrReconcileRequested wake, got {other:?}"),
    }
    let after_click = chore(&state, &id);
    assert_eq!(after_click.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    let active = after_click
        .merge_intent
        .as_ref()
        .expect("fresh merge intent must be recorded immediately");
    assert!(active.is_active());
    assert_ne!(active.id, old_intent.id);
    assert_eq!(active.approved_head_sha.as_deref(), Some("a73b10d5"));

    let tree_after = state.work_db.get_work_tree(&product.id).unwrap();
    assert_eq!(
        tree_after
            .chores
            .iter()
            .filter(
                |c| boss_work_db::merge_intent_decision::is_merge_intent_decision_item(c)
                    && c.status == TaskStatus::Blocked
            )
            .count(),
        0,
        "any open merge-intent decision chore must be retired on fresh Merge click"
    );
}

/// Reproduces a legacy merge block decided at an older head: an ended
/// `needs_review`/`no_decision` row decided at `72498e1e` (older than the
/// current head `a73b10d5`). Verifies that the legacy block is present on
/// `72498e1e`, clears when the head moves to `a73b10d5` (before any conflict),
/// and clicking Merge on the conflicting head immediately records a fresh
/// intent and starts conflict resolution.
#[tokio::test]
async fn merge_click_on_conflicting_pr_with_legacy_no_decision_block_clears_block_and_starts_resolution() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(
        Some(Arc::new(PanickingDirectMergeExecutor)),
        Some(Arc::new(PanickingMergeProbe)),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "mono-4027-legacy-no-decision",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let pr = "https://github.com/spinyfin/mono/pull/4027";
    let id = in_review_chore(&state.work_db, &product.id, "fix-merge-click-legacy", pr);

    // 1. Seed the legacy row decided at an older head: ended needs_review/no_decision on `72498e1e`.
    let old_intent = state.work_db.record_merge_intent(&id, pr, Some("e0049071")).unwrap();
    state
        .work_db
        .end_merge_intent(
            &old_intent.id,
            &boss_work_db::MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review before merging: removed two assertions".to_owned()),
                decided_head_sha: Some("72498e1e".to_owned()),
            },
        )
        .unwrap();

    // Verify the legacy block is actually projected on its decided head `72498e1e`.
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "mono_4027_legacy_same_head",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("72498e1e"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        chore(&state, &id)
            .merge_blocking_state
            .as_ref()
            .map(|b| b.kind.as_str()),
        Some("merge_blocked"),
        "legacy needs_review/no_decision row must block on its decided head 72498e1e"
    );

    // 2. Later revision pushes `a73b10d5`: the old review block must clear even
    //    while the PR is mergeable (not masked by a conflict).
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "mono_4027_legacy_moved_head",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("a73b10d5"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        chore(&state, &id).merge_blocking_state,
        None,
        "legacy needs_review/no_decision block from 72498e1e must clear on new head a73b10d5"
    );

    // 3. The PR now conflicts on `a73b10d5`, and the owner clicks Merge.
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "mono_4027_legacy_conflicting",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("a73b10d5"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        chore(&state, &id)
            .merge_blocking_state
            .as_ref()
            .map(|b| b.kind.as_str()),
        Some("conflict")
    );

    assert_resolving(press_merge(&state, &id).await);
    let after_click = chore(&state, &id);
    assert_eq!(after_click.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    let active = after_click
        .merge_intent
        .as_ref()
        .expect("fresh merge intent must be recorded immediately");
    assert!(active.is_active());
    assert_ne!(active.id, old_intent.id);
    assert_eq!(active.approved_head_sha.as_deref(), Some("a73b10d5"));
}

/// Even when `pr_mergeable_state` was not yet polled as `"conflicting"` in SQLite
/// (and an ended `needs_review` block is still on the card for the current head),
/// a live conflict discovered by `DirectMergeExecutor` immediately records the
/// probed `head_sha` and `base_branch` without calling the heavy `MergeProbe`.
#[tokio::test]
async fn live_conflict_with_existing_review_block_records_probed_head_and_base_without_merge_probe() {
    let server = MockServer::start().await;
    let executor = Arc::new(ObservedConflictExecutor {
        head_sha: "a73b10d5",
        base_branch: "release",
    });
    let (state, _temp) = state_with(
        Some(executor),
        Some(Arc::new(PanickingMergeProbe)),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "live-conflict-old-block",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let pr = "https://github.com/spinyfin/mono/pull/4028";
    let id = in_review_chore(&state.work_db, &product.id, "live-conflict-chore", pr);
    let prior = state.work_db.record_merge_intent(&id, pr, Some("72498e1e")).unwrap();
    state
        .work_db
        .end_merge_intent(
            &prior.id,
            &boss_work_db::MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_OWNER_DECLINED,
                detail: Some("Review before merging: prior head declined.".to_owned()),
                decided_head_sha: Some("72498e1e".to_owned()),
            },
        )
        .unwrap();

    assert_resolving(press_merge(&state, &id).await);

    let after = chore(&state, &id);
    assert_eq!(after.merge_queue_state.as_deref(), Some("resolving_conflicts"));
    assert!(
        after
            .merge_queue_detail
            .as_deref()
            .is_some_and(|d| d.contains("Resolving conflicts with release")),
        "probed baseRefName must be used directly without calling MergeProbe: {:?}",
        after.merge_queue_detail
    );
    let active = after.merge_intent.expect("standing request recorded");
    assert!(active.is_active());
    assert_eq!(active.approved_head_sha.as_deref(), Some("a73b10d5"));
}

/// Genuine blocks preventing merging surface a specific plain-language reason on
/// the card instead of entering conflict resolution or showing a conflict banner.
#[tokio::test]
async fn merge_click_with_genuine_block_surfaces_specific_reason_instead_of_conflict_banner() {
    let server = MockServer::start().await;
    let (state, temp) = state_with(
        Some(Arc::new(PanickingDirectMergeExecutor)),
        Some(Arc::new(PanickingMergeProbe)),
        trunk_client_for(server.uri()),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "genuine-blocks-product",
        Some("git@github.com:spinyfin/mono.git"),
    );

    // 1. Parked conflicting PR -> refuses naming park.
    let parked_pr = "https://github.com/spinyfin/mono/pull/4101";
    let parked_id = in_review_chore(&state.work_db, &product.id, "parked-conflict", parked_pr);
    state
        .work_db
        .update_task_pr_poll_state(
            &parked_id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("head-1"),
                ..Default::default()
            },
        )
        .unwrap();
    state
        .work_db
        .park_work_item_as_actor(&parked_id, true, Some("hold"), "human")
        .unwrap();
    match press_merge(&state, &parked_id).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "Unpark this item before merging.");
        }
        other => panic!("expected WorkError naming park, got {other:?}"),
    }
    assert!(chore(&state, &parked_id).merge_intent.is_none());

    // 2. Reviewer requested changes on a conflicting PR -> refuses naming review changes.
    let changes_pr = "https://github.com/spinyfin/mono/pull/4102";
    let changes_id = in_review_chore(&state.work_db, &product.id, "changes-requested", changes_pr);
    state
        .work_db
        .update_task_pr_poll_state(
            &changes_id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "changes_requested",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("head-2"),
                ..Default::default()
            },
        )
        .unwrap();
    match press_merge(&state, &changes_id).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "Address the requested review changes before merging.");
        }
        other => panic!("expected WorkError naming requested changes, got {other:?}"),
    }
    assert!(chore(&state, &changes_id).merge_intent.is_none());

    // 3. Automatic PR repairs disabled on a conflicting PR -> refuses naming disabled repairs.
    let maint_off_product = create_test_product_with_repo(
        &state.work_db,
        "maint-off-product",
        Some("git@github.com:spinyfin/mono.git"),
    );
    rusqlite::Connection::open(temp.path().join("state.db"))
        .unwrap()
        .execute(
            "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
            [&maint_off_product.id],
        )
        .unwrap();
    let maint_pr = "https://github.com/spinyfin/mono/pull/4103";
    let maint_id = in_review_chore(&state.work_db, &maint_off_product.id, "maint-off", maint_pr);
    state
        .work_db
        .update_task_pr_poll_state(
            &maint_id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some("head-3"),
                ..Default::default()
            },
        )
        .unwrap();
    match press_merge(&state, &maint_id).await {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("Automatic PR repairs are turned off"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected WorkError naming disabled PR repairs, got {other:?}"),
    }
    assert_ne!(
        chore(&state, &maint_id).merge_queue_state.as_deref(),
        Some("resolving_conflicts")
    );

    // 4. Non-conflicting parked PR -> refuses naming park without arming a merge.
    let parked_clean_pr = "https://github.com/spinyfin/mono/pull/4104";
    let parked_clean_id = in_review_chore(&state.work_db, &product.id, "parked-clean", parked_clean_pr);
    state
        .work_db
        .update_task_pr_poll_state(
            &parked_clean_id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-4"),
                ..Default::default()
            },
        )
        .unwrap();
    state
        .work_db
        .park_work_item_as_actor(&parked_clean_id, true, Some("hold"), "human")
        .unwrap();
    match press_merge(&state, &parked_clean_id).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "Unpark this item before merging.");
        }
        other => panic!("expected WorkError naming park for non-conflicting PR, got {other:?}"),
    }
    assert!(chore(&state, &parked_clean_id).merge_intent.is_none());

    // 5. Non-conflicting PR with changes_requested -> refuses naming review changes without arming a merge.
    let changes_clean_pr = "https://github.com/spinyfin/mono/pull/4105";
    let changes_clean_id = in_review_chore(&state.work_db, &product.id, "changes-clean", changes_clean_pr);
    state
        .work_db
        .update_task_pr_poll_state(
            &changes_clean_id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "changes_requested",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-5"),
                ..Default::default()
            },
        )
        .unwrap();
    match press_merge(&state, &changes_clean_id).await {
        FrontendEvent::WorkError { message } => {
            assert_eq!(message, "Address the requested review changes before merging.");
        }
        other => panic!("expected WorkError naming requested changes for non-conflicting PR, got {other:?}"),
    }
    assert!(chore(&state, &changes_clean_id).merge_intent.is_none());
}

/// Pressing Merge on an ineligible status (e.g. `active` or `blocked: review_feedback`)
/// must be refused as not ready for review even when `pr_mergeable_state == "conflicting"`.
#[tokio::test]
async fn conflicting_pr_in_ineligible_status_is_refused() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "ineligible-conflict-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/4280";
    let id = in_review_chore(&state.work_db, &product.id, "active-conflicting", pr);
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("active".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    state
        .work_db
        .update_task_pr_poll_state(
            &id,
            boss_work_db::PrPollStateInput {
                caller: "ineligible_conflict_test",
                pr_mergeable_state: "conflicting",
                ..Default::default()
            },
        )
        .unwrap();

    match press_merge(&state, &id).await {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("not ready for review"),
                "expected not-ready refusal, got: {message}"
            );
        }
        other => panic!("active card with conflicting PR must be refused, got {other:?}"),
    }

    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some("review_feedback".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    match press_merge(&state, &id).await {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("open review findings") || message.contains("not ready for review"),
                "expected refusal for review_feedback block, got: {message}"
            );
        }
        other => panic!("review_feedback-blocked card with conflicting PR must be refused, got {other:?}"),
    }
}

/// Another open non-conflict revision still requires merge confirmation even
/// when the parked conflict-fix revision itself is excluded.
#[tokio::test]
async fn retry_excludes_parked_conflict_revision_but_still_confirms_other_open_revisions() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "confirm-other-rev-product",
        Some("git@github.com:brianduff/flunge.git"),
    );
    let pr = "https://github.com/brianduff/flunge/pull/4281";
    let id = in_review_chore(&state.work_db, &product.id, "confirm-other-rev", pr);
    let conflict_rev = parked_failed_conflict_revision(&state, &product.id, &id, pr);
    let other_rev = state
        .work_db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Address review feedback")
                .force_duplicate(true)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();

    match press_merge(&state, &id).await {
        FrontendEvent::MergeConfirmationRequired { revisions, .. } => {
            assert_eq!(revisions.len(), 1, "only the non-conflict revision should be listed");
            assert_eq!(revisions[0].id, other_rev.id);
            assert!(
                revisions.iter().all(|r| r.id != conflict_rev),
                "the retried conflict-fix revision must be excluded"
            );
        }
        other => panic!("expected MergeConfirmationRequired for other open revision, got {other:?}"),
    }
}

/// Churn-stopped (no revision), closed-revision failed, and lockfile-regeneration-failed
/// attempts all waive the terminal attempt via human churn reset on merge press so the
/// watcher inserts a fresh attempt on the same head.
#[tokio::test]
async fn retry_resets_churn_guard_for_churn_stopped_and_no_open_revision_attempts() {
    let server = MockServer::start().await;
    let (state, _temp) = state_with(None, conflicting_probe(), trunk_client_for(server.uri()));
    let product = create_test_product_with_repo(
        &state.work_db,
        "churn-retry-product",
        Some("git@github.com:brianduff/flunge.git"),
    );

    // 1. Churn-stopped attempt (abandoned with CHURN_GUARD_REASON, no revision).
    let pr_churn = "https://github.com/brianduff/flunge/pull/4282";
    let id_churn = in_review_chore(&state.work_db, &product.id, "churn-stopped", pr_churn);
    state
        .work_db
        .mark_chore_blocked_merge_conflict(&id_churn, pr_churn)
        .unwrap();
    let churn_attempt = state
        .work_db
        .insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product.id.clone())
                .work_item_id(id_churn.clone())
                .pr_url(pr_churn)
                .pr_number(4282)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-sha")
                .head_sha_before("head-after-fix")
                .build(),
        )
        .unwrap()
        .expect("churn-stopped attempt");
    state
        .work_db
        .mark_conflict_resolution_abandoned(&churn_attempt.id, boss_work_db::CHURN_GUARD_REASON)
        .unwrap();
    assert!(
        !state
            .work_db
            .is_conflict_attempt_waived_by_human_resume(&churn_attempt.id)
            .unwrap()
    );

    assert_accepted(press_merge(&state, &id_churn).await);
    assert!(
        state
            .work_db
            .is_conflict_attempt_waived_by_human_resume(&churn_attempt.id)
            .unwrap(),
        "merge press must record human churn reset for churn-stopped attempt"
    );
    let probe = conflicting_probe().unwrap().probe(pr_churn).await.unwrap();
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: id_churn.clone(),
        product_id: product.id.clone(),
        pr_url: pr_churn.to_owned(),
    };
    assert!(
        boss_engine_runtime::conflict_watch::on_conflict_detected(
            &state.work_db,
            state.publisher.as_ref(),
            None,
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            &candidate,
            &probe,
        )
        .await,
        "watcher must start a fresh attempt after human retry of churn-stopped conflict"
    );

    // 2. Lockfile regeneration failed (no revision, same head).
    let pr_lock = "https://github.com/brianduff/flunge/pull/4283";
    let id_lock = in_review_chore(&state.work_db, &product.id, "lockfile-failed", pr_lock);
    state
        .work_db
        .mark_chore_blocked_merge_conflict(&id_lock, pr_lock)
        .unwrap();
    let lock_attempt = state
        .work_db
        .insert_conflict_resolution(
            boss_work_db::ConflictResolutionInsertInput::builder()
                .product_id(product.id.clone())
                .work_item_id(id_lock.clone())
                .pr_url(pr_lock)
                .pr_number(4283)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base-sha")
                .head_sha_before("head-after-fix")
                .build(),
        )
        .unwrap()
        .expect("lockfile attempt");
    state
        .work_db
        .mark_conflict_resolution_failed(&lock_attempt.id, "lockfile_regeneration_failed: Cargo.lock")
        .unwrap();

    assert_accepted(press_merge(&state, &id_lock).await);
    assert!(
        state
            .work_db
            .is_conflict_attempt_waived_by_human_resume(&lock_attempt.id)
            .unwrap(),
        "merge press must waive lockfile_regeneration_failed attempt"
    );
    let probe_lock = conflicting_probe().unwrap().probe(pr_lock).await.unwrap();
    let candidate_lock = boss_work_db::PendingMergeCheck {
        work_item_id: id_lock.clone(),
        product_id: product.id.clone(),
        pr_url: pr_lock.to_owned(),
    };
    assert!(
        boss_engine_runtime::conflict_watch::on_conflict_detected(
            &state.work_db,
            state.publisher.as_ref(),
            None,
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            &candidate_lock,
            &probe_lock,
        )
        .await,
        "watcher must start a fresh attempt after human retry of lockfile_regeneration_failed on the same head"
    );

    // 3. Failed attempt whose revision was closed (no open revision).
    let pr_closed = "https://github.com/brianduff/flunge/pull/4284";
    let id_closed = in_review_chore(&state.work_db, &product.id, "closed-rev-failed", pr_closed);
    let closed_rev = parked_failed_conflict_revision(&state, &product.id, &id_closed, pr_closed);
    state
        .work_db
        .update_work_item(
            &closed_rev,
            WorkItemPatch {
                status: Some("done".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let closed_attempt = state
        .work_db
        .latest_actionable_conflict_resolution(&id_closed)
        .unwrap()
        .expect("failed attempt");
    assert_accepted(press_merge(&state, &id_closed).await);
    assert!(
        state
            .work_db
            .is_conflict_attempt_waived_by_human_resume(&closed_attempt.id)
            .unwrap(),
        "merge press must waive failed attempt whose revision was closed"
    );
}

mod continuation;
