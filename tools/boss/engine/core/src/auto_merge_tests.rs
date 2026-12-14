use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use boss_engine_design_docs::{DesignDocsService, GitHubTreeSource};
use boss_feature_flags::{AUTOMATIC_MERGE_INTENT_FLAG, FeatureFlagsStore};
use boss_github::gh_runner::{MergeQueueEntry, PrMergeQueueSnapshot};
use boss_github::pr_files::PrFileInventoryEntry;
use boss_github::trees::{BlobFetch, RepoTree, TreeApiError, TreeApiErrorKind};
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_protocol::{EffortLevel, ExecutionKind, ExecutionStatus};

use super::*;
use crate::merge_when_ready::{
    AutomaticGithubSubmitReceipt, DequeueNotConfirmed, DirectMergeExecutor, DirectMergeSuccess,
};
use crate::work::{
    AUTO_MERGE_STATUS_INVALIDATED, AUTO_MERGE_STATUS_REVOKED, CreateExecutionInput, DispatchClaimOutcome,
    GithubMergeIntentInsertInput, MERGE_INTENT_ORIGIN_AUTOMATIC, MERGE_INTENT_ORIGIN_HUMAN, MergeQueueDeparture,
    ReviewVerdictInput, TRUNK_INTENT_WITHDRAW, WorkItemPatch,
};

const PR: &str = "https://github.com/spinyfin/mono/pull/9001";
const REPO_URL: &str = "git@github.com:spinyfin/mono.git";
const HEAD_1: &str = "1111111111111111111111111111111111111111";
const HEAD_2: &str = "2222222222222222222222222222222222222222";
const BASE_SHA: &str = "0000000000000000000000000000000000000001";
const POLICY_SHA_1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const POLICY_SHA_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn sample_policy_json(mode: &str, criteria_version: &str) -> String {
    serde_json::json!({
        "schema_version": 1,
        "criteria_version": criteria_version,
        "mode": mode,
        "max_files": 5,
        "max_changed_lines": 100,
        "allowed_root_kinds": ["chore", "task"],
        "allowed_efforts": ["trivial", "small"],
        "excluded_repairs": ["ci_fix", "conflict_remediation"],
        "categories": [
            {
                "kind": "documentation",
                "paths": ["docs/**/*.md"],
                "rubric": "Docs only."
            },
            {
                "kind": "dashboard_presentation",
                "paths": ["dashboards/**/*.json"],
                "rubric": "Presentation only."
            },
            {
                "kind": "source_comments",
                "paths": ["src/**/*.rs"],
                "rubric": "Comments only."
            },
            {
                "kind": "test_strengthening",
                "paths": ["tests/**/*.rs"],
                "rubric": "Tests only."
            }
        ],
        "deny_paths": [".github/**"],
        "semantic_rubric": "No production behavior changes."
    })
    .to_string()
}

struct FakePolicySource {
    sha: Mutex<Result<String, TreeApiError>>,
    blob: Mutex<Result<String, TreeApiError>>,
}

impl FakePolicySource {
    fn serving(sha: &str, body: String) -> Arc<Self> {
        Arc::new(Self {
            sha: Mutex::new(Ok(sha.to_owned())),
            blob: Mutex::new(Ok(body)),
        })
    }

    fn update(&self, sha: &str, body: String) {
        *self.sha.lock().unwrap() = Ok(sha.to_owned());
        *self.blob.lock().unwrap() = Ok(body);
    }

    fn go_offline(&self) {
        *self.sha.lock().unwrap() = Err(TreeApiError {
            kind: TreeApiErrorKind::Unreachable,
            message: "offline".to_owned(),
        });
    }
}

#[async_trait]
impl GitHubTreeSource for FakePolicySource {
    async fn default_branch(&self, _owner: &str, _repo: &str) -> Result<String, TreeApiError> {
        Ok("main".to_owned())
    }
    async fn head_sha(&self, _owner: &str, _repo: &str, _git_ref: &str) -> Result<String, TreeApiError> {
        self.sha.lock().unwrap().clone()
    }
    async fn markdown_tree(&self, _owner: &str, _repo: &str, sha: &str) -> Result<RepoTree, TreeApiError> {
        Ok(RepoTree {
            sha: sha.to_owned(),
            blobs: vec![],
            truncated: false,
        })
    }
    async fn fetch_blob(
        &self,
        _owner: &str,
        _repo: &str,
        _path: &str,
        _git_ref: &str,
        _etag: Option<&str>,
    ) -> Result<BlobFetch, TreeApiError> {
        self.blob.lock().unwrap().clone().map(|text| BlobFetch::Content {
            text,
            etag: None,
            rate_limit_remaining: None,
        })
    }
}

struct FakeEvidenceSource {
    result: Mutex<Result<CapturedPrEvidence, String>>,
}

impl FakeEvidenceSource {
    fn docs_pr(head_sha: &str) -> Arc<Self> {
        let diff = "diff --git a/docs/guide.md b/docs/guide.md\n--- a/docs/guide.md\n+++ b/docs/guide.md\n@@ -1 +1,2 @@\n # Title\n+Clarify steps.\n";
        let entries = vec![
            PrFileInventoryEntry::builder()
                .filename("docs/guide.md")
                .status("modified")
                .additions(1)
                .deletions(0)
                .patch("@@ -1 +1,2 @@\n # Title\n+Clarify steps.")
                .build(),
        ];
        let mut evidence = build_captured_evidence(
            &CapturedPrRef {
                canonical_pr_url: PR,
                owner_repo: "spinyfin/mono",
                pr_number: 9001,
                base_sha: BASE_SHA,
                head_sha,
            },
            1,
            &entries,
            diff,
        );
        evidence.head_repository = Some("spinyfin/mono".to_owned());
        evidence.base_ref_name = Some("main".to_owned());
        evidence.base_default_branch = Some("main".to_owned());
        Arc::new(Self {
            result: Mutex::new(Ok(evidence)),
        })
    }
}

#[async_trait]
impl PrEvidenceSource for FakeEvidenceSource {
    async fn capture_evidence(&self, _pr_url: &str, expected_head_sha: Option<&str>) -> Result<CapturedPrEvidence> {
        let evidence = self.result.lock().unwrap().clone().map_err(|msg| anyhow!("{msg}"))?;
        if let Some(expected) = expected_head_sha
            && evidence.head_sha != expected
        {
            bail!("head moved from {expected} to {}", evidence.head_sha);
        }
        Ok(evidence)
    }
}

