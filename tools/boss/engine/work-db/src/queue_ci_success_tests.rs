use super::*;
use crate::{CiRemediationInsertInput, ProposalApplyFlags, SubmitWorkerProposalInput};
use boss_github::gh_runner::{GhResponse, GhRunnerError};
use boss_protocol::{ProposalKind, ProposalState, QueueCiRun};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// The `queue_repair_accepts_advanced_main` switch, on and off.
const ADVANCED_MAIN_OK: bool = true;
const CURRENT_MAIN_ONLY: bool = false;

/// A full commit SHA, recognisable by its one repeated character.
fn sha(digit: &str) -> String {
    digit.repeat(40)
}

/// `commit` and its ancestors, nearest first.
fn history<'a>(parents: &'a HashMap<String, String>, commit: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::successors(Some(commit), |child| parents.get(*child).map(String::as_str))
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Github {
    main: String,
    head: String,
    /// Child commit to parent. `main` is d→a, the head `b` sits on `a`, and
    /// the failed queue commit `c` sits on the queue base `d`.
    parents: HashMap<String, String>,
    /// `mergeable` on successive PR reads; the last one repeats.
    mergeable: Mutex<VecDeque<Option<bool>>>,
    /// Commit the failed queue build tested.
    failed_build_commit: String,
    statuses: Vec<Value>,
    checks: Vec<Value>,
    unavailable: bool,
    job_passed: bool,
    build_commit: String,
    /// Step key the captured build reports for its failed job; `None`
    /// models a Buildkite lookup that fails, as it did at capture time.
    step_lookup: Option<String>,
}

impl Default for Github {
    fn default() -> Self {
        Self {
            main: "a".repeat(40),
            head: "b".repeat(40),
            parents: [("a", "d"), ("b", "a"), ("c", "d")]
                .map(|(child, parent)| (sha(child), sha(parent)))
                .into(),
            mergeable: Mutex::new([Some(true)].into()),
            failed_build_commit: "c".repeat(40),
            statuses: vec![json!({"context": "buildkite/mono/bazel-build-test", "state": "success",
                "target_url": "https://buildkite.com/acme/mono/builds/2"})],
            checks: vec![],
            unavailable: false,
            job_passed: true,
            build_commit: "b".repeat(40),
            step_lookup: None,
        }
    }
}

#[async_trait::async_trait]
impl QueueCiJobVerifier for Github {
    async fn verify_job(&self, url: &str, job_key: &str, verified_head_sha: &str) -> Result<()> {
        ensure!(
            self.build_commit == verified_head_sha,
            "Buildkite build commit differs from verified head"
        );
        assert_eq!(url, "https://buildkite.com/acme/mono/builds/2");
        assert_eq!(job_key, "mono/bazel-build-test");
        ensure!(self.job_passed, "captured step did not pass");
        Ok(())
    }

    async fn step_key(&self, build_url: &str, job_id: &str) -> Result<Option<String>> {
        assert_eq!(build_url, "https://buildkite.com/acme/mono/builds/1");
        assert_eq!(job_id, "failed");
        let step = self.step_lookup.clone().context("Buildkite unavailable")?;
        Ok(Some(step))
    }

    async fn build_commit(&self, build_url: &str) -> Result<String> {
        assert_eq!(build_url, "https://buildkite.com/acme/mono/builds/1");
        Ok(self.failed_build_commit.clone())
    }
}

impl Github {
    /// `main` moved on by one commit after the head was built.
    fn with_advanced_main() -> Self {
        let mut github = Self::default();
        github.parents.insert(sha("9"), sha("a"));
        github.main = sha("9");
        github
    }

    fn compare(&self, path: &str) -> Value {
        let (base, head) = path
            .split_once("/compare/")
            .and_then(|(_, range)| range.split_once("..."))
            .expect("compare path");
        let head = head.split('?').next().unwrap();
        let merge_base =
            history(&self.parents, base).find(|commit| history(&self.parents, head).any(|other| other == *commit));
        let status = match merge_base {
            _ if base == head => "identical",
            Some(found) if found == base => "ahead",
            Some(found) if found == head => "behind",
            _ => "diverged",
        };
        json!({"status": status, "merge_base_commit": {"sha": merge_base}})
    }
}

