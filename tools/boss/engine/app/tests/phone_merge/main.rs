//! Phone merge integration tests against the app test-support API.
mod pending_work;
use boss_client_auth::RedeemInviteInput;
use boss_client_grpc::{BoardWriteCaller, ClientMergeWhenReadyRequest};
use boss_client_grpc::{ClientMergeOutcome, ClientMergeRefusalReason};
use boss_engine_app_fixtures::{
    ServerStateOverrides, SessionSinkFixtureExt, TestBoardRuntime, TestServer, make_session_sink,
    test_server_state_with_overrides,
};
use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeFailure};
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_feature_flags::CLIENT_MERGE_WHEN_READY_FLAG;
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_work_db::{
    CreateRevisionInput, FakePrStateChecker, PrOpenState, PrPollStateInput, TrunkMergeIntentInsertInput,
    WorkDbTestCreators, WorkItemPatch,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

enum ScriptedDirectReply {
    Success(String),
    Failure(MergeFailure),
}

#[derive(Default)]
struct ScriptedDirectMergeExecutor {
    calls: StdMutex<Vec<(String, Option<String>)>>,
    next_reply: StdMutex<Option<ScriptedDirectReply>>,
    hold_gate: Option<Arc<tokio::sync::Notify>>,
    entered: Option<Arc<tokio::sync::Notify>>,
}

impl ScriptedDirectMergeExecutor {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn set_next_success(&self, head: &str) {
        *self.next_reply.lock().unwrap() = Some(ScriptedDirectReply::Success(head.to_owned()));
    }

    fn set_next_failure(&self, failure: MergeFailure) {
        *self.next_reply.lock().unwrap() = Some(ScriptedDirectReply::Failure(failure));
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn take_calls(&self) -> Vec<(String, Option<String>)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl DirectMergeExecutor for ScriptedDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<DirectMergeSuccess> {
        self.execute_matching_head(pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<DirectMergeSuccess> {
        self.calls
            .lock()
            .unwrap()
            .push((pr_url.to_owned(), expected_head_sha.map(str::to_owned)));
        if let Some(entered) = &self.entered {
            entered.notify_one();
        }
        if let Some(gate) = &self.hold_gate {
            gate.notified().await;
        }
        let scripted = self.next_reply.lock().unwrap().take();
        match scripted {
            Some(ScriptedDirectReply::Success(head_sha)) => Ok(DirectMergeSuccess { head_sha }),
            Some(ScriptedDirectReply::Failure(failure)) => Err(failure.into()),
            None => Ok(DirectMergeSuccess {
                head_sha: expected_head_sha.unwrap_or("sha-default").to_owned(),
            }),
        }
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn setup_runtime_with_executor(
    executor: Arc<ScriptedDirectMergeExecutor>,
) -> (TestServer, Arc<TestBoardRuntime>, tempfile::TempDir) {
    let (state, dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .direct_merge_executor(executor)
            .merge_probe(Arc::new(PhoneHeadProbe {
                head: Some("sha-repair"),
            }))
            .build(),
    );
    let runtime = Arc::new(state.board_runtime());
    (state, runtime, dir)
}

fn pair_ios_caller(runtime: &TestBoardRuntime) -> BoardWriteCaller {
    let invite = runtime.auth.create_invite("Test iPhone", 1_700_000_000).unwrap();
    let redeemed = runtime
        .auth
        .redeem_invite(
            &RedeemInviteInput::builder()
                .invite_secret(invite.secret)
                .device_name("Test iPhone")
                .platform("ios")
                .client_version("1.0.0")
                .build(),
            1_700_000_001,
        )
        .unwrap();
    let boss_client_auth::RedeemInviteResult::Redeemed { device, .. } = redeemed else {
        panic!("expected redeemed device");
    };
    BoardWriteCaller::PairedDevice {
        device_id: device.device_id,
    }
}

fn seed_ready_chore(db: &boss_work_db::WorkDb, product_id: &str, pr_num: u32, head_sha: Option<&str>) -> String {
    let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_num}");
    let chore = create_test_chore_manual(db, product_id.to_owned(), format!("Ready chore {pr_num}"));
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url),
            ..Default::default()
        },
    )
    .unwrap();
    if let Some(sha) = head_sha {
        db.update_task_pr_poll_state(
            &chore.id,
            PrPollStateInput {
                caller: "phone_merge_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(sha),
                ..Default::default()
            },
        )
        .unwrap();
    }
    chore.id
}

async fn mac_merge(state: &TestServer, work_item_id: &str) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = state.dispatch_ctx(&sink, "mac-session", "mac-req-1");
    boss_engine_app::app::test_api::review::handle_merge_when_ready(
        ctx,
        FrontendRequest::MergeWhenReady {
            work_item_id: work_item_id.to_owned(),
            confirmed_revisions: Vec::new(),
            design_plan_consent: None,
        },
    )
    .await;
    sink.next().await.expect("Mac merge handler must reply").payload
}

/// Compile-time exhaustive classifier ensuring every non-Unspecified
/// `ClientMergeRefusalReason` variant is named and verified.
fn refusal_bucket(reason: ClientMergeRefusalReason) -> Option<&'static str> {
    match reason {
        ClientMergeRefusalReason::Unspecified => None,
        ClientMergeRefusalReason::HeadChanged => Some("head_changed"),
        ClientMergeRefusalReason::HeadUnknown => Some("head_unknown"),
        ClientMergeRefusalReason::NoPullRequest => Some("no_pull_request"),
        ClientMergeRefusalReason::NotInReview => Some("not_in_review"),
        ClientMergeRefusalReason::Parked => Some("parked"),
        ClientMergeRefusalReason::ChangesRequested => Some("changes_requested"),
        ClientMergeRefusalReason::ReviewFindings => Some("review_findings"),
        ClientMergeRefusalReason::OpenQuestion => Some("open_question"),
        ClientMergeRefusalReason::DeletionSignoff => Some("deletion_signoff"),
        ClientMergeRefusalReason::PrerequisitePending => Some("prerequisite_pending"),
        ClientMergeRefusalReason::ChecksFailing => Some("checks_failing"),
        ClientMergeRefusalReason::OpenRevisions => Some("open_revisions"),
        ClientMergeRefusalReason::PlanApprovalRequired => Some("plan_approval_required"),
        ClientMergeRefusalReason::ConflictMaintenanceDisabled => Some("conflict_maintenance_disabled"),
        ClientMergeRefusalReason::PrClosed => Some("pr_closed"),
        ClientMergeRefusalReason::QueueWithdrawalPending => Some("queue_withdrawal_pending"),
        ClientMergeRefusalReason::MergeMechanismUnavailable => Some("merge_mechanism_unavailable"),
        ClientMergeRefusalReason::GithubRefused => Some("github_refused"),
        ClientMergeRefusalReason::RepairInProgress => Some("repair_in_progress"),
    }
}

struct PhoneHeadProbe {
    head: Option<&'static str>,
}

#[async_trait::async_trait]
impl boss_engine_merge_poller::MergeProbe for PhoneHeadProbe {
    async fn probe(&self, pr_url: &str) -> anyhow::Result<boss_engine_merge_poller::PrLifecycleProbe> {
        use boss_engine_merge_poller::{PrLifecycleProbe, PrLifecycleState};
        let head = self.head.ok_or_else(|| anyhow::anyhow!("probe unavailable"))?;
        Ok(PrLifecycleProbe::builder()
            .url(pr_url)
            .state(PrLifecycleState::Open(boss_engine_merge_poller::OpenPrStatus::clean()))
            .head_ref_oid(head)
            .head_ref_name("feature")
            .base_ref_name("main")
            .base_ref_oid("base")
            .review(boss_engine_merge_poller::PrReviewState::Approved { reviewers: Vec::new() })
            .labels(Vec::new())
            .build())
    }
    async fn is_pr_behind_base(
        &self,
        _pr_url: &str,
        _probe: &boss_engine_merge_poller::PrLifecycleProbe,
    ) -> anyhow::Result<bool> {
        Ok(true)
    }
}

mod cases;

mod regressions;