#[derive(Default, bon::Builder)]
struct FakeDirectExecutor {
    #[builder(default)]
    human_execute_calls: Mutex<usize>,
    #[builder(default)]
    auto_submit_calls: Mutex<Vec<String>>,
    #[builder(default)]
    disarm_calls: Mutex<usize>,
    #[builder(default)]
    next_auto_result: Mutex<VecDeque<Result<AutomaticGithubSubmitReceipt, String>>>,
    #[builder(default)]
    next_auto_uncertain: Mutex<bool>,
    #[builder(default)]
    on_submit_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeDirectExecutor {
    fn queued_receipt(head: &str, entry_id: &str) -> AutomaticGithubSubmitReceipt {
        AutomaticGithubSubmitReceipt {
            head_sha: head.to_owned(),
            queue_entry_id: Some(entry_id.to_owned()),
            merged_immediately: false,
        }
    }
}

#[async_trait]
impl DirectMergeExecutor for FakeDirectExecutor {
    async fn execute(&self, _pr_url: &str) -> Result<DirectMergeSuccess> {
        *self.human_execute_calls.lock().unwrap() += 1;
        panic!("automatic merge must never invoke human --auto execute()")
    }

    async fn execute_matching_head(
        &self,
        _pr_url: &str,
        _expected_head_sha: Option<&str>,
    ) -> Result<DirectMergeSuccess> {
        *self.human_execute_calls.lock().unwrap() += 1;
        panic!("automatic merge must never invoke human --auto execute_matching_head()")
    }

    async fn disarm(&self, _pr_url: &str) -> Result<()> {
        *self.disarm_calls.lock().unwrap() += 1;
        Ok(())
    }

    async fn submit_automatic_head_bound(
        &self,
        _pr_url: &str,
        expected_head_sha: &str,
    ) -> Result<AutomaticGithubSubmitReceipt> {
        self.auto_submit_calls
            .lock()
            .unwrap()
            .push(expected_head_sha.to_owned());
        let hook = self.on_submit_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        if *self.next_auto_uncertain.lock().unwrap() {
            return Err(MergeNotAnswered::new("timed out waiting for GitHub").into());
        }
        if let Some(res) = self.next_auto_result.lock().unwrap().pop_front() {
            return res.map_err(|msg| anyhow!("{msg}"));
        }
        Ok(Self::queued_receipt(expected_head_sha, "MQE_1"))
    }
}

#[derive(Default)]
struct FakeAuthGate {
    required_on_branch: Mutex<bool>,
    statuses: Mutex<HashMap<String, String>>,
    history: Mutex<Vec<(String, String, String)>>,
    fail_publish: Mutex<bool>,
}

impl FakeAuthGate {
    fn required() -> Arc<Self> {
        let gate = Self::default();
        *gate.required_on_branch.lock().unwrap() = true;
        Arc::new(gate)
    }

    fn status(&self, sha: &str) -> Option<String> {
        self.statuses.lock().unwrap().get(sha).cloned()
    }
}

#[async_trait]
impl AutoMergeAuthorizationGate for FakeAuthGate {
    async fn verify_required_on_base_branch(&self, _owner_repo: &str, _base_branch: &str) -> Result<bool> {
        Ok(*self.required_on_branch.lock().unwrap())
    }

    async fn publish_approved(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()> {
        if *self.fail_publish.lock().unwrap() {
            bail!("status API error");
        }
        self.statuses
            .lock()
            .unwrap()
            .insert(head_sha.to_owned(), "success".to_owned());
        self.history.lock().unwrap().push((
            format!("{owner_repo}@{head_sha}"),
            "success".to_owned(),
            description.to_owned(),
        ));
        Ok(())
    }

    async fn publish_denied(&self, owner_repo: &str, head_sha: &str, description: &str) -> Result<()> {
        if *self.fail_publish.lock().unwrap() {
            bail!("status API error");
        }
        self.statuses
            .lock()
            .unwrap()
            .insert(head_sha.to_owned(), "failure".to_owned());
        self.history.lock().unwrap().push((
            format!("{owner_repo}@{head_sha}"),
            "failure".to_owned(),
            description.to_owned(),
        ));
        Ok(())
    }

    async fn read_status(&self, _owner_repo: &str, head_sha: &str) -> Result<Option<String>> {
        Ok(self.statuses.lock().unwrap().get(head_sha).cloned())
    }
}

#[derive(Default)]
struct FakeTrunkBackend {
    submits: Mutex<Vec<(String, u64, String)>>,
    cancels: Mutex<Vec<(String, u64, String)>>,
    next_submit_err: Mutex<Option<String>>,
    lookup: Mutex<Option<TrunkPrObservation>>,
    on_submit_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[async_trait]
impl AutoMergeTrunkBackend for FakeTrunkBackend {
    async fn submit_pull_request(&self, owner_repo: &str, pr_number: u64, target_branch: &str) -> Result<()> {
        self.submits
            .lock()
            .unwrap()
            .push((owner_repo.to_owned(), pr_number, target_branch.to_owned()));
        let hook = self.on_submit_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        if let Some(err) = self.next_submit_err.lock().unwrap().take() {
            bail!("{err}");
        }
        Ok(())
    }

    async fn cancel_pull_request(&self, owner_repo: &str, pr_number: u64, target_branch: &str) -> Result<()> {
        self.cancels
            .lock()
            .unwrap()
            .push((owner_repo.to_owned(), pr_number, target_branch.to_owned()));
        Ok(())
    }

    async fn lookup_pull_request(
        &self,
        _owner_repo: &str,
        _pr_number: u64,
        _target_branch: &str,
    ) -> Result<Option<TrunkPrObservation>> {
        Ok(self.lookup.lock().unwrap().clone())
    }
}

struct FakeQueueReader {
    snapshot: Mutex<PrMergeQueueSnapshot>,
}

impl FakeQueueReader {
    fn new(snapshot: PrMergeQueueSnapshot) -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(snapshot),
        })
    }
}

#[async_trait]
impl GithubQueueStateReader for FakeQueueReader {
    async fn probe_merge_queue(&self, _pr_url: &str) -> Result<PrMergeQueueSnapshot> {
        Ok(self.snapshot.lock().unwrap().clone())
    }
}