#[async_trait::async_trait]
impl GhRunner for Github {
    async fn rest_get(&self, path: &str, _: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        if self.unavailable {
            return Err(GhRunnerError::transient("provider unavailable"));
        }
        let body = if path.contains("/pulls/") {
            let mut mergeable = self.mergeable.lock().unwrap();
            let next = match mergeable.len() {
                1 => mergeable[0],
                _ => mergeable.pop_front().unwrap(),
            };
            json!({"state":"open", "mergeable":next, "base":{"ref":"main"}, "head":{"sha":self.head}})
        } else if path.contains("/git/ref/") {
            json!({"object":{"sha":self.main}})
        } else if path.contains("/compare/") {
            self.compare(path)
        } else if path.contains("/check-runs?") {
            json!({"check_runs": self.checks})
        } else {
            assert!(path.contains("/status?"), "{path}");
            json!({"statuses":self.statuses})
        };
        Ok(GhResponse { body })
    }
    async fn graphql(&self, _: &str, _: &[(&str, &str)], _: Option<&str>) -> std::result::Result<Value, GhRunnerError> {
        panic!("unexpected GraphQL call")
    }
    async fn rest_patch(
        &self,
        _: &str,
        _: &[(&str, &str)],
        _: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("verification must not mutate GitHub")
    }
    async fn rest_post(&self, _: &str, _: &Value, _: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("verification must not mutate GitHub")
    }
}

fn fixture(db: &WorkDb) -> (String, String, RunDoneProposalPayload) {
    fixture_with(
        db,
        json!([{"name":"buildkite/mono/bazel-build-test",
        "target_url":"https://buildkite.com/acme/mono/builds/1#failed",
        "job_key":"mono/bazel-build-test", "provider":"buildkite",
        "verification":[
            {"kind":"build", "tool":"bazel", "command":"bazel build //..."},
            {"kind":"test", "tool":"bazel", "command":"bazel test //..."}
        ]}]),
    )
}

fn fixture_with(db: &WorkDb, failed_checks: Value) -> (String, String, RunDoneProposalPayload) {
    let product = crate::test_support::create_test_product(db);
    let revision = crate::test_support::create_test_chore(db, product.id.clone(), "Fix queue CI");
    let execution = crate::test_support::create_ready_chore_execution(db, revision.id.clone());
    let attempt = db
        .insert_ci_remediation_with_queue_base(
            CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: revision.id.clone(),
                pr_url: "https://github.com/acme/mono/pull/1".into(),
                pr_number: 1,
                head_branch: "fix".into(),
                head_sha_at_trigger: "e".repeat(40),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: failed_checks.to_string(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("c".repeat(40)),
            },
            Some(&"d".repeat(40)),
        )
        .unwrap()
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    let evidence = QueueCiEvidence::builder()
        .main_sha("a".repeat(40))
        .verified_head_sha("b".repeat(40))
        .queue_sha("c".repeat(40))
        .queue_base_sha("d".repeat(40))
        .runs(vec![QueueCiRun {
            check_name: "buildkite/mono/bazel-build-test".into(),
            source_url: "https://buildkite.com/acme/mono/builds/1#failed".into(),
            command: "bazel test //pkg:failed //touched/...".into(),
            exit_code: 0,
            output: "all targets passed".into(),
            coverage: "failed target and touched packages".into(),
        }])
        .build();
    (
        execution.id,
        revision.id,
        RunDoneProposalPayload {
            outcome: RunDoneOutcome::Delivered,
            summary: "Rebased fix passes CI".into(),
            question: None,
            queue_ci_evidence: Some(evidence),
            superseded_by: None,
        },
    )
}

fn submit(
    db: &WorkDb,
    execution: &str,
    revision: &str,
    payload: &str,
    proof: Option<&VerifiedQueueCi>,
    key: &str,
) -> ProposalState {
    db.submit_worker_proposal_with_verified_ci(
        SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: revision,
            kind: ProposalKind::RunDone,
            payload_json: payload,
            idempotency_key: key,
        },
        None,
        &|_| false,
        ProposalApplyFlags::default(),
        Ok(proof),
    )
    .unwrap()
    .unwrap()
    .proposal
    .state
}

