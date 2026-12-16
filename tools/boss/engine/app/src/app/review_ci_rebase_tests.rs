use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use boss_engine_merge_poller::{
    CiProvider, MergeProbe, OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState,
    PrReviewState, RequiredCheckFailure,
};
use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product_with_repo};
use boss_execution_contracts::{CubeClient, CubeRepoHandle, CubeWorkspaceLease, RebaseOutcome};
use boss_feature_flags::ConflictDeferralArm;
use boss_trunk_client::{CallConfig, StaticTokenProvider, TrunkClient};
use boss_work_db::WorkItemPatch;
use tokio::sync::oneshot;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::review::{assert_plain_merge_message, handle_merge_when_ready};
use super::super::*;

struct FakeDirectMergeBehavior {
    ignore_expected_head: bool,
    fail_message: Option<String>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

struct FakeDirectMergeExecutor {
    calls: Mutex<Vec<String>>,
    pinned_heads: Mutex<Vec<Option<String>>>,
    disarms: Mutex<Vec<String>>,
    head_sha: Mutex<String>,
    behavior: Mutex<FakeDirectMergeBehavior>,
}

impl FakeDirectMergeExecutor {
    fn returning(head_sha: impl Into<String>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            pinned_heads: Mutex::new(Vec::new()),
            disarms: Mutex::new(Vec::new()),
            head_sha: Mutex::new(head_sha.into()),
            behavior: Mutex::new(FakeDirectMergeBehavior {
                ignore_expected_head: false,
                fail_message: None,
                gate: None,
            }),
        }
    }

    fn ignoring_expected_head(head_sha: impl Into<String>) -> Self {
        let executor = Self::returning(head_sha);
        executor.behavior.lock().unwrap().ignore_expected_head = true;
        executor
    }

    fn failing_gated(message: impl Into<String>) -> (Arc<Self>, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let executor = Self::returning("unused-head");
        {
            let mut behavior = executor.behavior.lock().unwrap();
            behavior.fail_message = Some(message.into());
            behavior.gate = Some((entered.clone(), release.clone()));
        }
        (Arc::new(executor), entered, release)
    }

    fn succeed_with(&self, head_sha: impl Into<String>) {
        *self.head_sha.lock().unwrap() = head_sha.into();
        let mut behavior = self.behavior.lock().unwrap();
        behavior.fail_message = None;
        behavior.gate = None;
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn pinned_heads(&self) -> Vec<Option<String>> {
        self.pinned_heads.lock().unwrap().clone()
    }

    fn disarms(&self) -> Vec<String> {
        self.disarms.lock().unwrap().clone()
    }
}

#[async_trait]
impl DirectMergeExecutor for FakeDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<DirectMergeSuccess> {
        self.execute_matching_head(pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<DirectMergeSuccess> {
        self.calls.lock().unwrap().push(pr_url.to_owned());
        self.pinned_heads
            .lock()
            .unwrap()
            .push(expected_head_sha.map(str::to_owned));
        let gate = self.behavior.lock().unwrap().gate.clone();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        let (fail_message, ignore_expected_head) = {
            let behavior = self.behavior.lock().unwrap();
            (behavior.fail_message.clone(), behavior.ignore_expected_head)
        };
        if let Some(message) = fail_message {
            anyhow::bail!("{message}");
        }
        let fallback_head = self.head_sha.lock().unwrap().clone();
        let head_sha = if ignore_expected_head {
            fallback_head
        } else {
            expected_head_sha.map(str::to_owned).unwrap_or(fallback_head)
        };
        Ok(DirectMergeSuccess { head_sha })
    }

    async fn disarm(&self, pr_url: &str) -> anyhow::Result<()> {
        self.disarms.lock().unwrap().push(pr_url.to_owned());
        Ok(())
    }
}

struct RebaseCube {
    outcome: Mutex<RebaseOutcome>,
    rebase_calls: AtomicUsize,
    deletion_tripwire: Mutex<Vec<String>>,
    rebase_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

impl RebaseCube {
    fn clean_pushed() -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(
                RebaseOutcome::builder()
                    .clean(true)
                    .pushed(true)
                    .conflicted_files(Vec::new())
                    .linearized_commits(0)
                    .build(),
            ),
            rebase_calls: AtomicUsize::new(0),
            deletion_tripwire: Mutex::new(Vec::new()),
            rebase_gate: None,
        })
    }

    fn clean_pushed_gated() -> (Arc<Self>, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let cube = Arc::new(Self {
            outcome: Mutex::new(
                RebaseOutcome::builder()
                    .clean(true)
                    .pushed(true)
                    .conflicted_files(Vec::new())
                    .linearized_commits(0)
                    .build(),
            ),
            rebase_calls: AtomicUsize::new(0),
            deletion_tripwire: Mutex::new(Vec::new()),
            rebase_gate: Some((entered.clone(), release.clone())),
        });
        (cube, entered, release)
    }

    fn clean_pushed_with_deletions(deleted_files: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(
                RebaseOutcome::builder()
                    .clean(true)
                    .pushed(true)
                    .conflicted_files(Vec::new())
                    .linearized_commits(0)
                    .build(),
            ),
            rebase_calls: AtomicUsize::new(0),
            deletion_tripwire: Mutex::new(deleted_files.into_iter().map(str::to_owned).collect()),
            rebase_gate: None,
        })
    }

    fn conflicting(files: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(
                RebaseOutcome::builder()
                    .clean(false)
                    .pushed(false)
                    .conflicted_files(files.into_iter().map(str::to_owned).collect())
                    .linearized_commits(0)
                    .linearize_decline("conflicted_head".to_owned())
                    .build(),
            ),
            rebase_calls: AtomicUsize::new(0),
            deletion_tripwire: Mutex::new(Vec::new()),
            rebase_gate: None,
        })
    }

    fn rebase_calls(&self) -> usize {
        self.rebase_calls.load(Ordering::SeqCst)
    }
}

boss_execution_contracts::stub_cube_client! { RebaseCube {
    async fn ensure_repo(&self, _origin: &str) -> anyhow::Result<CubeRepoHandle> {
        Ok(CubeRepoHandle {
            repo_id: "repo-1".to_owned(),
        })
    }
    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        _prefer: Option<&str>,
        _allow_dirty: bool,
        _exclude: &[&str],
    ) -> anyhow::Result<CubeWorkspaceLease> {
        Ok(CubeWorkspaceLease {
            lease_id: "L1".to_owned(),
            workspace_id: "W1".to_owned(),
            workspace_path: std::path::PathBuf::from("/tmp/ci-merge-rebase-ws"),
            dirty_verified: None,
        })
    }
    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> anyhow::Result<()> {
        Ok(())
    }
    async fn rebase_workspace(&self, _workspace_path: &Path, _pr: u64) -> anyhow::Result<RebaseOutcome> {
        self.rebase_calls.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = &self.rebase_gate {
            entered.notify_one();
            release.notified().await;
        }
        Ok(self.outcome.lock().unwrap().clone())
    }
    async fn verify_deletion_tripwire(
        &self,
        _repo_slug: &str,
        _head_before: &str,
        _base_sha: &str,
        _pr_number: u64,
    ) -> Vec<String> {
        self.deletion_tripwire.lock().unwrap().clone()
    }
    async fn release_workspace(&self, _lease_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
} }

struct ScriptedMergeProbe {
    probe: Mutex<PrLifecycleProbe>,
    behind: Mutex<bool>,
    probe_calls: AtomicUsize,
    /// Head SHA returned after the first `probe()` (the behind-base check).
    /// Subsequent probes used to wait for GitHub to show the rebased head.
    after_rebase_head: Mutex<Option<String>>,
    behind_gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl ScriptedMergeProbe {
    fn new(probe: PrLifecycleProbe, behind: bool) -> Arc<Self> {
        Arc::new(Self {
            probe: Mutex::new(probe),
            behind: Mutex::new(behind),
            probe_calls: AtomicUsize::new(0),
            after_rebase_head: Mutex::new(None),
            behind_gate: Mutex::new(None),
        })
    }

    fn with_behind_gate(self: &Arc<Self>) -> (Arc<Self>, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.behind_gate.lock().unwrap() = Some((entered.clone(), release.clone()));
        (self.clone(), entered, release)
    }

    fn with_after_rebase_head(self: &Arc<Self>, head: impl Into<String>) -> Arc<Self> {
        *self.after_rebase_head.lock().unwrap() = Some(head.into());
        self.clone()
    }

    fn set(&self, probe: PrLifecycleProbe, behind: bool) {
        *self.probe.lock().unwrap() = probe;
        *self.behind.lock().unwrap() = behind;
        *self.after_rebase_head.lock().unwrap() = None;
    }

    fn probe_calls(&self) -> usize {
        self.probe_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MergeProbe for ScriptedMergeProbe {
    async fn probe(&self, _pr_url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let n = self.probe_calls.fetch_add(1, Ordering::SeqCst);
        let mut probe = self.probe.lock().unwrap().clone();
        if n > 0
            && let Some(head) = self.after_rebase_head.lock().unwrap().clone()
        {
            probe.head_ref_oid = Some(head);
        }
        Ok(probe)
    }

    async fn is_pr_behind_base(&self, _pr_url: &str, _probe: &PrLifecycleProbe) -> anyhow::Result<bool> {
        let gate = self.behind_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        Ok(*self.behind.lock().unwrap())
    }
}

fn failing_check() -> RequiredCheckFailure {
    RequiredCheckFailure {
        name: "buildkite/ci".to_owned(),
        conclusion: "FAILURE".to_owned(),
        target_url: "https://buildkite.com/org/repo/builds/1".to_owned(),
        provider: CiProvider::Buildkite,
        provider_job_id: None,
        job_key: None,
    }
}

fn failing_probe(pr_url: &str, head_sha: &str, merge_state_status: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Failing {
                failures: vec![failing_check()],
            },
        }))
        .base_ref_oid("base-sha-1")
        .head_ref_oid(head_sha)
        .head_ref_name("boss/feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Approved {
            reviewers: vec!["reviewer".to_owned()],
        })
        .raw_mergeable("MERGEABLE")
        .raw_merge_state_status(merge_state_status)
        .build()
}