fn clean_open_probe(head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(PR)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Clean,
        }))
        .review(PrReviewState::Approved { reviewers: Vec::new() })
        .head_ref_oid(head_sha)
        .raw_merge_state_status("CLEAN")
        .labels(Vec::new())
        .build()
}

struct FakePrProbe {
    result: Mutex<Result<PrLifecycleProbe, String>>,
}

impl FakePrProbe {
    fn clean(head_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(Ok(clean_open_probe(head_sha))),
        })
    }
}

#[async_trait]
impl MergeProbe for FakePrProbe {
    async fn probe(&self, _pr_url: &str) -> Result<PrLifecycleProbe> {
        self.result.lock().unwrap().clone().map_err(|msg| anyhow!("{msg}"))
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TestHarness {
    _dir: tempfile::TempDir,
    db: Arc<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
    policy_source: Arc<FakePolicySource>,
    evidence_source: Arc<FakeEvidenceSource>,
    pr_probe: Arc<FakePrProbe>,
    executor: Arc<FakeDirectExecutor>,
    auth_gate: Arc<FakeAuthGate>,
    trunk: Arc<FakeTrunkBackend>,
    queue_reader: Arc<FakeQueueReader>,
    product_id: String,
    task_id: String,
}

impl TestHarness {
    fn new(policy_mode: &str, merge_mechanism: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
        let product = db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Mono")
                    .description("Monorepo")
                    .repo_remote_url(REPO_URL)
                    .merge_mechanism(merge_mechanism)
                    .build(),
            )
            .unwrap();
        let task = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Clarify guide")
                    .description("Doc tweak")
                    .effort_level(EffortLevel::Small)
                    .build(),
            )
            .unwrap();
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
                "UPDATE tasks SET pr_head_sha = ?2, pr_head_observation_generation = 1 WHERE id = ?1",
                rusqlite::params![task.id, HEAD_1],
            )
            .unwrap();
        record_clean_review(&db, &task.id, HEAD_1);

        let policy_source = FakePolicySource::serving(POLICY_SHA_1, sample_policy_json(policy_mode, "2026-12-11-v1"));
        let evidence_source = FakeEvidenceSource::docs_pr(HEAD_1);
        let pr_probe = FakePrProbe::clean(HEAD_1);
        let executor = Arc::new(FakeDirectExecutor::builder().build());
        let auth_gate = FakeAuthGate::required();
        let trunk = Arc::new(FakeTrunkBackend::default());
        let queue_reader = FakeQueueReader::new(
            PrMergeQueueSnapshot::builder()
                .node_id("PR_1")
                .pr_state("OPEN")
                .head_oid(HEAD_1)
                .auto_merge(false)
                .build(),
        );
        Self::builder()
            .dir(dir)
            .db(db)
            .flags(flags)
            .policy_source(policy_source)
            .evidence_source(evidence_source)
            .pr_probe(pr_probe)
            .executor(executor)
            .auth_gate(auth_gate)
            .trunk(trunk)
            .queue_reader(queue_reader)
            .product_id(product.id)
            .task_id(task.id)
            .build()
    }

    fn service(&self) -> AutoMergeService {
        let design_docs = Arc::new(DesignDocsService::with_source(self.policy_source.clone()));
        AutoMergeService::new(self.db.clone(), design_docs, self.flags.clone(), self.executor.clone())
            .with_evidence_source(self.evidence_source.clone())
            .with_pr_probe(self.pr_probe.clone())
            .with_authorization_gate(self.auth_gate.clone())
            .with_queue_reader(self.queue_reader.clone())
            .with_trunk_backend(self.trunk.clone())
            .with_policy_fetch_budget(Duration::from_secs(5))
    }

    fn proposal(&self, policy_digest: &str) -> AutomaticMergeProposal {
        let generation = self.db.pr_head_observation_generation(&self.task_id).unwrap();
        AutomaticMergeProposal::builder()
            .work_item_id(&self.task_id)
            .pr_url(PR)
            .expected_head_sha(HEAD_1)
            .expected_policy_digest(policy_digest)
            .expected_evidence_generation(generation)
            .verdict(AUTO_MERGE_VERDICT_PROPOSE)
            .category("documentation")
            .reason("Single documentation file clarification.")
            .build()
    }
}

fn record_clean_review(db: &WorkDb, task_id: &str, head_sha: &str) {
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(task_id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&exec.id],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &exec.id,
        task_id,
        &ReviewVerdictInput {
            head_sha: Some(head_sha.to_owned()),
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            findings_count: 0,
            revision_warranted: false,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn default_off_flag_runs_readonly_observation_and_blocks_admission() {
    let h = TestHarness::new("observe", "direct");
    let svc = h.service();
    assert!(!svc.is_enabled(), "automatic_merge_intent must default OFF");

    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(obs.eligible, "blockers: {:?}", obs.blockers);
    assert_eq!(obs.policy_mode, Some(Mode::Observe));

    let digest = obs.policy_digest.unwrap();
    let outcome = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert_eq!(outcome, AutomaticAdmissionOutcome::KillSwitchDisabled);
    assert!(h.executor.auto_submit_calls.lock().unwrap().is_empty());
    assert!(h.db.active_merge_intent(&h.task_id, PR).unwrap().is_none());

    // Even with the flag enabled, observe mode records the decision without
    // setting merge intent or calling GitHub.
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let observed = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(matches!(observed, AutomaticAdmissionOutcome::ObservedOnly { .. }));
    assert!(h.executor.auto_submit_calls.lock().unwrap().is_empty());
    assert!(h.db.active_merge_intent(&h.task_id, PR).unwrap().is_none());
}

#[tokio::test]
async fn github_enforce_admits_head_bound_idempotently_and_never_arms_auto_merge() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();

    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(obs.eligible, "blockers: {:?}", obs.blockers);
    let digest = obs.policy_digest.unwrap();

    let first = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let AutomaticAdmissionOutcome::Armed {
        decision_id,
        intent_id,
        receipt,
    } = first
    else {
        panic!("expected Armed, got {first:?}");
    };
    assert!(receipt.contains("enqueuePullRequest:MQE_1"));
    assert_eq!(*h.executor.auto_submit_calls.lock().unwrap(), vec![HEAD_1.to_owned()]);
    assert_eq!(*h.executor.human_execute_calls.lock().unwrap(), 0);
    assert_eq!(
        h.db.merge_intent_origin(&intent_id).unwrap().as_deref(),
        Some(MERGE_INTENT_ORIGIN_AUTOMATIC)
    );
    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_ARMED
    );

    // Retrying the identical proposal is idempotent and does NOT double-submit.
    let second = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert_eq!(
        second,
        AutomaticAdmissionOutcome::AlreadySubmitted { decision_id, intent_id }
    );
    assert_eq!(h.executor.auto_submit_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn policy_update_invalidates_older_armed_decision_and_queues_disarm() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let old_digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&old_digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));

    // Update policy on default branch HEAD.
    h.policy_source
        .update(POLICY_SHA_2, sample_policy_json("enforce", "2026-12-12-v2"));
    let _ = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();

    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );
    assert!(h.db.merge_disarm_pending(&h.task_id, PR).unwrap());
}