#[tokio::test]
async fn rebased_head_job_success_satisfies_sweep_contract_with_targeted_or_no_local_runs() {
    for ci_only in [false, true] {
        let (_dir, db) = crate::test_support::open_db();
        let (execution, revision, mut payload) = fixture(&db);
        if ci_only {
            payload.queue_ci_evidence.as_mut().unwrap().runs.clear();
        }
        let json = serde_json::to_string(&payload).unwrap();
        let proof = db
            .prepare_queue_ci_success(
                &execution,
                &json,
                &Github::default(),
                &Github::default(),
                ADVANCED_MAIN_OK,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            submit(&db, &execution, &revision, &json, Some(&proof), "verified"),
            ProposalState::Applied
        );
        assert!(db.has_verified_queue_delivery(&execution, &"b".repeat(40)).unwrap());
    }
}

#[tokio::test]
async fn missing_stale_wrong_job_or_nonpassing_provider_results_cannot_mint_proof() {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, revision, payload) = fixture(&db);
    let encoded = serde_json::to_string(&payload).unwrap();
    for (scenario, accept_advanced_main) in [
        "missing",
        "pending",
        "failure",
        "wrong-job",
        "wrong-org",
        "rewritten-main",
        "old-head",
        "old-build",
        "diverged",
        "unavailable",
        "provider-job-failed",
        "skipped",
    ]
    .into_iter()
    .flat_map(|scenario| [(scenario, true), (scenario, false)])
    {
        let mut github = if accept_advanced_main {
            Github::with_advanced_main()
        } else {
            Github::default()
        };
        match scenario {
            "missing" => github.statuses.clear(),
            "pending" | "failure" => github.statuses[0]["state"] = scenario.into(),
            "wrong-job" => github.statuses[0]["context"] = "buildkite/mono/checks".into(),
            "wrong-org" => github.statuses[0]["target_url"] = "https://buildkite.com/other/mono/builds/2".into(),
            "rewritten-main" => github.main = sha("f"),
            "old-build" => github.build_commit = "e".repeat(40),
            "old-head" => github.head = "f".repeat(40),
            "diverged" => {
                github.parents.insert(sha("b"), sha("d"));
            }
            "unavailable" => github.unavailable = true,
            "provider-job-failed" => github.job_passed = false,
            "skipped" => {
                github.statuses.clear();
                github.checks = vec![json!({"name":"buildkite/mono/bazel-build-test", "status":"completed",
                    "conclusion":"skipped", "app":{"slug":"buildkite"},
                    "details_url":"https://buildkite.com/acme/mono/builds/2"})];
            }
            _ => unreachable!(),
        }
        assert!(
            db.prepare_queue_ci_success(&execution, &encoded, &github, &github, accept_advanced_main)
                .await
                .is_err(),
            "{scenario} accept_advanced_main={accept_advanced_main}"
        );
    }
    for key in ["first", "second", "third"] {
        assert_eq!(
            submit(&db, &execution, &revision, &encoded, None, key),
            ProposalState::Rejected
        );
    }
    let mut forged: Value = serde_json::from_str(&encoded).unwrap();
    forged["verified_ci"] = json!({"passed":true});
    assert_eq!(
        submit(&db, &execution, &revision, &forged.to_string(), None, "forged"),
        ProposalState::Rejected
    );
}

#[tokio::test]
async fn proof_cannot_cover_changed_evidence_or_hide_failed_local_runs() {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, revision, mut payload) = fixture(&db);
    let proof = db
        .prepare_queue_ci_success(
            &execution,
            &serde_json::to_string(&payload).unwrap(),
            &Github::default(),
            &Github::default(),
            ADVANCED_MAIN_OK,
        )
        .await
        .unwrap()
        .unwrap();
    payload.queue_ci_evidence.as_mut().unwrap().queue_sha = "f".repeat(40);
    assert_eq!(
        submit(
            &db,
            &execution,
            &revision,
            &serde_json::to_string(&payload).unwrap(),
            Some(&proof),
            "changed"
        ),
        ProposalState::Rejected
    );
    payload.queue_ci_evidence.as_mut().unwrap().queue_sha = "c".repeat(40);
    payload.queue_ci_evidence.as_mut().unwrap().runs[0].exit_code = 1;
    let json = serde_json::to_string(&payload).unwrap();
    let proof = db
        .prepare_queue_ci_success(
            &execution,
            &json,
            &Github::default(),
            &Github::default(),
            ADVANCED_MAIN_OK,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        submit(&db, &execution, &revision, &json, Some(&proof), "failed-local"),
        ProposalState::Rejected
    );
}