fn clean_probe(pr_url: &str, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .base_ref_oid("base-sha-2")
        .head_ref_oid(head_sha)
        .head_ref_name("boss/feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Approved {
            reviewers: vec!["reviewer".to_owned()],
        })
        .raw_mergeable("MERGEABLE")
        .raw_merge_state_status("CLEAN")
        .auto_merge_enabled(true)
        .build()
}

fn merged_probe(pr_url: &str, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Merged)
        .base_ref_oid("base-sha-2")
        .head_ref_oid(head_sha)
        .head_ref_name("boss/feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Approved {
            reviewers: vec!["reviewer".to_owned()],
        })
        .build()
}

fn trunk_client_for(base_url: String) -> TrunkClient {
    TrunkClient::new(
        Arc::new(StaticTokenProvider::new("test-token")),
        CallConfig::new(Duration::from_secs(5)).with_base_url(base_url),
    )
}

fn test_server(
    trunk_client: TrunkClient,
    direct_merge_executor: Arc<dyn DirectMergeExecutor>,
    cube_client: Arc<dyn CubeClient>,
    merge_probe: Arc<dyn MergeProbe>,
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
            direct_merge_executor: Some(direct_merge_executor),
            cube_client: Some(cube_client),
            merge_probe: Some(merge_probe),
            ..Default::default()
        },
    )
    .unwrap();
    (state, temp)
}

fn enable_conflict_deferral_ab_split(state: &ServerState) {
    state.feature_flags.set("conflict_resolution_deferral", true).unwrap();
    state
        .feature_flags
        .set("conflict_resolution_deferral_ab_split", true)
        .unwrap();
}

fn dispatch_ctx(server_state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(server_state.clone())
        .work_db(server_state.work_db.clone())
        .sink(sink.clone())
        .session_id("s1")
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(
        shutdown_tx,
        crate::app::frontend_metrics::test_registry(),
    ))
}

fn seed_ci_blocked_chore(db: &WorkDb, name: &str, pr_url: &str, exhausted: bool, trunk: bool) -> (String, String) {
    let product = create_test_product_with_repo(db, name, Some("git@github.com:spinyfin/mono.git"));
    if trunk {
        db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
            .unwrap();
    }
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..Default::default()
        },
    )
    .unwrap();
    if exhausted {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_attempt_budget = 3, ci_attempts_used = 3 WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        db.mark_chore_blocked_ci_failure_exhausted(&chore.id, pr_url).unwrap();
    } else {
        db.mark_chore_blocked_ci_failure(&chore.id, pr_url, None).unwrap();
    }
    (product.id, chore.id)
}

fn chore_of(db: &WorkDb, id: &str) -> boss_protocol::Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(task) => task,
        other => panic!("expected chore, got {other:?}"),
    }
}

async fn wait_until<F>(label: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for: {label}");
}

async fn expect_rebasing_reply(sink: &SessionSink) {
    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected early MergeWhenReadyAccepted reply");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
            assert_eq!(action, "rebasing_onto_base");
        }
        other => panic!("expected MergeWhenReadyAccepted(rebasing_onto_base), got {other:?}"),
    }
}

/// (a) `blocked: ci_failure` + behind base → mechanical rebase runs, arms merge
/// (`--auto`), green CI clears `ci_failure` so the item proceeds to merge normally.
/// Exercised across both arms of the conflict-deferral A/B experiment (even PR =
/// Control, odd PR = Deferred).
#[tokio::test]
async fn ci_failure_behind_base_rebases_and_merges_when_green_in_both_arms() {
    for (pr_number, expected_arm) in [
        (400u64, ConflictDeferralArm::Control),
        (401u64, ConflictDeferralArm::Deferred),
    ] {
        let server = MockServer::start().await;
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
        let cube = RebaseCube::clean_pushed();
        let probe = ScriptedMergeProbe::new(failing_probe(&pr_url, "head-old", "BEHIND"), true)
            .with_after_rebase_head("head-rebased");
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        enable_conflict_deferral_ab_split(&state);
        assert_eq!(state.feature_flags.conflict_deferral_arm(Some(pr_number)), expected_arm);

        let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-fail-behind", &pr_url, false, false);
        let sink = make_session_sink();

        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;

        expect_rebasing_reply(&sink).await;
        wait_until("direct merge armed after rebase", || {
            !direct_executor.calls().is_empty()
                && state
                    .work_db
                    .get_ci_merge_rebase(&chore_id, &pr_url)
                    .unwrap()
                    .and_then(|r| r.rebased_head_sha)
                    .is_some()
        })
        .await;
        assert_eq!(cube.rebase_calls(), 1, "mechanical rebase rung must run once");
        assert_eq!(direct_executor.calls(), vec![pr_url.clone()]);
        assert!(state.work_db.get_ci_merge_rebase(&chore_id, &pr_url).unwrap().is_some());

        // CI on the rebased head goes green → clears `ci_failure`, card stays
        // armed in Merging.
        probe.set(clean_probe(&pr_url, "head-rebased"), false);
        boss_engine_merge_poller::run_one_pass(
            &state.work_db,
            probe.as_ref(),
            state.publisher.as_ref(),
            None,
            None,
            Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
        )
        .await;
        let task = chore_of(&state.work_db, &chore_id);
        assert_eq!(task.status, TaskStatus::InReview);
        assert_eq!(task.blocked_reason, None);
        assert!(task.merge_queue_state.is_some());
        assert!(state.work_db.get_ci_merge_rebase(&chore_id, &pr_url).unwrap().is_none());

        // GitHub auto-merge lands the PR → poller marks it done.
        probe.set(merged_probe(&pr_url, "head-rebased"), false);
        boss_engine_merge_poller::run_one_pass(
            &state.work_db,
            probe.as_ref(),
            state.publisher.as_ref(),
            None,
            None,
            Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
        )
        .await;
        assert_eq!(chore_of(&state.work_db, &chore_id).status, TaskStatus::Done);
    }
}

/// (b) `blocked: ci_failure_exhausted` + behind base → same mechanical rebase,
/// green CI clears `ci_failure_exhausted` and merges (tested on both Direct and
/// TrunkQueue products).
#[tokio::test]
async fn ci_failure_exhausted_behind_base_rebases_and_merges_when_green() {
    for trunk in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/submitPullRequest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(if trunk { 1 } else { 0 })
            .mount(&server)
            .await;

        let pr_url = "https://github.com/spinyfin/mono/pull/402";
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased-exh"));
        let cube = RebaseCube::clean_pushed();
        // GitHub reports BLOCKED while CI is red even though the branch is
        // behind base — `is_pr_behind_base` returns true.
        let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BLOCKED"), true)
            .with_after_rebase_head("head-rebased-exh");
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        enable_conflict_deferral_ab_split(&state);

        let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-exh-behind", pr_url, true, trunk);
        let sink = make_session_sink();

        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;

        expect_rebasing_reply(&sink).await;
        wait_until("exhausted CI rebase armed", || {
            state
                .work_db
                .get_ci_merge_rebase(&chore_id, pr_url)
                .unwrap()
                .and_then(|r| r.rebased_head_sha)
                .is_some()
                && chore_of(&state.work_db, &chore_id).merge_queue_state.is_some()
        })
        .await;
        assert_eq!(cube.rebase_calls(), 1);
        if trunk {
            assert!(direct_executor.calls().is_empty(), "Trunk must never call gh pr merge");
            assert!(
                state
                    .work_db
                    .get_active_trunk_merge_intent(&chore_id)
                    .unwrap()
                    .is_some()
            );
        } else {
            assert_eq!(direct_executor.calls(), vec![pr_url.to_owned()]);
        }

        // Green CI on the rebased head clears `ci_failure_exhausted`.
        probe.set(clean_probe(pr_url, "head-rebased-exh"), false);
        boss_engine_merge_poller::run_one_pass(
            &state.work_db,
            probe.as_ref(),
            state.publisher.as_ref(),
            None,
            None,
            Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
        )
        .await;
        let task = chore_of(&state.work_db, &chore_id);
        assert_eq!(task.status, TaskStatus::InReview);
        assert_eq!(task.blocked_reason, None);
        assert!(task.merge_queue_state.is_some());

        // PR merges → done.
        probe.set(merged_probe(pr_url, "head-rebased-exh"), false);
        boss_engine_merge_poller::run_one_pass(
            &state.work_db,
            probe.as_ref(),
            state.publisher.as_ref(),
            None,
            None,
            Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
        )
        .await;
        assert_eq!(chore_of(&state.work_db, &chore_id).status, TaskStatus::Done);
        server.verify().await;
    }
}