#[tokio::test]
async fn offline_policy_and_category_content_and_non_clean_review_reject_deterministically() {
    // Offline policy fails closed.
    let h = TestHarness::new("enforce", "direct");
    h.policy_source.go_offline();
    let obs = h
        .service()
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!obs.eligible);
    assert!(
        obs.blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::PolicyUnavailable { .. }))
    );

    // Dashboard non-presentation key (`expr`) rejected; presentation key (`title`) accepted.
    let h = TestHarness::new("enforce", "direct");
    let bad_dash_diff = "diff --git a/dashboards/a.json b/dashboards/a.json\n--- a/dashboards/a.json\n+++ b/dashboards/a.json\n@@ -1 +1 @@\n-  \"expr\": \"up\"\n+  \"expr\": \"rate(http[5m])\"\n";
    let dash_entries = vec![
        PrFileInventoryEntry::builder()
            .filename("dashboards/a.json")
            .status("modified")
            .additions(1)
            .deletions(1)
            .patch("@@ -1 +1 @@\n-  \"expr\": \"up\"\n+  \"expr\": \"rate(http[5m])\"")
            .build(),
    ];
    *h.evidence_source.result.lock().unwrap() = Ok(build_captured_evidence(
        &CapturedPrRef {
            canonical_pr_url: PR,
            owner_repo: "spinyfin/mono",
            pr_number: 9001,
            base_sha: BASE_SHA,
            head_sha: HEAD_1,
        },
        1,
        &dash_entries,
        bad_dash_diff,
    ));
    let bad_obs = h
        .service()
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!bad_obs.eligible);
    assert!(
        bad_obs
            .blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::CategoryContentRejected { .. }))
    );

    let good_dash_diff = "diff --git a/dashboards/a.json b/dashboards/a.json\n--- a/dashboards/a.json\n+++ b/dashboards/a.json\n@@ -1 +1 @@\n-  \"title\": \"Old\"\n+  \"title\": \"New\"\n";
    let good_dash_entries = vec![
        PrFileInventoryEntry::builder()
            .filename("dashboards/a.json")
            .status("modified")
            .additions(1)
            .deletions(1)
            .patch("@@ -1 +1 @@\n-  \"title\": \"Old\"\n+  \"title\": \"New\"")
            .build(),
    ];
    let mut good_dash_evidence = build_captured_evidence(
        &CapturedPrRef {
            canonical_pr_url: PR,
            owner_repo: "spinyfin/mono",
            pr_number: 9001,
            base_sha: BASE_SHA,
            head_sha: HEAD_1,
        },
        1,
        &good_dash_entries,
        good_dash_diff,
    );
    good_dash_evidence.head_repository = Some("spinyfin/mono".to_owned());
    good_dash_evidence.base_ref_name = Some("main".to_owned());
    good_dash_evidence.base_default_branch = Some("main".to_owned());
    good_dash_evidence.files[0].before_content = Some(r#"{"title":"Old","panels":[]}"#.to_owned());
    good_dash_evidence.files[0].after_content = Some(r#"{"title":"New","panels":[]}"#.to_owned());
    *h.evidence_source.result.lock().unwrap() = Ok(good_dash_evidence);
    let good_obs = h
        .service()
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(good_obs.eligible, "blockers: {:?}", good_obs.blockers);

    // Source comments: code change rejected; pure comment change accepted.
    let bad_src_diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- /dev/null\n+++ b/src/lib.rs\n@@ -0,0 +1,2 @@\n+// note\n+let x = 1;\n";
    let bad_src_entries = vec![
        PrFileInventoryEntry::builder()
            .filename("src/lib.rs")
            .status("modified")
            .additions(2)
            .deletions(0)
            .patch("@@ -0,0 +1,2 @@\n+// note\n+let x = 1;")
            .build(),
    ];
    *h.evidence_source.result.lock().unwrap() = Ok(build_captured_evidence(
        &CapturedPrRef {
            canonical_pr_url: PR,
            owner_repo: "spinyfin/mono",
            pr_number: 9001,
            base_sha: BASE_SHA,
            head_sha: HEAD_1,
        },
        1,
        &bad_src_entries,
        bad_src_diff,
    ));
    let bad_src_obs = h
        .service()
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!bad_src_obs.eligible);
    assert!(
        bad_src_obs
            .blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::CategoryContentRejected { .. }))
    );

    // Skipped-noop review does NOT satisfy exact-head clean review.
    let h2 = TestHarness::new("enforce", "direct");
    h2.db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_verdicts SET gate_outcome = ?2 WHERE work_item_id = ?1",
            rusqlite::params![h2.task_id, crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN],
        )
        .unwrap();
    let skip_obs = h2
        .service()
        .observe_eligibility(&h2.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!skip_obs.eligible);
    assert!(
        skip_obs
            .blockers
            .contains(&DeterministicBlocker::NoExactHeadCleanReview)
    );
}