#[tokio::test]
async fn check_runs_require_success_from_buildkite_and_every_captured_job() {
    let mut github = Github::default();
    github.statuses.clear();
    github.checks = vec![json!({"name":"buildkite/mono/bazel-build-test", "status":"completed",
        "conclusion":"success", "app":{"slug":"buildkite"},
        "details_url":"https://buildkite.com/acme/mono/builds/2"})];
    let (_dir, db) = crate::test_support::open_db();
    let (execution, _, payload) = fixture(&db);
    let json = serde_json::to_string(&payload).unwrap();
    assert!(
        db.prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
            .await
            .unwrap()
            .is_some()
    );
    github.checks[0]["app"]["slug"] = "another-app".into();
    assert!(
        db.prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
            .await
            .is_err()
    );
    let other = json!({"job_key":"mono/mac-app", "target_url":"https://buildkite.com/acme/mono/builds/1"});
    assert!(passing_job_urls(&other, "mono/mac-app", &Github::default().statuses, &[]).is_err());
}

#[test]
fn native_and_branch_mac_jobs_use_the_published_native_context() {
    let statuses = vec![json!({"context":"buildkite/mono/mac-app-build", "state":"success",
        "target_url":"https://buildkite.com/acme/mono/builds/2"})];
    for key in ["mono/mac-app-build", "mono/mac-app-build-branch"] {
        let captured = json!({"job_key":key, "target_url":"https://buildkite.com/acme/mono/builds/1"});
        assert_eq!(
            passing_job_urls(&captured, key, &statuses, &[]).unwrap(),
            vec!["https://buildkite.com/acme/mono/builds/2"]
        );
    }
}

/// A capture whose Buildkite identity lookup failed stores `job_key: null`.
/// Head CI proof re-resolves the key from the captured build, and otherwise
/// from the captured status context, instead of refusing a green head.
#[tokio::test]
async fn capture_without_job_key_resolves_identity_for_head_ci_proof() {
    let unkeyed = |name: &str| {
        json!([{"name":name, "target_url":"https://buildkite.com/acme/mono/builds/1#failed",
            "job_key":null, "provider":"buildkite", "provider_job_id":"failed"}])
    };
    for (name, step_lookup) in [
        // Lookup still unavailable: the status context names the step.
        ("buildkite/mono/bazel-build-test", None),
        // Lookup recovered: the provider's step key wins over the label.
        (":bazel: Build and test", Some("bazel-build-test")),
    ] {
        let (_dir, db) = crate::test_support::open_db();
        let (execution, revision, mut payload) = fixture_with(&db, unkeyed(name));
        payload.queue_ci_evidence.as_mut().unwrap().runs.clear();
        let json = serde_json::to_string(&payload).unwrap();
        let github = Github {
            step_lookup: step_lookup.map(str::to_owned),
            ..Default::default()
        };
        let proof = db
            .prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            submit(&db, &execution, &revision, &json, Some(&proof), "verified"),
            ProposalState::Applied,
            "{name}"
        );
        assert!(db.has_verified_queue_delivery(&execution, &"b".repeat(40)).unwrap());
    }
    // Without a resolvable identity there is still no proof, and a context from
    // another pipeline cannot stand in for the captured job.
    for name in [":bazel: Build and test", "buildkite/other/bazel-build-test"] {
        let (_dir, db) = crate::test_support::open_db();
        let (execution, _, payload) = fixture_with(&db, unkeyed(name));
        let json = serde_json::to_string(&payload).unwrap();
        let github = Github::default();
        let error = match db
            .prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
            .await
        {
            Err(error) => format!("{error:#}"),
            Ok(_) => panic!("{name} must not mint proof"),
        };
        assert!(error.contains("stable Buildkite job key"), "{error}");
    }
}