/// (c) Red CI + branch already up to date with base → refused with a clear
/// message saying CI is failing on an up-to-date branch; no rebase and no merge.
#[tokio::test]
async fn ci_failure_up_to_date_branch_refuses_without_rebasing() {
    for exhausted in [false, true] {
        let server = MockServer::start().await;
        let pr_url = "https://github.com/spinyfin/mono/pull/403";
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
        let cube = RebaseCube::clean_pushed();
        let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BLOCKED"), false);
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-up-to-date", pr_url, exhausted, false);
        let sink = make_session_sink();

        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;

        let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
            .await
            .unwrap()
            .expect("expected refusal");
        match envelope.payload {
            FrontendEvent::WorkError { message } => {
                assert!(
                    message.contains("up to date but its checks are failing"),
                    "unexpected refusal message: {message}"
                );
                assert_plain_merge_message(&message);
            }
            other => panic!("expected WorkError refusal, got {other:?}"),
        }
        assert_eq!(cube.rebase_calls(), 0, "must not rebase an up-to-date branch");
        assert!(direct_executor.calls().is_empty(), "must not arm merge");
        let task = chore_of(&state.work_db, &chore_id);
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(
            task.blocked_reason.as_deref(),
            Some(if exhausted {
                "ci_failure_exhausted"
            } else {
                "ci_failure"
            })
        );
    }
}

/// (d) Rebased head still red → returns to existing CI-failure handling with
/// visible reason `"rebased onto main; CI still failing"`, disarms auto-merge,
/// does not merge, and does not loop rebases. Also verifies stale probes for the
/// pre-rebase head are ignored until the rebased head is observed.
#[tokio::test]
async fn rebased_head_still_red_returns_to_ci_failure_handling_with_reason_and_no_loop() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/404";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-still-red", pr_url, true, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("rebase and direct arm complete", || {
        state
            .work_db
            .get_ci_merge_rebase(&chore_id, pr_url)
            .unwrap()
            .and_then(|r| r.rebased_head_sha)
            .is_some()
            && !direct_executor.calls().is_empty()
    })
    .await;
    assert_eq!(cube.rebase_calls(), 1);

    // A stale sweep still reporting the pre-rebase head must NOT prematurely
    // consume the post-rebase marker or disarm the newly armed merge.
    probe.set(failing_probe(pr_url, "head-old", "BEHIND"), true);
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;
    assert!(
        state.work_db.get_ci_merge_rebase(&chore_id, pr_url).unwrap().is_some(),
        "stale pre-rebase head probe must leave the post-rebase marker intact"
    );
    assert!(direct_executor.disarms().is_empty());

    // Now the rebased head reports failing CI.
    probe.set(failing_probe(pr_url, "head-rebased", "BLOCKED"), false);
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;

    let task = chore_of(&state.work_db, &chore_id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure_exhausted"));
    assert_eq!(
        task.blocked_detail.as_deref(),
        Some("rebased onto main; CI still failing")
    );
    assert!(task.merge_queue_state.is_none(), "card must leave Merging");
    assert!(
        task.merge_queue_detail
            .as_deref()
            .unwrap_or("")
            .contains("rebased onto main; CI still failing")
    );
    assert!(
        state.work_db.get_ci_merge_rebase(&chore_id, pr_url).unwrap().is_none(),
        "post-rebase marker must be consumed (one rebase per Merge click)"
    );

    // Next sweep disarms GitHub auto-merge and does NOT trigger another rebase.
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;
    assert_eq!(direct_executor.disarms(), vec![pr_url.to_owned()]);
    assert_eq!(cube.rebase_calls(), 1, "must never loop rebases automatically");
}

/// (e) Rebase hits a genuine conflict → hands off to the existing conflict
/// ladder (spawns conflict-resolution revision, records standing merge
/// continuation, identical in both conflict-deferral arms).
#[tokio::test]
async fn rebase_conflict_hands_off_to_existing_conflict_ladder_in_both_arms() {
    for (pr_number, expected_arm) in [
        (406u64, ConflictDeferralArm::Control),
        (407u64, ConflictDeferralArm::Deferred),
    ] {
        let server = MockServer::start().await;
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-resolved"));
        let cube = RebaseCube::conflicting(vec!["src/lib.rs"]);
        let probe = ScriptedMergeProbe::new(failing_probe(&pr_url, "head-old", "BEHIND"), true);
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        enable_conflict_deferral_ab_split(&state);
        assert_eq!(state.feature_flags.conflict_deferral_arm(Some(pr_number)), expected_arm);

        let (_product_id, chore_id) =
            seed_ci_blocked_chore(&state.work_db, "ci-conflict-handoff", &pr_url, true, false);
        let sink = make_session_sink();

        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;

        expect_rebasing_reply(&sink).await;
        wait_until("conflict ladder handoff recorded", || {
            state
                .work_db
                .merge_conflict_resolution_requested(&chore_id, &pr_url)
                .unwrap()
        })
        .await;
        assert_eq!(cube.rebase_calls(), 1);
        assert!(
            direct_executor.calls().is_empty(),
            "must not arm merge while conflicts remain unresolved"
        );

        let attempt = state
            .work_db
            .active_conflict_resolution_for_work_item(&chore_id)
            .unwrap()
            .expect("conflict ladder attempt must be active");
        assert!(
            attempt.revision_task_id.is_some(),
            "conflict ladder must spawn a conflict-resolution revision"
        );
        assert_eq!(
            attempt.resolved_by_rung,
            Some(2),
            "single-file conflict should route through rung 2 small-agent profile"
        );
        assert!(
            state
                .work_db
                .merge_conflict_resolution_requested(&chore_id, &pr_url)
                .unwrap(),
            "Direct product must retain the standing merge request for continuation after conflict resolution"
        );
    }
}

#[tokio::test]
async fn merge_press_records_owner_override_when_current_head_has_no_ai_review() {
    // The press is a deliberate owner override of the AI review gate, not a
    // gap: the accepted merge also leaves an explicit audit observation.
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/409";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-unreviewed"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-unreviewed", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "owner-review-override",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id, "Unreviewed merge press");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
    // A clean review of an older head plus an active standing request makes
    // the current head's AI review due, so the press is a real override.
    let old_head = "head-reviewed";
    state
        .work_db
        .update_task_pr_poll_state(
            &chore.id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(old_head),
                ..Default::default()
            },
        )
        .unwrap();
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    boss_work_db::WorkDb::insert_review_verdict_in_tx(
        &conn,
        &execution.id,
        &chore.id,
        &boss_work_db::ReviewVerdictInput {
            head_sha: Some(old_head.to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: boss_work_db::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
    drop(conn);
    state
        .work_db
        .record_merge_intent(&chore.id, pr_url, Some(old_head))
        .unwrap();
    state
        .work_db
        .update_task_pr_poll_state(
            &chore.id,
            boss_work_db::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-unreviewed"),
                ..Default::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore.id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected reply");
    assert!(
        matches!(envelope.payload, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "press should still submit the merge"
    );
    let (event, reason): (String, String) = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT json_extract(new_value, '$.event'), reason_code
             FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'merge_intent'
               AND json_extract(new_value, '$.event') = 'owner_override'
             ORDER BY id DESC LIMIT 1",
            [&chore.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(event, "owner_override");
    assert_eq!(reason, "ai_review_not_current");
}

/// (f) `InReview` merge path is unchanged: no live behind-base probe and no
/// mechanical rebase — directly arms GitHub auto-merge as before.
#[tokio::test]
async fn in_review_merge_path_is_unchanged() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/408";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-in-review"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-in-review", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let product = create_test_product_with_repo(
        &state.work_db,
        "in-review-unchanged",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = create_test_chore_manual(&state.work_db, product.id, "In review task");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore.id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected reply");
    match envelope.payload {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_requested"),
        other => panic!("expected MergeWhenReadyAccepted, got {other:?}"),
    }
    assert_eq!(
        probe.probe_calls(),
        0,
        "InReview merge must not probe PR before merging"
    );
    assert_eq!(cube.rebase_calls(), 0, "InReview merge must not run mechanical rebase");
    assert_eq!(direct_executor.calls(), vec![pr_url.to_owned()]);
}

struct NoopContractFetcher;

#[async_trait]
impl boss_engine_merge_poller::queue_ci_contract::ContractFetcher for NoopContractFetcher {
    async fn config(&self, _pr_url: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn step_keys(&self, _url: &str) -> anyhow::Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new())
    }
}

/// (d) Trunk: a still-red rebased head stamps `boss:withdraw` and the queue
/// poller calls `cancelPullRequest`, then retires the intent.
#[tokio::test]
async fn rebased_head_still_red_on_trunk_cancels_the_queue_entry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/getQueue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "running",
            "branch": "main",
            "enqueuedPullRequests": [{
                "id": "entry-409",
                "state": "pending",
                "prNumber": 409
            }],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/cancelPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let pr_url = "https://github.com/spinyfin/mono/pull/409";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-still-red-trunk", pr_url, true, true);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("trunk queue submit after rebase", || {
        state
            .work_db
            .get_ci_merge_rebase(&chore_id, pr_url)
            .unwrap()
            .and_then(|r| r.rebased_head_sha)
            .is_some()
            && chore_of(&state.work_db, &chore_id).merge_queue_state.is_some()
    })
    .await;
    assert_eq!(cube.rebase_calls(), 1);
    assert!(direct_executor.calls().is_empty(), "Trunk must never call gh pr merge");

    probe.set(failing_probe(pr_url, "head-rebased", "BLOCKED"), false);
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&chore_id)
        .unwrap()
        .expect("intent stays active until Trunk confirms cancel");
    assert_eq!(
        intent.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
    );
    let task = chore_of(&state.work_db, &chore_id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(
        task.blocked_detail.as_deref(),
        Some("rebased onto main; CI still failing")
    );

    let mut trunk_probe = boss_engine_merge_poller::trunk_queue_poller::TrunkQueueProbe::new();
    let outcome = trunk_probe
        .run_pass(
            &boss_engine_merge_poller::trunk_queue_poller::TrunkSweepContext {
                contract_fetcher: &NoopContractFetcher,
                work_db: &state.work_db,
                publisher: state.publisher.as_ref(),
                api: &state.trunk_client,
            },
            Instant::now(),
        )
        .await;
    assert_eq!(outcome.queue_cancellations, 1);
    assert_eq!(outcome.intents_retired, 1);
    assert!(
        state
            .work_db
            .get_active_trunk_merge_intent(&chore_id)
            .unwrap()
            .is_none(),
        "intent must retire only after Trunk confirms cancel"
    );
    assert_eq!(cube.rebase_calls(), 1, "must never loop rebases automatically");
    server.verify().await;
}