#[tokio::test]
async fn trunk_requires_auth_gate_publishes_approved_denies_drifted_head_and_clears_on_disarm() {
    let h = TestHarness::new("enforce", "trunk_queue");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();

    // Without the required status check on `main`, Trunk admission fails closed.
    *h.auth_gate.required_on_branch.lock().unwrap() = false;
    let svc = h.service();
    let blocked = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!blocked.eligible);
    assert!(
        blocked
            .blockers
            .contains(&DeterministicBlocker::TrunkAuthorizationGateNotRequired {
                target_branch: "main".to_owned()
            })
    );

    // Once required on `main`, Trunk submission publishes `success` on HEAD_1
    // before calling `submitPullRequest`.
    *h.auth_gate.required_on_branch.lock().unwrap() = true;
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(obs.eligible, "blockers: {:?}", obs.blockers);
    let digest = obs.policy_digest.unwrap();
    let armed = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(matches!(armed, AutomaticAdmissionOutcome::Armed { .. }));
    assert_eq!(h.auth_gate.status(HEAD_1).as_deref(), Some("success"));
    assert_eq!(h.trunk.submits.lock().unwrap().len(), 1);
    assert!(h.db.get_active_trunk_merge_intent(&h.task_id).unwrap().is_some());

    // Observing a head move to HEAD_2 immediately posts `failure` on HEAD_2,
    // invalidates automatic auth, and stamps `boss:withdraw` on Trunk intent.
    let candidate = PendingMergeCheck {
        work_item_id: h.task_id.clone(),
        product_id: h.product_id.clone(),
        pr_url: PR.to_owned(),
    };
    svc.reconcile_observed_pr(&candidate, &clean_open_probe(HEAD_2)).await;
    assert_eq!(h.auth_gate.status(HEAD_2).as_deref(), Some("failure"));
    assert_eq!(
        h.db.get_active_trunk_merge_intent(&h.task_id)
            .unwrap()
            .unwrap()
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_WITHDRAW)
    );

    // Once cancellation confirms, the denial on HEAD_2 resets back to `success`.
    svc.on_disarm_confirmed(PR, Some(HEAD_2)).await;
    assert_eq!(h.auth_gate.status(HEAD_2).as_deref(), Some("success"));
}

#[tokio::test]
async fn writer_barrier_holds_branch_writers_until_disarm_confirms_and_ignores_readonly_and_human() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));

    // Read-only execution (`pr_review`) is NOT held by the writer barrier.
    let ro_exec =
        h.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&h.task_id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(
        h.db.claim_execution_for_dispatch(&ro_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    );

    // Branch-writing execution (`task_implementation`) invalidates automatic
    // auth, queues `disarm_pending`, and is HELD with visible wait state until
    // GitHub disarm confirms.
    let writer =
        h.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&h.task_id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert_eq!(
        h.db.claim_execution_for_dispatch(&writer.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(h.db.merge_disarm_pending(&h.task_id, PR).unwrap());
    let held = h.db.get_execution(&writer.id).unwrap();
    assert_eq!(
        held.dispatch_wait_reason.as_deref(),
        Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PREFLIGHT_HOLD)
    );
    assert_eq!(
        held.last_error.as_deref(),
        Some(crate::work::WRITER_BARRIER_HOLD_DETAIL)
    );

    // Confirming disarm immediately unblocks the writer claim.
    h.db.complete_merge_disarm(&h.task_id, PR).unwrap();
    h.db.record_auto_merge_disarm_confirmed(&h.task_id, PR, "disarmed")
        .unwrap();
    assert_eq!(
        h.db.claim_execution_for_dispatch(&writer.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[tokio::test]
async fn live_kill_switch_revokes_only_automatic_merges_resets_gate_and_does_not_resurrect() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));

    // Add a second human-merged PR to verify kill switch leaves human work untouched.
    let human_pr = "https://github.com/spinyfin/mono/pull/9002";
    let human_task =
        h.db.create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(&h.product_id)
                .name("Human merge")
                .description("Human requested")
                .build(),
        )
        .unwrap();
    h.db.update_work_item(
        &human_task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(human_pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let human_intent =
        h.db.record_merge_intent(&human_task.id, human_pr, Some(HEAD_1))
            .unwrap();
    h.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&human_task.id)
            .pr_url(human_pr)
            .head_sha(HEAD_1)
            .build(),
        "{}",
    )
    .unwrap();

    // Seed a denied head to verify kill switch resets it to approve-everything.
    let active_decision_id = h.db.current_auto_merge(PR).unwrap().unwrap().decision_id;
    h.db.record_auto_merge_head_denied(&active_decision_id, "spinyfin/mono", HEAD_2)
        .unwrap();
    h.auth_gate
        .publish_denied("spinyfin/mono", HEAD_2, "denied")
        .await
        .unwrap();

    // Flip live kill switch OFF.
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, false).unwrap();
    let revoked = svc.on_flag_changed(false).await.unwrap();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].pr_url, PR);
    assert!(revoked[0].disarm_queued);
    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_REVOKED
    );
    assert!(h.db.active_merge_intent(&h.task_id, PR).unwrap().is_none());
    assert!(h.db.merge_disarm_pending(&h.task_id, PR).unwrap());
    assert_eq!(h.auth_gate.status(HEAD_2).as_deref(), Some("success"));

    // Human merge intent and GitHub submission are completely untouched.
    let still_human = h.db.active_merge_intent(&human_task.id, human_pr).unwrap().unwrap();
    assert_eq!(still_human.id, human_intent.id);
    assert_eq!(
        h.db.merge_intent_origin(&still_human.id).unwrap().as_deref(),
        Some(MERGE_INTENT_ORIGIN_HUMAN)
    );
    assert!(
        h.db.get_active_github_merge_intent(&human_task.id, human_pr)
            .unwrap()
            .is_some()
    );
    assert!(!h.db.merge_disarm_pending(&human_task.id, human_pr).unwrap());

    // Turning the flag back ON bumps control_epoch and never resurrects the
    // revoked decision.
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    svc.on_flag_changed(true).await.unwrap();
    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_REVOKED
    );
}

#[tokio::test]
async fn late_github_success_after_midflight_kill_switch_queues_durable_disarm() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let flags_clone = h.flags.clone();
    *h.executor.on_submit_hook.lock().unwrap() = Some(Arc::new(move || {
        flags_clone.set(AUTOMATIC_MERGE_INTENT_FLAG, false).unwrap();
    }));
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    let outcome = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        AutomaticAdmissionOutcome::RevokedAfterLateSuccess { .. }
    ));
    assert!(h.db.merge_disarm_pending(&h.task_id, PR).unwrap());
}

