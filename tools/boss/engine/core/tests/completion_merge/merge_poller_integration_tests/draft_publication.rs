//! Draft PRs the engine publishes, driven through whole poller passes with the
//! engine's sweep host against a recording GitHub.

use super::*;
use boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT;
use boss_engine_pr_publication::PR_TARGET_QUERY;
use boss_engine_runtime::draft_merge_hold::{DraftHoldingMergeExecutor, DraftObserved};
use boss_engine_runtime::feature_flags::FeatureFlagsStore;
use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeFailure, WaitingForChecks};
use boss_github::LeafVerdict;
use boss_github::gh_runner::{GhResponse, GhRunner, GhRunnerError};
use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiChecks, CiCompleteness};
use boss_work_db::TrunkMergeIntentInsertInput;
use serde_json::{Value, json};
use std::sync::Mutex;

const PR: &str = "https://github.com/foo/bar/pull/7";
const HEAD: &str = "delivered-head";

/// GitHub holding one draft on a branch that requires `build`.
#[derive(Default)]
struct DraftGitHub {
    /// Node ids marked ready for review.
    marked_ready: Mutex<Vec<String>>,
}

#[async_trait]
impl GhRunner for DraftGitHub {
    async fn graphql(&self, query: &str, vars: &[(&str, &str)], _: Option<&str>) -> Result<Value, GhRunnerError> {
        if query == PR_TARGET_QUERY {
            return Ok(json!({"data": {"node": {"headRefOid": HEAD, "baseRefName": "main",
                "baseRepository": {"nameWithOwner": "foo/bar"}}}}));
        }
        self.marked_ready.lock().unwrap().push(vars[0].1.to_owned());
        Ok(json!({"data": {"markPullRequestReadyForReview": {"pullRequest": {"isDraft": false}}}}))
    }

    async fn rest_get(&self, path: &str, _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        let body = if path.contains("/rules/") {
            json!([])
        } else {
            json!({"protected": true, "protection": {"required_status_checks":
                {"enforcement_level": "non_admins", "contexts": ["build"]}}})
        };
        Ok(GhResponse { body })
    }

    async fn rest_patch(&self, _: &str, _: &[(&str, &str)], _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        unimplemented!("publication patches nothing")
    }

    async fn rest_post(&self, _: &str, _: &Value, _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        unimplemented!("publication posts nothing")
    }
}