/// (e) Trunk: a conflicting rebase records a superseded-by-conflict intent so
/// the existing cancel/resubmit path submits after the conflict fix lands.
#[tokio::test]
async fn rebase_conflict_on_trunk_records_superseded_intent_for_resubmit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(0)
        .mount(&server)
        .await;

    let pr_url = "https://github.com/spinyfin/mono/pull/410";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-resolved"));
    let cube = RebaseCube::conflicting(vec!["src/lib.rs"]);
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-conflict-trunk", pr_url, true, true);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    expect_rebasing_reply(&sink).await;
    wait_until("trunk conflict intent recorded", || {
        state
            .work_db
            .get_active_trunk_merge_intent(&chore_id)
            .unwrap()
            .is_some()
    })
    .await;
    assert_eq!(cube.rebase_calls(), 1);
    assert!(direct_executor.calls().is_empty());

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&chore_id)
        .unwrap()
        .expect("Trunk conflict handoff must record an active intent");
    assert_eq!(
        intent.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
    );
    server.verify().await;
}

/// Merge on a behind CI-failed card refuses when mechanical rebase is off.
#[tokio::test]
async fn mechanical_rebase_flag_off_refuses_behind_ci_failed_merge() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/411";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    state
        .feature_flags
        .set("conflict_ladder_mechanical_rebase", false)
        .unwrap();
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-flag-off", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected refusal");
    match envelope.payload {
        FrontendEvent::WorkError { message } => {
            assert!(
                message.contains("automatic rebasing is disabled"),
                "unexpected refusal message: {message}"
            );
            assert_plain_merge_message(&message);
        }
        other => panic!("expected WorkError refusal, got {other:?}"),
    }
    assert_eq!(cube.rebase_calls(), 0);
    assert!(direct_executor.calls().is_empty());
}

/// GitHub still reporting the pre-rebase head after a successful rebase is
/// an error: the one-shot marker must not be recorded against the old SHA.
#[tokio::test]
async fn lagged_github_head_after_rebase_refuses_without_arming() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/412";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-lagged-head", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    expect_rebasing_reply(&sink).await;
    wait_until("lagged head refusal surfaced in blocked_detail", || {
        chore_of(&state.work_db, &chore_id)
            .blocked_detail
            .as_deref()
            .is_some_and(|d| d.contains("GitHub has not picked up the updated PR yet"))
    })
    .await;
    assert_plain_merge_message(chore_of(&state.work_db, &chore_id).blocked_detail.as_deref().unwrap());
    assert_eq!(cube.rebase_calls(), 1);
    assert!(direct_executor.calls().is_empty(), "must not arm merge on a stale head");
    // The push succeeded, so the rebase record is persisted with
    // `rebased_head_sha = None` so a retry can arm once GitHub catches up.
    let rebase = state
        .work_db
        .get_ci_merge_rebase(&chore_id, pr_url)
        .unwrap()
        .expect("post-push rebase record must persist for retry");
    assert_eq!(rebase.head_sha_before.as_deref(), Some("head-old"));
    assert_eq!(rebase.rebased_head_sha, None);
}

/// Even after GitHub shows a new head, a Direct merge executor that ignores
/// the pinned head and still returns the pre-rebase SHA must refuse AND record
/// a durable `disarm_pending` obligation so GitHub auto-merge is not left
/// armed and untracked.
#[tokio::test]
async fn direct_merge_executor_returning_pre_rebase_head_is_refused() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/413";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::ignoring_expected_head("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-stale-executor", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    expect_rebasing_reply(&sink).await;
    wait_until("stale executor refusal surfaced in blocked_detail", || {
        chore_of(&state.work_db, &chore_id)
            .blocked_detail
            .as_deref()
            .is_some_and(|d| d.contains("GitHub has not picked up the updated PR yet"))
    })
    .await;
    assert_eq!(direct_executor.calls(), vec![pr_url.to_owned()]);
    assert_eq!(direct_executor.pinned_heads(), vec![Some("head-rebased".to_owned())]);
    assert!(
        state.work_db.merge_disarm_pending(&chore_id, pr_url).unwrap(),
        "rejecting an already-accepted external merge must record a durable disarm obligation"
    );
    assert!(
        state
            .work_db
            .get_active_github_merge_intent(&chore_id, pr_url)
            .unwrap()
            .is_none()
    );
    let rebase = state
        .work_db
        .get_ci_merge_rebase(&chore_id, pr_url)
        .unwrap()
        .expect("post-push rebase record must stay intact for retry");
    assert_eq!(rebase.rebased_head_sha, None);
}

/// Trunk conflict handoff when a prior eviction left the active intent in
/// `'failed'` must stamp it `boss:superseded_by_conflict` so conflict
/// retirement advances it to `boss:awaiting_resubmit` and the poller
/// resubmits it to Trunk.
#[tokio::test]
async fn rebase_conflict_on_trunk_with_failed_intent_stamps_superseded_and_resubmits() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/getQueue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "running",
            "branch": "main",
            "enqueuedPullRequests": [],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let pr_url = "https://github.com/spinyfin/mono/pull/414";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-resolved"));
    let cube = RebaseCube::conflicting(vec!["src/lib.rs"]);
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-conflict-trunk-failed", pr_url, true, true);
    let existing = state
        .work_db
        .insert_trunk_merge_intent(
            boss_work_db::TrunkMergeIntentInsertInput::builder()
                .work_item_id(&chore_id)
                .pr_url(pr_url)
                .pr_number(414)
                .repo("spinyfin/mono")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("seeded intent");
    state
        .work_db
        .record_trunk_merge_intent_state(&existing.id, "failed")
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    expect_rebasing_reply(&sink).await;
    wait_until("failed trunk intent stamped superseded_by_conflict", || {
        state
            .work_db
            .get_active_trunk_merge_intent(&chore_id)
            .unwrap()
            .and_then(|i| i.last_trunk_state)
            .as_deref()
            == Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
    })
    .await;

    let intent = state
        .work_db
        .get_active_trunk_merge_intent(&chore_id)
        .unwrap()
        .expect("active Trunk intent must survive");
    assert_eq!(
        intent.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "failed active intent must be stamped superseded_by_conflict on conflict handoff"
    );

    // Simulate conflict resolution retiring the merge_conflict signal (what
    // `conflict_watch::on_resolved` runs once GitHub reports the PR mergeable):
    // the intent advances to `boss:awaiting_resubmit` and the poller resubmits.
    let retired = state
        .work_db
        .clear_resolved_pr_signal(&chore_id, pr_url, false)
        .unwrap();
    assert!(
        matches!(retired, boss_work_db::ClearResolvedSignal::Applied(_)),
        "expected conflict signal retirement to apply, got {retired:?}"
    );
    let after_retire = state
        .work_db
        .get_active_trunk_merge_intent(&chore_id)
        .unwrap()
        .expect("intent still active");
    assert_eq!(
        after_retire.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT),
        "conflict retirement must advance superseded_by_conflict to awaiting_resubmit"
    );

    let mut trunk_probe = boss_engine_merge_poller::trunk_queue_poller::TrunkQueueProbe::new();
    let outcome = trunk_probe
        .run_pass(
            &boss_engine_merge_poller::trunk_queue_poller::TrunkSweepContext {
                contract_fetcher: &NoopContractFetcher,
                work_db: &state.work_db,
                publisher: state.publisher.as_ref(),
                api: &state.trunk_client,
            },
            Instant::now(),
        )
        .await;
    assert_eq!(outcome.resubmits, 1);
    server.verify().await;
}

/// When the head wait sees the verified rebased SHA, the Direct merge
/// executor is pinned to that SHA rather than re-probing (even if an unpinned
/// read would still return the pre-rebase SHA).
#[tokio::test]
async fn direct_merge_pins_verified_rebased_head_without_reprobing_stale_sha() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/415";
    // Fallback unpinned head is still the stale pre-rebase SHA; pinning must
    // supply the verified `"head-rebased"` SHA instead.
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-pinned-head", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    expect_rebasing_reply(&sink).await;
    wait_until("pinned direct merge intent recorded", || {
        state
            .work_db
            .get_active_github_merge_intent(&chore_id, pr_url)
            .unwrap()
            .is_some()
    })
    .await;
    assert_eq!(direct_executor.pinned_heads(), vec![Some("head-rebased".to_owned())]);
    let intent = state
        .work_db
        .get_active_github_merge_intent(&chore_id, pr_url)
        .unwrap()
        .expect("merge intent recorded");
    assert_eq!(intent.head_sha, "head-rebased");
}