#[tokio::test]
async fn failed_ci_probe_preserves_local_diagnostic_and_records_rejection() {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, revision, payload) = fixture(&db);
    let encoded = serde_json::to_string(&payload).unwrap();
    let github = Github {
        unavailable: true,
        ..Default::default()
    };
    let error = match db
        .prepare_queue_ci_success(&execution, &encoded, &github, &github, ADVANCED_MAIN_OK)
        .await
    {
        Err(error) => format!("{error:#}"),
        Ok(_) => panic!("provider outage must fail the CI probe"),
    };
    let outcome = db
        .submit_worker_proposal_with_verified_ci(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &revision,
                kind: ProposalKind::RunDone,
                payload_json: &encoded,
                idempotency_key: "probe-failed",
            },
            None,
            &|_| false,
            ProposalApplyFlags::default(),
            Err(error.as_str()),
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Rejected);
    assert!(
        db.find_worker_proposal_by_idempotency_key(&execution, "probe-failed")
            .unwrap()
            .is_none(),
        "failed CI probe rejection must retire its idempotency key so retries re-probe CI"
    );
    let stored = db
        .find_worker_proposal_by_idempotency_key(&execution, &outcome.proposal.idempotency_key)
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.idempotency_key,
        format!("probe-failed#refused-{}", outcome.proposal.id)
    );
    let reason = stored.decision_reason.unwrap();
    assert!(reason.contains("Missing or mismatched declared command"), "{reason}");
    assert!(
        reason.contains("Queue CI could not be verified") && reason.contains("provider unavailable"),
        "{reason}"
    );
}

#[tokio::test]
async fn retry_with_same_key_after_failed_ci_probe_applies_once_ci_passes() {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, revision, payload) = fixture(&db);
    let encoded = serde_json::to_string(&payload).unwrap();
    let mut pending = Github::default();
    pending.statuses[0]["state"] = "pending".into();
    let probe_err = match db
        .prepare_queue_ci_success(&execution, &encoded, &pending, &pending, ADVANCED_MAIN_OK)
        .await
    {
        Err(error) => format!("{error:#}"),
        Ok(_) => panic!("pending CI must fail the CI probe"),
    };
    let first = db
        .submit_worker_proposal_with_verified_ci(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &revision,
                kind: ProposalKind::RunDone,
                payload_json: &encoded,
                idempotency_key: "same-key",
            },
            None,
            &|_| false,
            ProposalApplyFlags::default(),
            Err(probe_err.as_str()),
        )
        .unwrap()
        .unwrap();
    assert_eq!(first.proposal.state, ProposalState::Rejected);
    assert!(!first.already_submitted);
    assert!(
        db.find_worker_proposal_by_idempotency_key(&execution, "same-key")
            .unwrap()
            .is_none()
    );

    let proof = db
        .prepare_queue_ci_success(
            &execution,
            &encoded,
            &Github::default(),
            &Github::default(),
            ADVANCED_MAIN_OK,
        )
        .await
        .unwrap()
        .unwrap();
    let retry = db
        .submit_worker_proposal_with_verified_ci(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &revision,
                kind: ProposalKind::RunDone,
                payload_json: &encoded,
                idempotency_key: "same-key",
            },
            None,
            &|_| false,
            ProposalApplyFlags::default(),
            Ok(Some(&proof)),
        )
        .unwrap()
        .unwrap();
    assert_eq!(retry.proposal.state, ProposalState::Applied);
    assert!(!retry.already_submitted);
    assert_eq!(retry.proposal.idempotency_key, "same-key");
    assert!(db.has_verified_queue_delivery(&execution, &"b".repeat(40)).unwrap());

    let replay = db
        .submit_worker_proposal_with_verified_ci(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &revision,
                kind: ProposalKind::RunDone,
                payload_json: &encoded,
                idempotency_key: "same-key",
            },
            None,
            &|_| false,
            ProposalApplyFlags::default(),
            Ok(None),
        )
        .unwrap()
        .unwrap();
    assert_eq!(replay.proposal.state, ProposalState::Applied);
    assert!(replay.already_submitted);
    assert_eq!(replay.proposal.id, retry.proposal.id);

    let audit = db
        .list_worker_proposals_for_work_item(&revision, Some(ProposalKind::RunDone), None)
        .unwrap();
    assert_eq!(audit.len(), 2);
}

/// Run verification for the fixture with its head built on `main_sha`.
async fn verify_head(github: &Github, accept_advanced_main: bool, main_sha: &str) -> Result<(), String> {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, _, mut payload) = fixture(&db);
    payload.queue_ci_evidence.as_mut().unwrap().main_sha = main_sha.to_owned();
    let json = serde_json::to_string(&payload).unwrap();
    match db
        .prepare_queue_ci_success(&execution, &json, github, github, accept_advanced_main)
        .await
    {
        Ok(proof) => {
            assert!(proof.is_some(), "the local runs alone do not cover the sweep");
            Ok(())
        }
        Err(error) => Err(format!("{error:#}")),
    }
}