/// Refuses to merge the draft the way the `gh` executor does, and records what
/// it merged once the PR is published.
struct Merges {
    github: Arc<DraftGitHub>,
    merged: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectMergeExecutor for Merges {
    async fn execute(&self, pr_url: &str) -> Result<DirectMergeSuccess> {
        self.execute_matching_head(pr_url, None).await
    }

    async fn execute_matching_head(&self, _: &str, _: Option<&str>) -> Result<DirectMergeSuccess> {
        if self.github.marked_ready.lock().unwrap().is_empty() {
            let draft = DraftObserved {
                head_sha: HEAD.to_owned(),
                head_ref_name: Some("feature".to_owned()),
            };
            return Err(anyhow::Error::new(MergeFailure::Draft).context(draft));
        }
        self.merged.lock().unwrap().push(HEAD.to_owned());
        Ok(DirectMergeSuccess {
            head_sha: HEAD.to_owned(),
        })
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

/// An observation of the PR with its required check passed.
fn observed(draft: bool) -> PrLifecycleProbe {
    let build = CiCheck::builder()
        .name("build")
        .verdict(LeafVerdict::Pass)
        .required(true)
        .role(CheckRole::Ci)
        .build();
    PrLifecycleProbe::builder()
        .url(PR.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .head_ref_oid(HEAD.to_owned())
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .raw_merge_state_status(if draft { "DRAFT" } else { "CLEAN" }.to_owned())
        .is_draft(draft)
        .node_id("PR_node".to_owned())
        .ci_checks(CiChecks {
            checks: vec![build],
            completeness: CiCompleteness::Complete,
            required_status: OpenPrCiStatus::Clean,
        })
        .build()
}

/// An item in review whose PR is a draft the engine opened.
struct Draft {
    db: Arc<WorkDb>,
    work_item_id: String,
    github: Arc<DraftGitHub>,
    merges: Arc<Merges>,
}

impl Draft {
    fn unopened(manual: bool) -> Self {
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap());
        let (_, work_item_id) = make_chore_in_review(&db, "Publish me", PR);
        if manual {
            db.record_draft_pr_created(PR, &work_item_id, true).unwrap();
        }
        let github = Arc::new(DraftGitHub::default());
        let merges = Arc::new(Merges {
            github: github.clone(),
            merged: Mutex::default(),
        });
        Self {
            db,
            work_item_id,
            github,
            merges,
        }
    }

    /// `manual` leaves the draft for a person to publish.
    fn open(manual: bool) -> Self {
        let draft = Self::unopened(false);
        draft
            .db
            .record_draft_pr_created(PR, &draft.work_item_id, manual)
            .unwrap();
        draft
    }

    /// An engine-asked-for draft intent that no poller sweep has adopted yet.
    fn awaiting_adoption(expected_branch: &str) -> Self {
        let draft = Self::unopened(false);
        draft
            .db
            .record_draft_pr_intent_for_execution(&draft.work_item_id, false, None, Some(expected_branch))
            .unwrap();
        draft
    }

    fn host(&self) -> CoreSweepHost {
        core_host()
            .with_merge_executor(self.merges.clone())
            .with_draft_github(self.github.clone())
    }

    /// The merge handler's executor.
    fn merge_button(&self) -> DraftHoldingMergeExecutor {
        self.merge_button_with_branch_gate(true)
    }

    fn merge_button_with_branch_gate(&self, enabled: bool) -> DraftHoldingMergeExecutor {
        DraftHoldingMergeExecutor::new(self.merges.clone(), self.db.clone(), Arc::new(move || enabled))
    }

    async fn poll(&self, host: &CoreSweepHost, draft: bool) {
        let probe = StubProbe::new();
        probe.set_probe(PR, observed(draft));
        let publisher = RecordingPublisher::default();
        run_one_pass(&self.db, probe.as_ref(), &publisher, None, None, Some(host)).await;
    }

    fn marked_ready(&self) -> Vec<String> {
        self.github.marked_ready.lock().unwrap().clone()
    }

    fn merged(&self) -> Vec<String> {
        self.merges.merged.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_merge_asked_of_a_draft_is_carried_out_once_the_sweep_has_published_it() {
    let draft = Draft::open(false);
    let host = draft.host();

    let held = draft.merge_button().execute(PR).await.unwrap_err();
    assert!(
        held.is::<WaitingForChecks>(),
        "the request is kept, not refused: {held:#}"
    );
    draft
        .db
        .record_confirmed_waiting_merge_intent(&draft.work_item_id, PR, HEAD, "press")
        .unwrap();

    draft.poll(&host, true).await;
    assert_eq!(draft.marked_ready(), ["PR_node"]);
    assert!(
        draft.merged().is_empty(),
        "nothing merges while GitHub still reports a draft"
    );

    draft.poll(&host, false).await;
    assert_eq!(draft.merged(), [HEAD]);
    assert_eq!(draft.marked_ready(), ["PR_node"], "publication is not repeated");
}

#[tokio::test]
async fn turning_the_flag_off_still_publishes_a_draft_already_opened() {
    let draft = Draft::open(false);
    let directory = tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG, false)
        .unwrap();
    let host = draft.host().with_feature_flags(flags);
    draft.db.accept_draft_pr_delivery(PR, HEAD, None).unwrap();

    draft.poll(&host, true).await;
    assert_eq!(draft.marked_ready(), ["PR_node"]);
}

#[tokio::test]
async fn a_draft_left_for_a_person_is_neither_published_nor_held_for_merging() {
    let draft = Draft::open(true);

    let refused = draft.merge_button().execute(PR).await.unwrap_err();
    assert!(!refused.is::<WaitingForChecks>());
    assert!(
        matches!(refused.downcast_ref(), Some(MergeFailure::Draft)),
        "{refused:#}"
    );

    draft.db.accept_draft_pr_delivery(PR, HEAD, None).unwrap();
    draft.poll(&draft.host(), true).await;
    assert!(draft.marked_ready().is_empty());
}

#[tokio::test]
async fn publication_hands_a_parked_trunk_merge_request_to_the_queue_poller() {
    let draft = Draft::open(false);
    let intent = draft
        .db
        .insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&draft.work_item_id)
                .pr_url(PR)
                .pr_number(7)
                .repo("foo/bar")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("the first request for this item");
    assert!(draft.db.hold_trunk_intent_for_draft(&intent.id, PR).unwrap());
    draft.db.accept_draft_pr_delivery(PR, HEAD, None).unwrap();

    draft.poll(&draft.host(), true).await;
    let intent = draft
        .db
        .get_active_trunk_merge_intent(&draft.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(intent.last_trunk_state.as_deref(), Some(TRUNK_INTENT_AWAITING_RESUBMIT));
}

#[tokio::test]
async fn a_merge_that_still_reads_a_draft_just_after_publication_keeps_waiting() {
    let draft = Draft::open(false);
    // Production wraps the poller's executor as it does the merge button's.
    let host = draft.host().with_merge_executor(Arc::new(draft.merge_button()));
    draft
        .db
        .record_confirmed_waiting_merge_intent(&draft.work_item_id, PR, HEAD, "press")
        .unwrap();
    draft
        .db
        .record_draft_pr_published(PR, Some(HEAD), "draft_publication_marked_ready")
        .unwrap();

    // The poll shows the PR published, but the merge's own read does not yet.
    draft.poll(&host, false).await;
    assert!(draft.merged().is_empty());

    draft.github.marked_ready.lock().unwrap().push("PR_node".to_owned());
    draft.poll(&host, false).await;
    assert_eq!(draft.merged(), [HEAD], "the request was not paused");
}

#[tokio::test]
async fn a_merge_press_adopts_a_draft_on_the_intent_branch() {
    let draft = Draft::awaiting_adoption("feature");
    let held = draft.merge_button().execute(PR).await.unwrap_err();
    assert!(
        held.is::<WaitingForChecks>(),
        "the request is kept, not refused: {held:#}"
    );
    assert!(draft.db.draft_publication(PR).unwrap().is_some());
}

#[tokio::test]
async fn a_merge_press_does_not_adopt_a_draft_on_another_branch() {
    let draft = Draft::awaiting_adoption("someone/else");
    let err = draft.merge_button().execute(PR).await.unwrap_err();
    assert!(err.is::<MergeFailure>(), "a foreign draft is refused: {err:#}");
    assert_eq!(draft.db.draft_publication(PR).unwrap(), None);
}

#[tokio::test]
async fn branch_gate_off_restores_unconditional_merge_press_adoption() {
    let draft = Draft::awaiting_adoption("someone/else");
    let held = draft
        .merge_button_with_branch_gate(false)
        .execute(PR)
        .await
        .unwrap_err();
    assert!(
        held.is::<WaitingForChecks>(),
        "with the gate off the merge is held for publication: {held:#}"
    );
    assert!(draft.db.draft_publication(PR).unwrap().is_some());
}