/// When the first click times out waiting for GitHub to surface the
/// rebased head, a second click once GitHub shows the new head and not-behind
/// skips the rebase and arms the merge directly.
#[tokio::test]
async fn retry_after_head_wait_timeout_arms_rebased_pr_without_rebasing_again() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/416";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-retry-after-lag", pr_url, false, false);
    let sink = make_session_sink();

    // First click: rebase pushes, head wait times out while GitHub lags.
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("head-wait timeout surfaced in blocked_detail", || {
        chore_of(&state.work_db, &chore_id)
            .blocked_detail
            .as_deref()
            .is_some_and(|d| d.contains("GitHub has not picked up the updated PR yet"))
    })
    .await;
    assert_eq!(cube.rebase_calls(), 1);
    assert!(direct_executor.calls().is_empty());

    // GitHub catches up: branch is no longer behind and reports the rebased head.
    probe.set(failing_probe(pr_url, "head-rebased", "CLEAN"), false);

    // Second click: must skip rebase and arm Direct merge pinned to the new head.
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let second = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected accepted reply");
    assert!(
        matches!(second.payload, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "retry after head-wait timeout must arm the merge, got {:?}",
        second.payload
    );
    assert_eq!(cube.rebase_calls(), 1, "retry must not rebase a second time");
    assert_eq!(direct_executor.pinned_heads(), vec![Some("head-rebased".to_owned())]);
    let intent = state
        .work_db
        .get_active_github_merge_intent(&chore_id, pr_url)
        .unwrap()
        .expect("merge intent recorded on retry");
    assert_eq!(intent.head_sha, "head-rebased");
    let rebase = state
        .work_db
        .get_ci_merge_rebase(&chore_id, pr_url)
        .unwrap()
        .expect("rebase marker updated");
    assert_eq!(rebase.rebased_head_sha.as_deref(), Some("head-rebased"));
}

/// Pending withdrawal and conflict handoff both prevent another rebase.
/// Only withdrawal asks for a retry; conflict resolution retains the request
/// and resumes it automatically.
#[tokio::test]
async fn trunk_merge_preserves_pending_cancellation_before_rebasing() {
    for stored_state in [
        boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW,
        boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/submitPullRequest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(0)
            .mount(&server)
            .await;

        let pr_url = "https://github.com/spinyfin/mono/pull/417";
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
        let cube = RebaseCube::clean_pushed();
        let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
            .with_after_rebase_head("head-rebased");
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        let (_product_id, chore_id) =
            seed_ci_blocked_chore(&state.work_db, "ci-trunk-withdraw-pending", pr_url, false, true);
        let pending_intent = state
            .work_db
            .insert_trunk_merge_intent(
                boss_work_db::TrunkMergeIntentInsertInput::builder()
                    .work_item_id(&chore_id)
                    .pr_url(pr_url)
                    .pr_number(417)
                    .repo("spinyfin/mono")
                    .target_branch("main")
                    .initial_trunk_state(stored_state)
                    .build(),
            )
            .unwrap()
            .expect("seeded pending cancellation");
        let sink = make_session_sink();

        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;

        let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
            .await
            .unwrap()
            .expect("expected merge response");
        match envelope.payload {
            FrontendEvent::WorkError { message } => {
                assert_eq!(
                    stored_state,
                    boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW
                );
                assert!(
                    message.contains("still leaving the merge queue"),
                    "unexpected refusal message: {message}"
                );
                assert_plain_merge_message(&message);
            }
            FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
                assert_eq!(
                    stored_state,
                    boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT
                );
                assert_eq!(action, "merge_request_recorded");
            }
            other => panic!("expected merge status, got {other:?}"),
        }
        assert_eq!(
            cube.rebase_calls(),
            0,
            "pending cancellation must prevent another rebase"
        );
        let still_active = state
            .work_db
            .get_active_trunk_merge_intent(&chore_id)
            .unwrap()
            .expect("intent must remain active for the poller");
        assert_eq!(still_active.id, pending_intent.id);
        assert_eq!(still_active.last_trunk_state.as_deref(), Some(stored_state));
        assert_eq!(still_active.submit_count, 1);
        server.verify().await;
    }
}

fn move_card_to_in_review(db: &WorkDb, work_item_id: &str) {
    db.update_work_item(
        work_item_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
}

/// After a first click pushes the rebase but times out waiting for the new
/// head, an in-flight CI poll can return the card to review. The retry must
/// still arm the rebased head: on Trunk, with the old intent left `failed`,
/// that means retiring it and submitting exactly once, without rebasing again.
#[tokio::test]
async fn trunk_retry_after_head_wait_timeout_submits_once_after_card_returns_to_review() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/submitPullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let pr_url = "https://github.com/spinyfin/mono/pull/418";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) =
        seed_ci_blocked_chore(&state.work_db, "ci-trunk-retry-in-review", pr_url, false, true);
    let failed_intent = state
        .work_db
        .insert_trunk_merge_intent(
            boss_work_db::TrunkMergeIntentInsertInput::builder()
                .work_item_id(&chore_id)
                .pr_url(pr_url)
                .pr_number(418)
                .repo("spinyfin/mono")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("seeded intent");
    state
        .work_db
        .record_trunk_merge_intent_state(&failed_intent.id, "failed")
        .unwrap();
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("trunk head-wait timeout surfaced in blocked_detail", || {
        chore_of(&state.work_db, &chore_id)
            .blocked_detail
            .as_deref()
            .is_some_and(|d| d.contains("GitHub has not picked up the updated PR yet"))
    })
    .await;
    assert_eq!(cube.rebase_calls(), 1);

    // CI goes in flight on the rebased head: the card returns to review.
    move_card_to_in_review(&state.work_db, &chore_id);
    probe.set(failing_probe(pr_url, "head-rebased", "CLEAN"), false);

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let second = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected accepted reply");
    assert!(
        matches!(second.payload, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "retry from review must submit the rebased PR, got {:?}",
        second.payload
    );
    assert_eq!(cube.rebase_calls(), 1, "retry must not rebase a second time");
    let rebase = state
        .work_db
        .get_ci_merge_rebase(&chore_id, pr_url)
        .unwrap()
        .expect("rebase marker updated");
    assert_eq!(rebase.rebased_head_sha.as_deref(), Some("head-rebased"));
    server.verify().await;
}

/// Same retry when CI on the rebased head went green before the click: the
/// card is back in review and the Direct merge is still armed on the rebased
/// head without a second rebase.
#[tokio::test]
async fn direct_retry_after_head_wait_timeout_arms_when_card_returned_to_review() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/419";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true);
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) =
        seed_ci_blocked_chore(&state.work_db, "ci-direct-retry-in-review", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("direct head-wait timeout surfaced in blocked_detail", || {
        chore_of(&state.work_db, &chore_id)
            .blocked_detail
            .as_deref()
            .is_some_and(|d| d.contains("GitHub has not picked up the updated PR yet"))
    })
    .await;

    // CI on the rebased head is green: the card is back in review.
    move_card_to_in_review(&state.work_db, &chore_id);
    probe.set(failing_probe(pr_url, "head-rebased", "CLEAN"), false);

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let second = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected accepted reply");
    assert!(matches!(second.payload, FrontendEvent::MergeWhenReadyAccepted { .. }));
    assert_eq!(cube.rebase_calls(), 1);
    assert_eq!(direct_executor.pinned_heads(), vec![Some("head-rebased".to_owned())]);
}

struct CapturingPublisher {
    events: Mutex<Vec<FrontendEvent>>,
}

impl CapturingPublisher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
        })
    }

    fn events(&self) -> Vec<FrontendEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl boss_execution_contracts::ExecutionPublisher for CapturingPublisher {
    async fn publish(&self, _product_id: &str, _work_item_id: &str, _execution_id: &str, _event_type: &str) {}

    async fn publish_frontend_event_on_product(&self, _product_id: &str, event: FrontendEvent) {
        self.events.lock().unwrap().push(event);
    }

    async fn publish_work_item_changed(&self, _product_id: &str, _work_item_id: &str, _reason: &str) {}
}