#[tokio::test]
async fn restart_reconciliation_resolves_uncertain_submissions_and_repairs_or_alerts_gate() {
    // Case 1: Uncertain GitHub submission found live on exact head -> reconciled to armed without resubmit.
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    *h.executor.next_auto_uncertain.lock().unwrap() = true;
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    let outcome = svc
        .admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(matches!(outcome, AutomaticAdmissionOutcome::SubmissionUncertain { .. }));
    assert_eq!(h.executor.auto_submit_calls.lock().unwrap().len(), 1);

    // Simulate restart where GitHub actually accepted HEAD_1 into the merge queue.
    *h.queue_reader.snapshot.lock().unwrap() = PrMergeQueueSnapshot::builder()
        .node_id("PR_1")
        .pr_state("OPEN")
        .head_oid(HEAD_1)
        .entry_id("MQE_RECOVERED")
        .entry(MergeQueueEntry {
            state: "QUEUED".to_owned(),
            position: Some(1),
            enqueued_at: None,
        })
        .auto_merge(false)
        .build();
    let report = svc.reconcile_startup().await.unwrap();
    assert_eq!(report.reconciled_armed, 1);
    assert_eq!(
        h.executor.auto_submit_calls.lock().unwrap().len(),
        1,
        "must never resubmit"
    );
    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_ARMED
    );

    // Next startup sees armed row with missing auth-gate status and repairs it.
    h.auth_gate.statuses.lock().unwrap().clear();
    let report2 = svc.reconcile_startup().await.unwrap();
    assert_eq!(report2.gate_repaired, 1);
    assert_eq!(h.auth_gate.status(HEAD_1).as_deref(), Some("success"));

    // If gate status repair fails, files a visible attention item.
    h.auth_gate.statuses.lock().unwrap().clear();
    *h.auth_gate.fail_publish.lock().unwrap() = true;
    let report3 = svc.reconcile_startup().await.unwrap();
    assert_eq!(report3.gate_alerts_filed, 1);
    let attentions = h.db.list_attention_items_for_work_item(&h.task_id).unwrap();
    assert!(
        attentions
            .iter()
            .any(|a| a.kind == AUTO_MERGE_GATE_FAILURE_ATTENTION_KIND)
    );
}

#[tokio::test]
async fn automatic_github_dequeue_is_final_and_manual_dequeue_records_veto() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));

    // Even failed_checks ends an automatic-origin intent (no repair continuation).
    let future_ts = boss_engine_utils::epoch_time::now_epoch_secs() + 120;
    let dep =
        h.db.note_merge_intent_left_queue_at_head(&h.task_id, PR, "FAILED_CHECKS", future_ts, Some(HEAD_1))
            .unwrap();
    assert_eq!(dep, MergeQueueDeparture::Ended);
    assert!(h.db.active_merge_intent(&h.task_id, PR).unwrap().is_none());
    assert!(h.db.auto_merge_controls_for_pr(PR).unwrap().veto.is_none());

    // Manual dequeue ends automatic intent AND records a durable PR veto.
    let h2 = TestHarness::new("enforce", "direct");
    h2.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc2 = h2.service();
    let obs2 = svc2
        .observe_eligibility(&h2.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest2 = obs2.policy_digest.unwrap();
    assert!(matches!(
        svc2.admit_and_submit(h2.proposal(&digest2), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));
    let dep2 = h2
        .db
        .note_merge_intent_left_queue_at_head(&h2.task_id, PR, "MANUALLY_REMOVED", future_ts, Some(HEAD_1))
        .unwrap();
    assert_eq!(dep2, MergeQueueDeparture::Ended);
    assert!(
        h2.db
            .auto_merge_controls_for_pr(PR)
            .unwrap()
            .veto
            .is_some_and(|v| v.active)
    );
}

#[tokio::test]
async fn disarm_stopped_merge_keeps_disarm_pending_when_dequeue_not_confirmed() {
    struct UnconfirmedDequeueExecutor;

    #[async_trait]
    impl DirectMergeExecutor for UnconfirmedDequeueExecutor {
        async fn execute(&self, _pr_url: &str) -> Result<DirectMergeSuccess> {
            unreachable!("not used")
        }

        async fn disarm(&self, _pr_url: &str) -> Result<()> {
            Err(DequeueNotConfirmed {
                reason: "mergeQueueEntry is null without a fresh RemovedFromMergeQueueEvent".to_owned(),
                before_removed_event_id: None,
            }
            .into())
        }

        async fn auto_merge_enabled(&self, _pr_url: &str) -> Result<bool> {
            // Even though GitHub auto-merge is off, unconfirmed dequeue must
            // NOT clear disarm_pending.
            Ok(false)
        }
    }

    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));
    svc.on_flag_changed(false).await.unwrap();
    assert!(h.db.merge_disarm_pending(&h.task_id, PR).unwrap());

    let candidate = crate::work::PendingMergeCheck {
        work_item_id: h.task_id.clone(),
        product_id: h.product_id.clone(),
        pr_url: PR.to_owned(),
    };
    let publisher = boss_execution_contracts::test_doubles::RecordingPublisher::default();
    crate::merge_when_ready::disarm_stopped_merge(h.db.as_ref(), &publisher, &candidate, &UnconfirmedDequeueExecutor)
        .await;
    assert!(
        h.db.merge_disarm_pending(&h.task_id, PR).unwrap(),
        "unconfirmed dequeue must stay disarm_pending even when auto_merge_enabled is false"
    );
}