#[tokio::test]
async fn passed_head_is_accepted_and_requeued_after_main_advances() {
    let (_dir, db) = crate::test_support::open_db();
    let (execution, revision, payload) = fixture(&db);
    let pr_url = "https://github.com/acme/mono/pull/1";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1",
            [revision.as_str(), pr_url, &sha("e")],
        )
        .unwrap();
    db.record_waiting_merge_intent(&revision, pr_url, &sha("e")).unwrap();
    let json = serde_json::to_string(&payload).unwrap();
    let github = Github::with_advanced_main();

    let proof = db
        .prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        submit(&db, &execution, &revision, &json, Some(&proof), "verified"),
        ProposalState::Applied
    );
    assert!(db.has_verified_queue_delivery(&execution, &sha("b")).unwrap());
    assert!(db.is_accepted_queue_repair_head(&revision, pr_url, &sha("b")).unwrap());

    let error = verify_head(&github, CURRENT_MAIN_ONLY, &sha("a")).await.unwrap_err();
    assert!(error.contains("not current origin/main"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn an_advanced_main_still_requires_a_mergeable_pr() {
    let with_mergeable = |reads: &[Option<bool>]| Github {
        mergeable: Mutex::new(reads.iter().copied().collect()),
        ..Github::with_advanced_main()
    };

    for reads in [&[Some(false)][..], &[Some(true), Some(false)]] {
        let error = verify_head(&with_mergeable(reads), ADVANCED_MAIN_OK, &sha("a"))
            .await
            .unwrap_err();
        assert!(error.contains("conflicting"), "{error}");
    }
    let error = verify_head(&with_mergeable(&[None]), ADVANCED_MAIN_OK, &sha("a"))
        .await
        .unwrap_err();
    assert!(error.contains("not finished computing"), "{error}");
    verify_head(&with_mergeable(&[None, None, Some(true)]), ADVANCED_MAIN_OK, &sha("a"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_head_without_the_failed_builds_base_is_refused() {
    // `main` is 7 → d → a, and the head was built on 7, before the queue base.
    let mut github = Github::default();
    github.parents.insert(sha("d"), sha("7"));
    github.parents.insert(sha("b"), sha("7"));

    let error = verify_head(&github, ADVANCED_MAIN_OK, &sha("7")).await.unwrap_err();
    assert!(
        error.contains("does not include the failed queue build's base"),
        "{error}"
    );
    let error = verify_head(&github, ADVANCED_MAIN_OK, &sha("b")).await.unwrap_err();
    assert!(error.contains("not a commit on origin/main"), "{error}");
}

/// A queue build stacked on an unlanded entry starts from a commit `main` never
/// gets, and a Trunk eviction records no base at all. Both are resolved to the
/// part of the build's history that is on `main`.
#[tokio::test]
async fn unlanded_or_unrecorded_queue_bases_resolve_to_main_history() {
    for sql in [
        "UPDATE ci_remediations SET queue_base_sha = ?1",
        "UPDATE ci_remediations SET queue_base_sha = NULL, before_commit_sha = NULL WHERE ?1 IS NOT NULL",
    ] {
        let mut missing_base = Github::with_advanced_main();
        missing_base.parents.insert(sha("d"), sha("7"));
        missing_base.parents.insert(sha("b"), sha("7"));
        for (github, main_sha, accepted) in [
            (Github::with_advanced_main(), sha("a"), true),
            (missing_base, sha("7"), false),
        ] {
            let (_dir, db) = crate::test_support::open_db();
            let (execution, _, mut payload) = fixture(&db);
            db.connect().unwrap().execute(sql, [sha("c")]).unwrap();
            payload.queue_ci_evidence.as_mut().unwrap().main_sha = main_sha;
            let json = serde_json::to_string(&payload).unwrap();
            let result = db
                .prepare_queue_ci_success(&execution, &json, &github, &github, ADVANCED_MAIN_OK)
                .await;
            assert_eq!(result.is_ok(), accepted, "{sql}");
        }
    }
}