/// A clean CI-merge rebase must not emit `ConflictResolutionSucceeded`,
/// must not appear in conflict remediation lists or `open_remediation_state`,
/// must not increment conflict-ladder telemetry counters, and must not count
/// toward the per-work-item conflict churn guard.
#[tokio::test]
async fn clean_ci_merge_rebase_does_not_emit_conflict_cleared_or_consume_churn_guard() {
    let temp = tempfile::tempdir().unwrap();
    let db = WorkDb::open(temp.path().join("state.db")).unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/420";
    let (product_id, chore_id) = seed_ci_blocked_chore(&db, "ci-rebase-no-conflict-signal", pr_url, false, false);
    let publisher = CapturingPublisher::new();
    let cube = RebaseCube::clean_pushed();
    let pr_checker = boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open);
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: chore_id.clone(),
        product_id: product_id.clone(),
        pr_url: pr_url.to_owned(),
    };

    // Run `CHURN_GUARD_THRESHOLD` (3) clean CI-merge rebases on distinct base
    // SHAs on the same work item.
    for i in 0..boss_work_db::CHURN_GUARD_THRESHOLD {
        let mut probe = failing_probe(pr_url, &format!("head-old-{i}"), "BEHIND");
        probe.base_ref_oid = Some(format!("base-sha-{i}"));
        let outcome = boss_engine_runtime::conflict_watch::rebase_for_ci_failure_merge(
            &db,
            publisher.as_ref(),
            cube.as_ref(),
            &pr_checker,
            &candidate,
            &probe,
            "ci_failure",
        )
        .await;
        assert_eq!(
            outcome,
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::RebasedAndPushed
        );
    }

    // 1. No ConflictResolutionSucceeded event emitted.
    let conflict_succeeded = publisher
        .events()
        .into_iter()
        .filter(|e| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. }))
        .count();
    assert_eq!(
        conflict_succeeded, 0,
        "clean CI-merge rebase must not publish ConflictResolutionSucceeded"
    );

    // 2. Excluded from remediation-list projections and conflict ledger list.
    assert!(
        db.open_remediation_state()
            .unwrap()
            .into_iter()
            .all(|row| row.kind != "conflict" || row.pr_url != pr_url),
        "open_remediation_state must not project ci_merge_rebase as a conflict"
    );
    assert!(
        db.list_conflict_resolutions(None, &[], Some(&chore_id), None)
            .unwrap()
            .is_empty(),
        "list_conflict_resolutions must exclude ci_merge_rebase rows"
    );
    assert!(
        db.list_engine_attempts(&["conflict".into()], None, &[], Some(&chore_id), None)
            .unwrap()
            .is_empty(),
        "list_engine_attempts(conflict) must exclude ci_merge_rebase rows"
    );

    // 3. Conflict-ladder outcome telemetry counter was not incremented.
    let ladder_counter = db
        .metrics_registry()
        .counter_snapshots()
        .into_iter()
        .find(|m| m.name == "conflict_ladder.engine_rebase.retired");
    assert!(
        ladder_counter.is_none(),
        "clean CI-merge rebase must not increment conflict_ladder.engine_rebase.retired, got {ladder_counter:?}"
    );

    // 4. Genuine conflict resolution on the same work item is NOT tripped by
    // the churn guard despite CHURN_GUARD_THRESHOLD prior CI-merge rebases.
    let genuine = db
        .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 420,
            head_branch: "boss/feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base-sha-genuine".to_owned()),
            head_sha_before: Some("head-genuine".to_owned()),
        })
        .unwrap()
        .expect("genuine conflict resolution row inserted");
    assert_eq!(
        genuine.status, "pending",
        "CI-merge rebases must not consume the conflict churn-guard budget"
    );
    assert_ne!(
        genuine.failure_reason.as_deref(),
        Some(boss_work_db::CHURN_GUARD_REASON)
    );
}

/// The MergeWhenReady reply (`rebasing_onto_base`) arrives immediately
/// once the branch is confirmed behind base — before the slow rebase finishes —
/// and publishes card-visible progress state (`blocked_detail`). A duplicate
/// click while the rebase is still running is refused immediately as already
/// in progress.
#[tokio::test]
async fn merge_click_replies_rebasing_onto_base_before_slow_rebase_completes() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/421";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let (cube, entered, release) = RebaseCube::clean_pushed_gated();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-slow-rebase", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    // Reply arrives while `rebase_workspace` is still blocked on `release`.
    expect_rebasing_reply(&sink).await;
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("rebase_workspace should have started");
    assert!(
        direct_executor.calls().is_empty(),
        "merge must not have armed before rebase finished"
    );
    assert_eq!(
        chore_of(&state.work_db, &chore_id).blocked_detail.as_deref(),
        Some("Rebasing onto main before merging..."),
        "card must show progress state while rebase is in flight"
    );

    // A duplicate Merge click while the rebase is still running is refused
    // immediately rather than sending a second acceptance.
    let dup_sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &dup_sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let dup = tokio::time::timeout(Duration::from_secs(5), dup_sink.next())
        .await
        .unwrap()
        .expect("expected duplicate click refusal");
    assert!(
        matches!(&dup.payload, FrontendEvent::MergeWhenReadyAccepted { action, .. } if action == "merge_in_progress"),
        "expected immediate refusal for in-flight rebase, got {:?}",
        dup.payload
    );

    // Release the rebase and verify arming completes via card state without
    // sending a second reply on the original request.
    release.notify_one();
    wait_until("direct merge armed after slow rebase completes", || {
        state
            .work_db
            .get_active_github_merge_intent(&chore_id, pr_url)
            .unwrap()
            .is_some()
    })
    .await;
    assert_eq!(direct_executor.calls(), vec![pr_url.to_owned()]);
    assert_eq!(
        chore_of(&state.work_db, &chore_id).blocked_detail.as_deref(),
        Some("Rebased onto main; merge armed, waiting for CI")
    );
}

/// A CI-blocked card whose PR already has a conflict resolution running, with
/// one Merge click on it. Returns the reply and the state after the click.
async fn click_merge_during_conflict_resolution(
    engine_owns_conflicts: bool,
) -> (FrontendEvent, Arc<ServerState>, String, &'static str, tempfile::TempDir) {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/429";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    state
        .work_db
        .set_merge_conflict_engine_owned(engine_owns_conflicts)
        .unwrap();
    let (product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-unrelated-conflict", pr_url, false, false);
    state
        .work_db
        .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
            product_id,
            work_item_id: chore_id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 429,
            head_branch: "boss/feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base-conflict".to_owned()),
            head_sha_before: Some("head-conflict".to_owned()),
        })
        .unwrap()
        .expect("unrelated conflict resolution row");
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let envelope = tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected a reply");
    assert_eq!(
        cube.rebase_calls(),
        0,
        "must not rebase while a conflict is being resolved"
    );
    assert!(direct_executor.calls().is_empty(), "must not arm merge");
    assert!(
        state
            .work_db
            .get_active_github_merge_intent(&chore_id, pr_url)
            .unwrap()
            .is_none(),
        "nothing was submitted to GitHub"
    );
    (envelope.payload, state, chore_id, pr_url, temp)
}

/// The request is attached to the resolution that is already running, so one
/// click is enough.
#[tokio::test]
async fn merge_click_during_a_conflict_resolution_keeps_the_request() {
    let (reply, state, chore_id, pr_url, _temp) = click_merge_during_conflict_resolution(true).await;
    match reply {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
            assert_eq!(action, merge_when_ready::MergeAction::ResolvingConflicts.as_str());
        }
        other => panic!("expected the request to be accepted, got {other:?}"),
    }
    assert!(
        state.work_db.active_merge_intent(&chore_id, pr_url).unwrap().is_some(),
        "the merge request must stand while the conflict is resolved"
    );
    assert!(
        state
            .work_db
            .merge_conflict_resolution_requested(&chore_id, pr_url)
            .unwrap(),
        "the card must show that the conflict is being resolved"
    );
}

/// Kill switch off: the click is refused with a retry instruction and records
/// nothing.
#[tokio::test]
async fn merge_click_during_a_conflict_resolution_is_refused_with_the_switch_off() {
    let (reply, state, chore_id, pr_url, _temp) = click_merge_during_conflict_resolution(false).await;
    match reply {
        FrontendEvent::WorkError { message } => {
            assert_eq!(
                message,
                "Boss is resolving conflicts on this PR; click Merge again once it finishes."
            );
            assert_plain_merge_message(&message);
        }
        other => panic!("expected WorkError for unrelated conflict, got {other:?}"),
    }
    assert!(state.work_db.active_merge_intent(&chore_id, pr_url).unwrap().is_none());
}

/// With CI-fix budget remaining, a red rebased head spawns a CI-fix revision
/// (returning the parent to `in_review`), `merge_queue_detail` still carries
/// `"rebased onto main; CI still failing"`, and auto-merge is disarmed.
#[tokio::test]
async fn rebased_head_still_red_with_budget_remaining_spawns_revision_and_keeps_reason() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/422";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-red-under-budget", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("under-budget rebase armed", || {
        state
            .work_db
            .get_ci_merge_rebase(&chore_id, pr_url)
            .unwrap()
            .and_then(|r| r.rebased_head_sha)
            .is_some()
            && !direct_executor.calls().is_empty()
    })
    .await;

    // Rebased head reports failing CI with budget remaining.
    probe.set(failing_probe(pr_url, "head-rebased", "BLOCKED"), false);
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;

    // A CI-fix revision was spawned and the parent returned to `in_review`.
    let ci_attempts = state
        .work_db
        .list_ci_remediations(None, &[], Some(&chore_id), None)
        .unwrap();
    assert!(
        ci_attempts.iter().any(|a| a.revision_task_id.is_some()),
        "under-budget red rebased head must spawn a CI-fix revision, got {ci_attempts:?}"
    );
    let task = chore_of(&state.work_db, &chore_id);
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.merge_queue_state.as_deref(), Some("merge_requested"));
    assert!(task.merge_intent.as_ref().is_some_and(|intent| intent.is_active()));
    assert!(
        task.merge_queue_detail
            .as_deref()
            .unwrap_or("")
            .contains("rebased onto main; CI still failing"),
        "paused merge_queue_detail must retain the post-rebase reason even after unblock_for_revision clears blocked_detail, got {:?}",
        task.merge_queue_detail
    );
    assert!(
        state.work_db.get_ci_merge_rebase(&chore_id, pr_url).unwrap().is_none(),
        "post-rebase marker must be consumed"
    );

    // Next sweep disarms GitHub auto-merge.
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;
    assert_eq!(direct_executor.disarms(), vec![pr_url.to_owned()]);
}