#[tokio::test]
async fn trunk_restart_reconciliation_handles_exact_head_drift_and_absent_without_resubmit() {
    // Case A: uncertain Trunk submission found queued on exact approved head -> armed.
    let h = TestHarness::new("enforce", "trunk_queue");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    *h.trunk.next_submit_err.lock().unwrap() = Some("504 gateway timeout".to_owned());
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::SubmissionUncertain { .. }
    ));
    assert_eq!(h.trunk.submits.lock().unwrap().len(), 1);

    *h.trunk.lookup.lock().unwrap() = Some(TrunkPrObservation {
        pr_sha: Some(HEAD_1.to_owned()),
        state: "waiting".to_owned(),
    });
    let report = svc.reconcile_startup().await.unwrap();
    assert_eq!(report.reconciled_armed, 1);
    assert_eq!(h.trunk.submits.lock().unwrap().len(), 1, "must never resubmit");
    assert_eq!(
        h.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_ARMED
    );

    // Case B: uncertain Trunk submission found queued on drifted head -> deny gate + cancel.
    let h2 = TestHarness::new("enforce", "trunk_queue");
    h2.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    *h2.trunk.next_submit_err.lock().unwrap() = Some("504 gateway timeout".to_owned());
    let svc2 = h2.service();
    let obs2 = svc2
        .observe_eligibility(&h2.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest2 = obs2.policy_digest.unwrap();
    assert!(matches!(
        svc2.admit_and_submit(h2.proposal(&digest2), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::SubmissionUncertain { .. }
    ));
    *h2.trunk.lookup.lock().unwrap() = Some(TrunkPrObservation {
        pr_sha: Some(HEAD_2.to_owned()),
        state: "waiting".to_owned(),
    });
    let report2 = svc2.reconcile_startup().await.unwrap();
    assert_eq!(report2.reconciled_disarm_queued, 1);
    assert_eq!(h2.auth_gate.status(HEAD_2).as_deref(), Some("failure"));
    assert_eq!(h2.trunk.cancels.lock().unwrap().len(), 1);
    assert_eq!(h2.trunk.submits.lock().unwrap().len(), 1);

    // Case C: uncertain Trunk submission absent on backend -> failed without resubmit.
    let h3 = TestHarness::new("enforce", "trunk_queue");
    h3.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    *h3.trunk.next_submit_err.lock().unwrap() = Some("504 gateway timeout".to_owned());
    let svc3 = h3.service();
    let obs3 = svc3
        .observe_eligibility(&h3.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest3 = obs3.policy_digest.unwrap();
    assert!(matches!(
        svc3.admit_and_submit(h3.proposal(&digest3), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::SubmissionUncertain { .. }
    ));
    *h3.trunk.lookup.lock().unwrap() = None;
    let report3 = svc3.reconcile_startup().await.unwrap();
    assert_eq!(report3.reconciled_failed, 1);
    assert_eq!(h3.trunk.submits.lock().unwrap().len(), 1, "must never resubmit");
}

#[tokio::test]
async fn approve_by_default_and_observation_kill_switch_on_sweep() {
    let h = TestHarness::new("enforce", "direct");
    // Kill switch is OFF by default; ordinary PR must still receive approve-by-default.
    let svc = h.service();
    let candidate = PendingMergeCheck {
        work_item_id: h.task_id.clone(),
        product_id: h.product_id.clone(),
        pr_url: PR.to_owned(),
    };
    svc.reconcile_observed_pr(&candidate, &clean_open_probe(HEAD_1)).await;
    assert_eq!(h.auth_gate.status(HEAD_1).as_deref(), Some("success"));

    // Turning automatic_merge_observation OFF stops sweep-driven policy/diff fetches.
    let h2 = TestHarness::new("enforce", "direct");
    h2.flags.set(AUTOMATIC_MERGE_OBSERVATION_FLAG, false).unwrap();
    *h2.evidence_source.result.lock().unwrap() = Err("must not be fetched when observation flag is off".to_owned());
    let svc2 = h2.service();
    let candidate2 = PendingMergeCheck {
        work_item_id: h2.task_id.clone(),
        product_id: h2.product_id.clone(),
        pr_url: PR.to_owned(),
    };
    svc2.reconcile_observed_pr(&candidate2, &clean_open_probe(HEAD_1)).await;
    assert_eq!(h2.auth_gate.status(HEAD_1).as_deref(), Some("success"));
}

#[tokio::test]
async fn denied_head_persists_across_restart_and_retries_after_publish_failure() {
    let h = TestHarness::new("enforce", "direct");
    h.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc = h.service();
    let obs = svc
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest = obs.policy_digest.unwrap();
    assert!(matches!(
        svc.admit_and_submit(h.proposal(&digest), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));
    let decision_id = h.db.current_auto_merge(PR).unwrap().unwrap().decision_id;
    h.db.record_auto_merge_head_denied(&decision_id, "spinyfin/mono", HEAD_2)
        .unwrap();
    h.auth_gate
        .publish_denied("spinyfin/mono", HEAD_2, "denied")
        .await
        .unwrap();

    // First restoration attempt fails -> denial MUST remain persisted in DB.
    *h.auth_gate.fail_publish.lock().unwrap() = true;
    svc.on_disarm_confirmed(PR, Some(HEAD_2)).await;
    assert_eq!(h.db.auto_merge_denied_heads(Some(PR)).unwrap().len(), 1);
    assert_eq!(h.auth_gate.status(HEAD_2).as_deref(), Some("failure"));

    // Fresh service instance (simulating restart) retries and clears only on success.
    *h.auth_gate.fail_publish.lock().unwrap() = false;
    let restarted = h.service();
    restarted.on_disarm_confirmed(PR, Some(HEAD_2)).await;
    assert!(h.db.auto_merge_denied_heads(Some(PR)).unwrap().is_empty());
    assert_eq!(h.auth_gate.status(HEAD_2).as_deref(), Some("success"));
}

#[tokio::test]
async fn github_route_requires_auth_gate_and_rejects_fork_non_default_and_missing_probe() {
    // Missing required auth gate blocks GitHub direct route.
    let h = TestHarness::new("enforce", "direct");
    *h.auth_gate.required_on_branch.lock().unwrap() = false;
    let obs = h
        .service()
        .observe_eligibility(&h.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!obs.eligible);
    assert!(
        obs.blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::TrunkAuthorizationGateNotRequired { .. }))
    );

    // Unavailable live probe fails closed when caller passes live_probe = None.
    let h2 = TestHarness::new("enforce", "direct");
    *h2.pr_probe.result.lock().unwrap() = Err("github unreachable".to_owned());
    let obs2 = h2.service().observe_eligibility(&h2.task_id, PR, None).await.unwrap();
    assert!(!obs2.eligible);
    assert!(
        obs2.blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::LiveProbeUnavailable { .. }))
    );

    // Fork head and non-default base branch are rejected.
    let h3 = TestHarness::new("enforce", "direct");
    {
        let mut guard = h3.evidence_source.result.lock().unwrap();
        let ev = guard.as_mut().unwrap();
        ev.head_repository = Some("external/mono".to_owned());
        ev.base_ref_name = Some("release-1".to_owned());
        ev.base_default_branch = Some("main".to_owned());
    }
    let obs3 = h3
        .service()
        .observe_eligibility(&h3.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    assert!(!obs3.eligible);
    assert!(
        obs3.blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::ForkHeadNotAllowed { .. }))
    );
    assert!(
        obs3.blockers
            .iter()
            .any(|b| matches!(b, DeterministicBlocker::NonDefaultBaseBranch { .. }))
    );
}