/// When the PR carries the `boss/no-auto-rebase` opt-out label, a red
/// rebased head still consumes the `ci_merge_rebases` row, disarms auto-merge,
/// stamps the reason, and shows the blocked gate in Merging without spawning a revision.
#[tokio::test]
async fn rebased_head_still_red_with_opt_out_label_consumes_marker_disarms_and_stays_blocked() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/423";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let cube = RebaseCube::clean_pushed();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-red-opt-out", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    wait_until("opt-out rebase armed", || {
        state
            .work_db
            .get_ci_merge_rebase(&chore_id, pr_url)
            .unwrap()
            .and_then(|r| r.rebased_head_sha)
            .is_some()
            && !direct_executor.calls().is_empty()
    })
    .await;

    // Rebased head reports failing CI with the opt-out label present.
    let mut opt_out_probe = failing_probe(pr_url, "head-rebased", "BLOCKED");
    opt_out_probe.labels = vec![boss_engine_merge_poller::OPT_OUT_LABEL.to_owned()];
    probe.set(opt_out_probe, false);
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;

    assert!(
        state.work_db.get_ci_merge_rebase(&chore_id, pr_url).unwrap().is_none(),
        "maintenance_disabled branch must still consume the ci_merge_rebases marker"
    );
    let task = chore_of(&state.work_db, &chore_id);
    assert_eq!(task.status, TaskStatus::InReview);
    assert_eq!(task.merge_queue_state.as_deref(), Some("merge_requested"));
    let (WorkItem::Chore(stored) | WorkItem::Task(stored)) =
        state.work_db.get_work_item_for_merge_readiness(&chore_id).unwrap()
    else {
        panic!("expected chore")
    };
    assert_eq!(stored.status, TaskStatus::Blocked, "stored task must stay blocked");
    assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
    assert_eq!(
        task.blocked_detail.as_deref(),
        Some("rebased onto main; CI still failing")
    );
    assert!(
        state
            .work_db
            .list_ci_remediations(None, &[], Some(&chore_id), None)
            .unwrap()
            .is_empty(),
        "maintenance_disabled must not spawn a CI remediation"
    );

    // Next sweep disarms GitHub auto-merge.
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost),
    )
    .await;
    assert_eq!(direct_executor.disarms(), vec![pr_url.to_owned()]);
}

/// Table-driven coverage for `DeferredForLiveWriter`, `HaltedForSignoff`,
/// and `LockfileRegenerationFailed` outcomes on a CI-blocked Merge click,
/// verifying the resulting card status, `blocked_reason`, and the
/// explanation the user actually sees (`blocked_detail` or an attention item).
#[tokio::test]
async fn ci_merge_rebase_refusal_outcomes_leave_expected_card_state() {
    #[derive(Clone, Copy)]
    enum RefusalCase {
        DeferredForLiveWriter,
        HaltedForSignoff,
        LockfileRegenerationFailed,
    }

    let cases = [
        (
            RefusalCase::DeferredForLiveWriter,
            424u64,
            "ci_failure",
            Some("This PR is being updated"),
        ),
        (
            RefusalCase::HaltedForSignoff,
            425u64,
            "deletion_signoff",
            Some("src/deleted.rs"),
        ),
        (
            RefusalCase::LockfileRegenerationFailed,
            426u64,
            "merge_conflict",
            Some("This PR's lockfile could not be updated"),
        ),
    ];

    for (case, pr_num, expected_blocked_reason, expected_detail_substr) in cases {
        let server = MockServer::start().await;
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_num}");
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
        let cube: Arc<RebaseCube> = match case {
            RefusalCase::DeferredForLiveWriter => RebaseCube::clean_pushed(),
            RefusalCase::HaltedForSignoff => RebaseCube::clean_pushed_with_deletions(vec!["src/deleted.rs"]),
            RefusalCase::LockfileRegenerationFailed => RebaseCube::conflicting(vec!["Cargo.lock"]),
        };
        let probe = ScriptedMergeProbe::new(failing_probe(&pr_url, "head-old", "BEHIND"), true)
            .with_after_rebase_head("head-rebased");
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe.clone(),
        );
        let (_product_id, chore_id) =
            seed_ci_blocked_chore(&state.work_db, &format!("ci-refusal-{pr_num}"), &pr_url, false, false);

        if matches!(case, RefusalCase::DeferredForLiveWriter) {
            state
                .work_db
                .create_execution(
                    boss_protocol::CreateExecutionInput::builder()
                        .work_item_id(&chore_id)
                        .kind(boss_protocol::ExecutionKind::TaskImplementation)
                        .status(boss_protocol::ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
        }
        if matches!(case, RefusalCase::LockfileRegenerationFailed) {
            let seeded = state
                .work_db
                .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
                    product_id: _product_id.clone(),
                    work_item_id: chore_id.clone(),
                    pr_url: pr_url.clone(),
                    pr_number: pr_num as i64,
                    head_branch: "boss/feature".to_owned(),
                    base_branch: "main".to_owned(),
                    base_sha_at_trigger: Some("base-injected".to_owned()),
                    head_sha_before: Some("head-injected".to_owned()),
                })
                .unwrap()
                .expect("injected lockfile failure row");
            state
                .work_db
                .mark_conflict_resolution_failed(
                    &seeded.id,
                    "lockfile_regeneration_failed: last_trunk_state=boss:secret https://github.com/private intent_id=abc head_sha=deadbeef",
                )
                .unwrap();
        }

        let sink = make_session_sink();
        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                work_item_id: chore_id.clone(),
                confirmed_revisions: vec![],
            },
        )
        .await;
        expect_rebasing_reply(&sink).await;

        wait_until("refusal outcome settled on card", || {
            let task = chore_of(&state.work_db, &chore_id);
            match expected_detail_substr {
                Some(substr) => task.blocked_detail.as_deref().is_some_and(|d| d.contains(substr)),
                None => task.blocked_reason.as_deref() == Some(expected_blocked_reason),
            }
        })
        .await;

        let task = chore_of(&state.work_db, &chore_id);
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.blocked_reason.as_deref(), Some(expected_blocked_reason));
        assert!(
            !task.blocked_detail.as_deref().unwrap_or("").contains("Rebasing onto"),
            "stale rebase-in-progress detail must be replaced, got {:?}",
            task.blocked_detail
        );
        if let Some(substr) = expected_detail_substr {
            let detail = task.blocked_detail.as_deref().unwrap_or("");
            assert!(
                detail.contains(substr),
                "expected blocked_detail containing {substr:?}, got {:?}",
                task.blocked_detail
            );
            assert_plain_merge_message(detail);
        }
        assert!(direct_executor.calls().is_empty(), "refusal outcome must not arm merge");

        match case {
            RefusalCase::HaltedForSignoff => {
                assert!(
                    task.blocked_detail
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains("sign-off"),
                    "deletion-signoff card must tell the operator to sign off, got {:?}",
                    task.blocked_detail
                );
                assert!(
                    state
                        .work_db
                        .list_conflict_resolutions(None, &[], Some(&chore_id), None)
                        .unwrap()
                        .is_empty(),
                    "clean rung-1 halt must not appear as a visible conflict row"
                );
                assert!(
                    state
                        .work_db
                        .open_remediation_state()
                        .unwrap()
                        .into_iter()
                        .all(|row| row.kind != "conflict" || row.pr_url != pr_url),
                    "clean rung-1 halt must not project as a conflict remediation row"
                );
                // Seed one fewer genuine conflict than the guard trips on: if
                // the clean halted row were wrongly counted, the next genuine
                // attempt would reach the threshold and be abandoned.
                for i in 0..(boss_work_db::CHURN_GUARD_THRESHOLD - 1) {
                    let prior = state
                        .work_db
                        .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
                            product_id: _product_id.clone(),
                            work_item_id: chore_id.clone(),
                            pr_url: pr_url.clone(),
                            pr_number: pr_num as i64,
                            head_branch: "boss/feature".to_owned(),
                            base_branch: "main".to_owned(),
                            base_sha_at_trigger: Some(format!("base-sha-prior-{i}")),
                            head_sha_before: Some(format!("head-prior-{i}")),
                        })
                        .unwrap()
                        .expect("prior genuine conflict resolution row inserted");
                    assert_eq!(prior.status, "pending", "prior genuine row {i} must not trip the guard");
                    state
                        .work_db
                        .mark_conflict_resolution_failed(&prior.id, "seeded prior genuine conflict")
                        .unwrap();
                }
                let genuine = state
                    .work_db
                    .insert_conflict_resolution(boss_work_db::ConflictResolutionInsertInput {
                        product_id: _product_id.clone(),
                        work_item_id: chore_id.clone(),
                        pr_url: pr_url.clone(),
                        pr_number: pr_num as i64,
                        head_branch: "boss/feature".to_owned(),
                        base_branch: "main".to_owned(),
                        base_sha_at_trigger: Some("base-sha-genuine".to_owned()),
                        head_sha_before: Some("head-genuine".to_owned()),
                    })
                    .unwrap()
                    .expect("genuine conflict resolution row inserted");
                assert_eq!(
                    genuine.status, "pending",
                    "clean HaltedForSignoff must not consume the conflict churn-guard budget"
                );
                assert_ne!(
                    genuine.failure_reason.as_deref(),
                    Some(boss_work_db::CHURN_GUARD_REASON)
                );
            }
            RefusalCase::LockfileRegenerationFailed => {
                assert_eq!(
                    task.blocked_detail.as_deref(),
                    Some(
                        "This PR's lockfile could not be updated automatically; request merge to retry the conflict fix."
                    )
                );
                let reasons: Vec<String> = state
                    .work_db
                    .list_conflict_resolutions(None, &[], Some(&chore_id), None)
                    .unwrap()
                    .into_iter()
                    .filter_map(|row| row.failure_reason)
                    .collect();
                assert!(
                    reasons.iter().any(|reason| {
                        reason.contains("last_trunk_state=") && reason.contains("boss:") && reason.contains("https://")
                    }),
                    "test must inject internal tokens into a stored lockfile failure_reason, got {reasons:?}"
                );
                let items = state.work_db.list_attention_items_for_work_item(&chore_id).unwrap();
                assert!(
                    items.iter().any(|item| {
                        item.kind == boss_work_db::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND
                            && item.body_markdown.contains("Cargo.lock")
                    }),
                    "lockfile regeneration failure must stay visible as an attention item, got {items:?}"
                );
            }
            RefusalCase::DeferredForLiveWriter => {}
        }
    }
}

/// After the early rebase reply, CI can return the card to `in_review` before
/// a failing arm runs. The failure must still be visible as a PR-bound
/// attention item (`ci_merge_rebase_failed`).
#[tokio::test]
async fn late_arm_failure_after_ci_unblocks_files_attention_item() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/427";
    let (direct_executor, arm_entered, arm_release) =
        FakeDirectMergeExecutor::failing_gated("GitHub refused the merge request");
    let (cube, rebase_entered, rebase_release) = RebaseCube::clean_pushed_gated();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-late-arm-fail", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    expect_rebasing_reply(&sink).await;
    tokio::time::timeout(Duration::from_secs(5), rebase_entered.notified())
        .await
        .expect("rebase_workspace should have started");
    rebase_release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), arm_entered.notified())
        .await
        .expect("direct merge arm should have started");

    state
        .work_db
        .clear_chore_blocked_ci_failure(&chore_id, pr_url)
        .unwrap()
        .expect("CI block must still be clearable before the failing arm returns");
    arm_release.notify_one();

    wait_until("late arm failure surfaced as attention", || {
        state
            .work_db
            .list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .any(|item| {
                item.kind == "ci_merge_rebase_failed"
                    && item.status == "open"
                    && item.resolved_at.is_none()
                    && item
                        .body_markdown
                        .contains("This PR could not be merged; check it on GitHub and try again.")
            })
    })
    .await;

    // A later accepted Merge request on the now-unblocked, already-rebased card
    // must lower the open `ci_merge_rebase_failed` attention item.
    probe.set(failing_probe(pr_url, "head-rebased", "CLEAN"), false);
    direct_executor.succeed_with("head-rebased");
    let retry_sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &retry_sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    wait_until("later accepted Merge lowers ci_merge_rebase_failed attention", || {
        let items = state.work_db.list_attention_items_for_work_item(&chore_id).unwrap();
        let failed: Vec<_> = items
            .iter()
            .filter(|item| item.kind == "ci_merge_rebase_failed")
            .collect();
        !failed.is_empty()
            && failed
                .iter()
                .all(|item| item.status == "resolved" && item.resolved_at.is_some())
    })
    .await;
}

/// The early "Rebasing onto…" progress write runs after awaited probes. If CI
/// polling already moved the card off `ci_failure` while the behind-base check
/// is paused, the dropped progress text must never file a
/// `ci_merge_rebase_failed` attention item — neither transiently right after
/// the progress write nor after the rebase and merge arm succeed.
#[tokio::test]
async fn progress_write_after_ci_unblocks_files_no_attention_item() {
    let server = MockServer::start().await;
    let pr_url = "https://github.com/spinyfin/mono/pull/428";
    let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let (cube, rebase_entered, rebase_release) = RebaseCube::clean_pushed_gated();
    let (probe, behind_entered, behind_release) =
        ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
            .with_after_rebase_head("head-rebased")
            .with_behind_gate();
    let (state, _temp) = test_server(
        trunk_client_for(server.uri()),
        direct_executor.clone(),
        cube.clone(),
        probe.clone(),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "ci-progress-unblocked", pr_url, false, false);
    let sink = make_session_sink();

    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.clone(),
            confirmed_revisions: vec![],
        },
    )
    .await;

    // Pause in `is_pr_behind_base`, before `publish_ci_rebase_progress` runs.
    tokio::time::timeout(Duration::from_secs(5), behind_entered.notified())
        .await
        .expect("is_pr_behind_base should have started");

    // CI clears the block while the behind-base check is paused.
    state
        .work_db
        .clear_chore_blocked_ci_failure(&chore_id, pr_url)
        .unwrap()
        .expect("CI block clears before the progress write");
    behind_release.notify_one();

    // Wait until the handler has written progress, sent the early reply, and
    // entered the gated rebase (before completion / success-time lowering).
    expect_rebasing_reply(&sink).await;
    tokio::time::timeout(Duration::from_secs(5), rebase_entered.notified())
        .await
        .expect("rebase_workspace should have started after progress write");

    assert!(
        state
            .work_db
            .list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .all(|item| item.kind != "ci_merge_rebase_failed"),
        "a dropped progress update must not transiently file a ci_merge_rebase_failed attention item"
    );

    // Release the rebase and let the full rebase + merge arm complete.
    rebase_release.notify_one();
    wait_until("rebase and merge arm complete", || {
        state
            .work_db
            .get_ci_merge_rebase(&chore_id, pr_url)
            .unwrap()
            .and_then(|record| record.rebased_head_sha)
            .as_deref()
            == Some("head-rebased")
            && !direct_executor.calls().is_empty()
    })
    .await;

    assert!(
        state
            .work_db
            .list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .all(|item| item.kind != "ci_merge_rebase_failed"),
        "no ci_merge_rebase_failed attention item may exist after a successful merge"
    );
}

/// Press Merge on a card that already has a standing request. With the board
/// switch on the projected card reads as in review, which the preflight must
/// not act on.
async fn press_merge_with_active_intent(
    state: &Arc<ServerState>,
    chore_id: &str,
    pr_url: &str,
    board: bool,
) -> FrontendEvent {
    state.work_db.set_merge_intent_board(board).unwrap();
    state
        .work_db
        .record_merge_intent(chore_id, pr_url, Some("head-old"))
        .unwrap();
    assert_eq!(chore_of(&state.work_db, chore_id).status == TaskStatus::InReview, board);
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(state, &sink),
        FrontendRequest::MergeWhenReady {
            work_item_id: chore_id.to_owned(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .expect("expected a reply")
        .payload
}

#[tokio::test]
async fn active_intent_keeps_ci_failure_on_the_rebase_path() {
    for board in [true, false] {
        let server = MockServer::start().await;
        let pr_url = "https://github.com/spinyfin/mono/pull/430";
        let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
        let cube = RebaseCube::clean_pushed();
        let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
            .with_after_rebase_head("head-rebased");
        let (state, _temp) = test_server(
            trunk_client_for(server.uri()),
            direct_executor.clone(),
            cube.clone(),
            probe,
        );
        let (_, chore_id) = seed_ci_blocked_chore(&state.work_db, "intent-ci", pr_url, false, false);

        match press_merge_with_active_intent(&state, &chore_id, pr_url, board).await {
            FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "rebasing_onto_base"),
            other => panic!("board={board}: expected a rebase, got {other:?}"),
        }
        wait_until("rebased head armed", || !direct_executor.calls().is_empty()).await;
        assert_eq!(cube.rebase_calls(), 1, "board={board}");
    }
}

#[tokio::test]
async fn active_intent_keeps_conflict_and_other_blocks_off_the_direct_merge_path() {
    for board in [true, false] {
        for reason in ["merge_conflict", "review_feedback", "dependency"] {
            let server = MockServer::start().await;
            let pr_url = "https://github.com/spinyfin/mono/pull/431";
            let direct_executor = Arc::new(FakeDirectMergeExecutor::returning("head-old"));
            let cube = RebaseCube::clean_pushed();
            let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "DIRTY"), false);
            let (state, _temp) = test_server(
                trunk_client_for(server.uri()),
                direct_executor.clone(),
                cube.clone(),
                probe,
            );
            let (_, chore_id) = seed_ci_blocked_chore(&state.work_db, "intent-blocked", pr_url, false, false);
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET blocked_reason = ?2, pr_mergeable_state = 'conflicting' WHERE id = ?1",
                    [chore_id.as_str(), reason],
                )
                .unwrap();

            let reply = press_merge_with_active_intent(&state, &chore_id, pr_url, board).await;
            let reply = format!("{reply:?}");
            let expected = match reason {
                "merge_conflict" => "merge_requested",
                "review_feedback" => "Address the open review findings before merging.",
                _ => "prerequisite work to finish before merging.",
            };
            assert!(reply.contains(expected), "board={board} {reason}: {reply}");
            assert_eq!(cube.rebase_calls(), 0, "board={board} {reason}");
            assert!(direct_executor.calls().is_empty(), "board={board} {reason}");
        }
    }
}