#[tokio::test]
async fn content_analyzers_and_diff_completeness_fail_closed() {
    // Dashboard JSON rejects thresholds and links even in valid JSON.
    let before = serde_json::json!({"title": "A", "panels": [{"thresholds": {"mode": "absolute"}, "links": []}]});
    let after_thresh =
        serde_json::json!({"title": "A", "panels": [{"thresholds": {"mode": "percentage"}, "links": []}]});
    assert!(verify_dashboard_presentation_json(&before, &after_thresh).is_err());
    let after_links = serde_json::json!({"title": "A", "panels": [{"thresholds": {"mode": "absolute"}, "links": [{"url": "https://x"}]}]});
    assert!(verify_dashboard_presentation_json(&before, &after_links).is_err());

    // Source comments reject inline code after block comment and pointer deref lines.
    assert!(verify_source_comments_only_patch("src/a.rs", "@@ -1 +1 @@\n+/* note */ launch();").is_err());
    assert!(verify_source_comments_only_patch("src/a.rs", "@@ -1 +1 @@\n+*ptr = 1;").is_err());
    assert!(verify_source_comments_only_patch("src/a.rs", "@@ -1 +1 @@\n+*/ launch();").is_err());
    assert!(verify_source_comments_only_patch("src/a.rs", "@@ -1 +1 @@\n+/* pure block comment */").is_ok());

    // Truncated hunk or line-count mismatch marks patch_complete = false and complete = false.
    let truncated_diff =
        "diff --git a/docs/a.md b/docs/a.md\n--- a/docs/a.md\n+++ b/docs/a.md\n@@ -1,2 +1,3 @@\n line1\n+added1\n";
    let entries = vec![
        PrFileInventoryEntry::builder()
            .filename("docs/a.md")
            .status("modified")
            .additions(2)
            .deletions(0)
            .patch("@@ -1,2 +1,3 @@\n line1\n+added1")
            .build(),
    ];
    let ev = build_captured_evidence(
        &CapturedPrRef {
            canonical_pr_url: PR,
            owner_repo: "spinyfin/mono",
            pr_number: 9001,
            base_sha: BASE_SHA,
            head_sha: HEAD_1,
        },
        1,
        &entries,
        truncated_diff,
    );
    assert!(!ev.complete);
    assert!(!ev.files[0].patch_complete);
}

#[tokio::test]
async fn owner_hold_signals_trigger_disarm_policy_removal_and_revoked_uncertain_reconciliation() {
    // C6: operator_questions, pending finding dispositions, and execution-scoped attention block readiness.
    let h = TestHarness::new("enforce", "direct");
    h.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_1', ?1, 'exec_1', 'prop_1', '{}', 'open', '1700000000')",
            [&h.task_id],
        )
        .unwrap();
    let facts =
        h.db.auto_merge_readiness_facts(&h.task_id, PR, HEAD_1)
            .unwrap()
            .unwrap();
    assert!(facts.has_open_owner_question);

    // C11: parking a task with an armed GitHub submission moves github_merge_intents to disarm_pending.
    let h2 = TestHarness::new("enforce", "direct");
    h2.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc2 = h2.service();
    let obs2 = svc2
        .observe_eligibility(&h2.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest2 = obs2.policy_digest.unwrap();
    assert!(matches!(
        svc2.admit_and_submit(h2.proposal(&digest2), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));
    h2.db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '1700000000' WHERE id = ?1", [&h2.task_id])
        .unwrap();
    assert!(
        h2.db.merge_disarm_pending(&h2.task_id, PR).unwrap(),
        "parking an armed automatic merge must move github_merge_intents to disarm_pending"
    );

    // C12: removing BOSS_AUTO_MERGE.json on unchanged head revokes armed decision on sweep.
    let h3 = TestHarness::new("enforce", "direct");
    h3.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    let svc3 = h3.service();
    let obs3 = svc3
        .observe_eligibility(&h3.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest3 = obs3.policy_digest.unwrap();
    assert!(matches!(
        svc3.admit_and_submit(h3.proposal(&digest3), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::Armed { .. }
    ));
    h3.policy_source.go_offline();
    let cand3 = PendingMergeCheck {
        work_item_id: h3.task_id.clone(),
        product_id: h3.product_id.clone(),
        pr_url: PR.to_owned(),
    };
    svc3.reconcile_observed_pr(&cand3, &clean_open_probe(HEAD_1)).await;
    assert_eq!(
        h3.db.current_auto_merge(PR).unwrap().unwrap().status,
        AUTO_MERGE_STATUS_INVALIDATED
    );

    // C10: uncertain submission whose authorization is then revoked is still reconciled on startup and disarmed.
    let h4 = TestHarness::new("enforce", "direct");
    h4.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, true).unwrap();
    *h4.executor.next_auto_uncertain.lock().unwrap() = true;
    let svc4 = h4.service();
    let obs4 = svc4
        .observe_eligibility(&h4.task_id, PR, Some(&clean_open_probe(HEAD_1)))
        .await
        .unwrap();
    let digest4 = obs4.policy_digest.unwrap();
    assert!(matches!(
        svc4.admit_and_submit(h4.proposal(&digest4), Some(&clean_open_probe(HEAD_1)))
            .await
            .unwrap(),
        AutomaticAdmissionOutcome::SubmissionUncertain { .. }
    ));
    h4.flags.set(AUTOMATIC_MERGE_INTENT_FLAG, false).unwrap();
    svc4.on_flag_changed(false).await.unwrap();
    assert!(h4.db.has_pending_auto_merge_work().unwrap());
    *h4.queue_reader.snapshot.lock().unwrap() = PrMergeQueueSnapshot::builder()
        .node_id("PR_1")
        .pr_state("OPEN")
        .head_oid(HEAD_1)
        .entry_id("MQE_LATE")
        .entry(MergeQueueEntry {
            state: "QUEUED".to_owned(),
            position: Some(1),
            enqueued_at: None,
        })
        .auto_merge(false)
        .build();
    let report4 = svc4.reconcile_startup().await.unwrap();
    assert_eq!(report4.reconciled_disarm_queued, 1);
    assert!(h4.db.merge_disarm_pending(&h4.task_id, PR).unwrap());
}
