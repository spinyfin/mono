use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_engine_merge_intent_review::broken_main::{CandidateMainWait, MainTargetFailure, MainTestEvidenceProbe};
use boss_engine_merge_intent_review::{Decision, RepairReview, RepairReviewContext};
use boss_protocol::{
    BLOCKED_REASON_WAITING_MAIN_CI, CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput,
    CreateRevisionInput, ExecutionKind, ExecutionStatus, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_CONTINUED_BROKEN_MAIN_TEST_PREFIX, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_REPAIR_MISSING_MAIN_SNAPSHOT,
    MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE, MERGE_INTENT_REASON_REPAIR_REVERSED_OWNER_DECISION,
    MERGE_INTENT_REVIEWING_BROKEN_MAIN_TEST_PREFIX, MainRedClaim, MergeRequestEndReason, MergeRequestEnded,
    ProposalKind, ReviewBatchMemberRole, ReviewBatchPhase, TaskStatus, WorkItemPatch,
};
use boss_work_db::{
    CiRemediationInsertInput, FakePrStateChecker, PrOpenState, PrPollStateInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, ReviewVerdictObservation, SubmitWorkerProposalInput, WorkDb,
    WorkDbTestCreators,
};

use super::broken_main::try_start_broken_main_exception_with_probe;
use super::*;
use crate::merge_flow_test_stubs::StubDeltaReviewDispatcher;

const PR: &str = "https://github.com/spinyfin/mono/pull/5738";
const OTHER_PR: &str = "https://github.com/spinyfin/mono/pull/5869";
const APPROVED: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const FIXED: &str = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
const SECOND_FIXED: &str = "cccc3333cccc3333cccc3333cccc3333cccc3333";
const OTHER_HEAD: &str = "dddd4444dddd4444dddd4444dddd4444dddd4444";
const MAIN_SHA: &str = "eeee5555eeee5555eeee5555eeee5555eeee5555";
const BROKEN_TEST: &str = "//tools/boss/engine/driver-quota:driver-quota_test";
const TEST_FILE: &str = "tools/boss/engine/driver-quota/src/lib.rs";
const UNRELATED_FILE: &str = "tools/boss/engine/unrelated/src/lib.rs";

struct StubMainProbe {
    evidence: Vec<MainTargetFailure>,
    lineage: Option<bool>,
}

impl StubMainProbe {
    fn empty() -> Self {
        Self {
            evidence: Vec::new(),
            lineage: Some(false),
        }
    }

    fn with_test(target: &str, url: &str) -> Self {
        Self {
            evidence: vec![
                MainTargetFailure::builder()
                    .target(target)
                    .check_name("bazel-build-test")
                    .url(url)
                    .commit_sha(MAIN_SHA)
                    .summary(format!(
                        "`{target}` failed in main build `eeee555` for check `bazel-build-test` ({url})"
                    ))
                    .failed_at_epoch(boss_engine_utils::epoch_time::now_epoch_secs() - 60)
                    .build(),
            ],
            lineage: Some(false),
        }
    }
}

#[async_trait]
impl MainTestEvidenceProbe for StubMainProbe {
    async fn failing_targets_for_main_wait(
        &self,
        _wait: &CandidateMainWait,
        candidate_targets: &[String],
    ) -> Vec<MainTargetFailure> {
        self.evidence
            .iter()
            .filter(|e| candidate_targets.contains(&e.target))
            .cloned()
            .collect()
    }

    async fn commits_share_pr_lineage(&self, _repo_slug: &str, _self_head: &str, _other_head: &str) -> Option<bool> {
        self.lineage
    }
    async fn patches_are_independent(
        &self,
        _pr: &str,
        _other: &boss_engine_merge_intent_review::broken_main::CandidateRemediation,
        _heads: &[&str],
    ) -> Option<bool> {
        Some(true)
    }
}

struct AcceptingMergeExecutor {
    merges: Mutex<Vec<String>>,
}

impl AcceptingMergeExecutor {
    fn new() -> Self {
        Self {
            merges: Mutex::new(Vec::new()),
        }
    }

    fn merges(&self) -> Vec<String> {
        self.merges.lock().unwrap().clone()
    }
}

#[async_trait]
impl DirectMergeExecutor for AcceptingMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        self.execute_matching_head(pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        _pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        let head = expected_head_sha.unwrap_or(APPROVED).to_owned();
        self.merges.lock().unwrap().push(head.clone());
        Ok(crate::merge_when_ready::DirectMergeSuccess { head_sha: head })
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn auto_merge_enabled(&self, _pr_url: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}

struct StaticReview(Decision);

#[async_trait]
impl RepairReview for StaticReview {
    async fn assess_for_ready(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
        _context: &RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(self.0.clone())
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Scene {
    db: WorkDb,
    product_id: String,
    candidate: PendingMergeCheck,
    intent: MergeIntent,
    executor: Arc<AcceptingMergeExecutor>,
    dispatcher: Arc<StubDeltaReviewDispatcher>,
}

impl Scene {
    fn new(approved: &str, head: &str) -> Self {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = db
            .create_product(boss_protocol::CreateProductInput {
                name: "Mono".into(),
                repo_remote_url: Some("https://github.com/spinyfin/mono.git".into()),
                ..Default::default()
            })
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET merge_mechanism = 'direct' WHERE id = ?1",
                [&product.id],
            )
            .unwrap();
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("PR 5738")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some(TaskStatus::InReview.as_str().to_owned()),
                pr_url: Some(PR.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        db.update_task_pr_poll_state(
            &task.id,
            PrPollStateInput {
                caller: "merge_intent_broken_main_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(head),
                ..Default::default()
            },
        )
        .unwrap();
        let intent = db.record_merge_intent(&task.id, PR, Some(approved)).unwrap();
        let candidate = PendingMergeCheck {
            work_item_id: task.id.clone(),
            product_id: product.id.clone(),
            pr_url: PR.to_owned(),
        };
        Self {
            db,
            product_id: product.id,
            candidate,
            intent,
            executor: Arc::new(AcceptingMergeExecutor::new()),
            dispatcher: Arc::new(StubDeltaReviewDispatcher::new("base111")),
        }
    }

    fn seed_ci_remediation(
        &self,
        (work_item_id, pr_url, pr_number): (&str, &str, i64),
        (before, after): (&str, Option<&str>),
        target: Option<&str>,
        check_name: &str,
    ) -> String {
        let attempt = self
            .db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: self.product_id.clone(),
                work_item_id: work_item_id.to_owned(),
                pr_url: pr_url.to_owned(),
                pr_number,
                head_branch: format!("boss/pr-{pr_number}"),
                head_sha_at_trigger: before.to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: serde_json::json!([{"name": check_name, "conclusion": "FAILURE"}]).to_string(),
                failure_kind: "pr_branch_ci".to_owned(),
                before_commit_sha: Some(before.to_owned()),
            })
            .unwrap()
            .unwrap();
        let targets_json = match target {
            Some(label) => serde_json::json!([{"label": label, "status": "FAIL"}]),
            None => serde_json::json!([]),
        };
        let detail = serde_json::json!({
            "ok": true,
            "jobs": [{
                "name": check_name,
                "conclusion": "FAILURE",
                "url": format!("https://buildkite.com/spinyfin/mono/builds/{}#job-1", 1000 + pr_number),
                "provider": "buildkite",
                "targets": targets_json,
                "context": {"build_number": (1000 + pr_number).to_string()}
            }]
        })
        .to_string();
        self.db.set_ci_remediation_failure_detail(&attempt.id, &detail).unwrap();
        if let Some(after_sha) = after {
            let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
            let conn = self.db.connect().unwrap();
            conn.execute(
                "UPDATE ci_remediations SET status = 'succeeded', head_sha_after = ?2, finished_at = ?3 WHERE id = ?1",
                rusqlite::params![attempt.id, after_sha, now],
            )
            .unwrap();
        }
        attempt.id
    }

    fn seed_other_pr_failure(&self, target: Option<&str>, check_name: &str) {
        let other = self
            .db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&self.product_id)
                    .name("PR 5869")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        self.db
            .update_work_item(
                &other.id,
                WorkItemPatch {
                    status: Some(TaskStatus::InReview.as_str().to_owned()),
                    pr_url: Some(OTHER_PR.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        self.seed_ci_remediation((&other.id, OTHER_PR, 5869), (OTHER_HEAD, None), target, check_name);
    }

    fn seed_main_red_wait(&self, check_name: &str) {
        let other = self
            .db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&self.product_id)
                    .name("Main red waiter")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        self.db
            .update_work_item(
                &other.id,
                WorkItemPatch {
                    status: Some(TaskStatus::InReview.as_str().to_owned()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/5800".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let attempt = self
            .db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: self.product_id.clone(),
                work_item_id: other.id.clone(),
                pr_url: "https://github.com/spinyfin/mono/pull/5800".to_owned(),
                pr_number: 5800,
                head_branch: "boss/pr-5800".to_owned(),
                head_sha_at_trigger: "ffff6666ffff6666ffff6666ffff6666ffff6666".to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: serde_json::json!([{"name": check_name, "conclusion": "FAILURE"}]).to_string(),
                failure_kind: "pr_branch_ci".to_owned(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let rev = self
            .db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&other.id)
                    .description("Wait on main")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                &checker,
            )
            .unwrap();
        self.db
            .set_ci_remediation_revision_task_id(&attempt.id, &rev.id)
            .unwrap();
        let exec = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .pr_url("https://github.com/spinyfin/mono/pull/5800")
                    .build(),
            )
            .unwrap();
        self.db
            .record_main_red_wait(
                &exec.id,
                &MainRedClaim {
                    main_commit: MAIN_SHA.to_owned(),
                    check_name: check_name.to_owned(),
                },
                "spinyfin/mono",
                MAIN_SHA,
                Some("https://buildkite.com/spinyfin/mono/builds/36089#main-job"),
                "Broken on main",
            )
            .unwrap();
        // Verify row exists in waiting_main_ci state.
        let wait = self.db.active_main_red_for_check("spinyfin/mono", check_name).unwrap();
        assert!(wait.is_some());
        let rev_row = match self.db.get_work_item(&rev.id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected revision task, got {other:?}"),
        };
        assert_eq!(rev_row.blocked_reason.as_deref(), Some(BLOCKED_REASON_WAITING_MAIN_CI));
    }

    fn outside_scope_note(approved: &str, repaired: &str, files: &[&str]) -> MergeRequestEnded {
        MergeRequestEnded::builder()
            .reason(MergeRequestEndReason::OutsideScope)
            .files(files.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>())
            .approved_head(approved)
            .repaired_head(repaired)
            .detail("The automatic fix made changes outside the approved PR's scope.")
            .build()
    }

    fn commit_review_verdict(&self, head: &str, clean: bool, broken_main_approved: Option<bool>, summary: &str) {
        let batch = self
            .db
            .review_batch_for_target(&self.candidate.work_item_id, ReviewBatchPhase::PreMerge, head)
            .unwrap()
            .expect("delta batch dispatched");
        let exec = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&self.candidate.work_item_id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();

        let findings = if clean {
            serde_json::json!([])
        } else {
            serde_json::json!([{
                "id": "C1",
                "severity": "high",
                "category": "tests",
                "confidence": "high",
                "file": TEST_FILE,
                "title": "Out-of-scope edit violates exception",
                "detail": summary,
                "sources": ["claude"]
            }])
        };
        let mut verdict = serde_json::json!({
            "batch_id": batch.id,
            "pr_url": PR,
            "target_sha": head,
            "phase": "pre_merge",
            "summary": summary,
            "revision_warranted": !clean,
            "findings": findings,
            "contradictions": []
        });
        if let Some(flag) = broken_main_approved {
            verdict["broken_main_test_fix_approved"] = serde_json::json!(flag);
        }
        let payload = serde_json::json!({
            "batch_id": batch.id,
            "verdict": verdict,
        });
        let payload_str = payload.to_string();
        let idem_key = format!("verdict-{head}-{}", batch.id);
        let proposal_id = self
            .db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &self.candidate.work_item_id,
                kind: ProposalKind::ReviewVerdict,
                idempotency_key: &idem_key,
                payload_json: &payload_str,
            })
            .unwrap()
            .unwrap()
            .proposal
            .id;
        let conn = self.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'completed', final_verdict_proposal_id = ?2 WHERE id = ?1",
            rusqlite::params![batch.id, proposal_id],
        )
        .unwrap();
        let gate_outcome = if clean {
            REVIEW_GATE_OUTCOME_COMPLETED_CLEAN
        } else {
            REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS
        };
        conn.execute(
            "INSERT INTO pr_review_verdicts
                (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, batch_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, unixepoch())",
            rusqlite::params![
                format!("prv_{}", &head[..6]),
                exec.id,
                self.candidate.work_item_id,
                head,
                if clean { 0 } else { 1 },
                i64::from(!clean),
                gate_outcome,
                batch.id,
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
              WHERE id = ?1 OR id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?2 AND execution_id IS NOT NULL)",
            rusqlite::params![exec.id, batch.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET status = 'reported' WHERE batch_id = ?1",
            rusqlite::params![batch.id],
        )
        .unwrap();
        let _ = ReviewBatchMemberRole::Supervisor;
    }

    fn card(&self) -> Task {
        match self.db.get_work_item(&self.candidate.work_item_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("expected card, got {other:?}"),
        }
    }

    fn active_intent(&self) -> Option<MergeIntent> {
        self.db.active_merge_intent(&self.candidate.work_item_id, PR).unwrap()
    }

    fn latest_history_events(&self) -> Vec<(String, String)> {
        let conn = self.db.connect().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT json_extract(new_value, '$.event'), COALESCE(detail, '')
                   FROM task_status_audit
                  WHERE work_item_id = ?1 AND property = 'merge_intent'
                  ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map([&self.candidate.work_item_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

#[tokio::test]
async fn broken_main_test_fix_continues_and_merges_on_same_request() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    let started = try_start_broken_main_exception_with_probe(
        &f.db,
        &f.intent,
        FIXED,
        Some(f.dispatcher.as_ref()),
        &mut note,
        &StubMainProbe::empty(),
    )
    .await
    .unwrap();
    assert!(started.is_some());

    let held = f.active_intent().expect("request must stay active");
    assert_eq!(held.id, f.intent.id);
    assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
    let detail = held.detail.as_deref().unwrap_or("");
    assert!(detail.starts_with(MERGE_INTENT_REVIEWING_BROKEN_MAIN_TEST_PREFIX));
    assert!(detail.contains(BROKEN_TEST));
    assert!(detail.contains(TEST_FILE));

    // Confirm the exception context is stored for the delta reviewer prompt.
    let exc =
        f.db.active_broken_main_test_exception_for_item(&f.candidate.work_item_id, FIXED)
            .unwrap()
            .expect("stored exception");
    assert_eq!(exc.tests, vec![BROKEN_TEST.to_owned()]);
    assert_eq!(exc.out_of_scope_files, vec![TEST_FILE.to_owned()]);
    assert!(!exc.evidence.is_empty());

    // Reviewers explicitly approve the broken-main test fix exception with zero findings.
    f.commit_review_verdict(
        FIXED,
        true,
        Some(true),
        "Confirmed only broken-main test fixed cleanly.",
    );

    let review = StaticReview(Decision::Equivalent("ok".into()));
    let settled = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(settled, Some(Settled::Remerged { ref head, .. }) if head == FIXED),
        "{settled:?}"
    );
    assert_eq!(f.executor.merges(), vec![FIXED.to_owned()]);

    let continued = f.active_intent().expect("same request continues and merges");
    assert_eq!(continued.id, f.intent.id);
    assert_eq!(continued.status, MERGE_INTENT_ACTIVE);
    assert_eq!(continued.approved_head_sha.as_deref(), Some(FIXED));
    let continued_detail = continued.detail.as_deref().unwrap_or("");
    assert!(continued_detail.starts_with(MERGE_INTENT_CONTINUED_BROKEN_MAIN_TEST_PREFIX));
    assert!(continued_detail.contains(BROKEN_TEST));
    assert!(continued_detail.contains(TEST_FILE));

    // History records the exception continuation naming the test and file.
    let history = f.latest_history_events();
    assert!(
        history.iter().any(|(event, d)| event == "broken_main_test_continued"
            && d.contains(BROKEN_TEST)
            && d.contains(TEST_FILE)),
        "expected broken_main_test_continued audit row, got {history:?}"
    );
}

#[tokio::test]
async fn main_build_probe_evidence_qualifies_without_other_pr() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_main_red_wait("bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    let started = try_start_broken_main_exception_with_probe(
        &f.db,
        &f.intent,
        FIXED,
        Some(f.dispatcher.as_ref()),
        &mut note,
        &StubMainProbe::with_test(BROKEN_TEST, "https://buildkite.com/spinyfin/mono/builds/36089#main-job"),
    )
    .await
    .unwrap();
    assert!(started.is_some());
    assert!(f.active_intent().is_some());
}

#[tokio::test]
async fn no_evidence_from_main_ends_request_with_condition_1() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    let started = try_start_broken_main_exception_with_probe(
        &f.db,
        &f.intent,
        FIXED,
        Some(f.dispatcher.as_ref()),
        &mut note,
        &StubMainProbe::empty(),
    )
    .await
    .unwrap();
    assert!(started.is_none());
    assert!(note.detail.contains("Condition 1 not met"));
    assert!(note.detail.contains(BROKEN_TEST));
    assert!(f.db.end_merge_request_after_repair(&f.intent.id, &note).unwrap());
    let ended = f.card().merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
}

#[tokio::test]
async fn check_level_only_main_evidence_ends_request() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    // Main is red for the whole check, but the probe found no matching test target.
    f.seed_main_red_wait("bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    let started = try_start_broken_main_exception_with_probe(
        &f.db,
        &f.intent,
        FIXED,
        Some(f.dispatcher.as_ref()),
        &mut note,
        &StubMainProbe::empty(),
    )
    .await
    .unwrap();
    assert!(started.is_none());
    assert!(note.detail.contains("check-level"));
    assert!(note.detail.contains("bazel-build-test"));
}

#[tokio::test]
async fn qualifying_fix_plus_unrelated_file_ends_request_on_delta_review() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE, UNRELATED_FILE]);

    assert!(
        try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut note,
            &StubMainProbe::empty()
        )
        .await
        .unwrap()
        .is_some()
    );
    f.commit_review_verdict(
        FIXED,
        false,
        Some(false),
        "Unrelated file tools/boss/engine/unrelated/src/lib.rs does not serve the broken-main test fix.",
    );

    let review = StaticReview(Decision::Equivalent("ok".into()));
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    let card = f.card();
    let ended = card.merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
    let ended_note = card
        .merge_popover_status
        .and_then(|s| s.ended_request)
        .expect("ended request explanation on card");
    assert!(
        ended_note.detail.contains("Condition 3"),
        "expected Condition 3 explanation, got {:?}",
        ended_note.detail
    );
}

#[tokio::test]
async fn skipped_or_loosened_test_ends_request() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    assert!(
        try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut note,
            &StubMainProbe::empty()
        )
        .await
        .unwrap()
        .is_some()
    );
    // Even if reviewer reported zero findings, omitting/setting false fails closed!
    f.commit_review_verdict(FIXED, true, Some(false), "Test was marked #[ignore] instead of fixed.");

    let review = StaticReview(Decision::Equivalent("ok".into()));
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    let ended = f.card().merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
}

#[tokio::test]
async fn missing_confirmation_ends_request() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    assert!(
        try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut note,
            &StubMainProbe::empty()
        )
        .await
        .unwrap()
        .is_some()
    );
    // Missing explicit confirmation (`None`) fails closed.
    f.commit_review_verdict(FIXED, true, None, "Clean diff, forgot confirmation flag.");

    let review = StaticReview(Decision::Equivalent("ok".into()));
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    let ended = f.card().merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
}

#[tokio::test]
async fn second_repair_after_exception_is_judged_afresh() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut first_note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);

    assert!(
        try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut first_note,
            &StubMainProbe::empty()
        )
        .await
        .unwrap()
        .is_some()
    );
    f.commit_review_verdict(FIXED, true, Some(true), "First repair approved.");
    let review = StaticReview(Decision::Equivalent("ok".into()));
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    let after_first = f.active_intent().unwrap();
    assert_eq!(after_first.approved_head_sha.as_deref(), Some(FIXED));

    // Second repair pushes SECOND_FIXED with an unrelated out-of-scope file and NO new CI failure evidence.
    let mut second_note = Scene::outside_scope_note(FIXED, SECOND_FIXED, &[UNRELATED_FILE]);
    let second_started = try_start_broken_main_exception_with_probe(
        &f.db,
        &after_first,
        SECOND_FIXED,
        Some(f.dispatcher.as_ref()),
        &mut second_note,
        &StubMainProbe::empty(),
    )
    .await
    .unwrap();
    assert!(second_started.is_none());
    assert!(second_note.detail.contains("Condition 2 not met"));
}

#[tokio::test]
async fn reversed_owner_decision_and_missing_main_snapshot_never_enter_exception() {
    for reason in [
        MergeRequestEndReason::ReversedOwnerDecision,
        MergeRequestEndReason::MissingMainSnapshot,
    ] {
        let f = Scene::new(APPROVED, FIXED);
        f.seed_ci_remediation(
            (&f.candidate.work_item_id, PR, 5738),
            (APPROVED, Some(FIXED)),
            Some(BROKEN_TEST),
            "bazel-build-test",
        );
        f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
        let mut note = MergeRequestEnded::builder()
            .reason(reason.clone())
            .files(vec![TEST_FILE.to_owned()])
            .approved_head(APPROVED)
            .repaired_head(FIXED)
            .detail("unchanged")
            .build();
        let started = try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut note,
            &StubMainProbe::empty(),
        )
        .await
        .unwrap();
        assert!(started.is_none());
        assert_eq!(note.reason, reason);
        let expected_code = match reason {
            MergeRequestEndReason::ReversedOwnerDecision => MERGE_INTENT_REASON_REPAIR_REVERSED_OWNER_DECISION,
            MergeRequestEndReason::MissingMainSnapshot => MERGE_INTENT_REASON_REPAIR_MISSING_MAIN_SNAPSHOT,
            MergeRequestEndReason::OutsideScope => unreachable!(),
        };
        assert_eq!(note.reason.code(), expected_code);
    }
}

#[tokio::test]
async fn product_behaviour_change_ends_request() {
    let product_file = "tools/boss/engine/core/src/product_behaviour.rs";
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE, product_file]);

    assert!(
        try_start_broken_main_exception_with_probe(
            &f.db,
            &f.intent,
            FIXED,
            Some(f.dispatcher.as_ref()),
            &mut note,
            &StubMainProbe::empty()
        )
        .await
        .unwrap()
        .is_some()
    );
    // Out-of-scope product source change is explicitly rejected via verdict path.
    f.commit_review_verdict(
        FIXED,
        false,
        Some(false),
        "Out-of-scope file tools/boss/engine/core/src/product_behaviour.rs changes product behaviour.",
    );

    let review = StaticReview(Decision::Equivalent("ok".into()));
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    let card = f.card();
    let ended = card.merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
    assert!(f.executor.merges().is_empty(), "must not merge");
    assert_ne!(ended.approved_head_sha.as_deref(), Some(FIXED), "must not approve head");
    let detail = card
        .merge_popover_status
        .and_then(|s| s.ended_request)
        .expect("ended request")
        .detail;
    assert!(detail.contains("Condition 3"), "expected Condition 3, got {detail}");
}

#[tokio::test]
async fn pre_exception_clean_batch_with_live_execution_is_not_adopted_or_rejected() {
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");

    // Seed a clean batch on FIXED created strictly before the exception row,
    // with a still-running member execution so ExistingBatch is returned.
    let pre_ts = boss_engine_utils::epoch_time::now_epoch_secs() - 600;
    let pre_batch = f
        .dispatcher
        .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, FIXED)
        .await
        .unwrap();
    let batch_id = match pre_batch {
        boss_work_db::ReviewBatchDispatch::Created { batch, .. } => batch.id,
        other => panic!("expected created batch, got {other:?}"),
    };
    f.commit_review_verdict(FIXED, true, None, "Ordinary repair review before exception existed.");
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![batch_id, pre_ts.to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'running'
              WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1 AND execution_id IS NOT NULL)",
            [&batch_id],
        )
        .unwrap();
    }

    let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
    let started = try_start_broken_main_exception_with_probe(
        &f.db,
        &f.intent,
        FIXED,
        Some(f.dispatcher.as_ref()),
        &mut note,
        &StubMainProbe::empty(),
    )
    .await
    .unwrap();
    assert!(started.is_some());

    // The exception MUST remain awaiting_review (not rejected by the pre-exception batch).
    let exc =
        f.db.awaiting_broken_main_test_exception(&f.intent.id, FIXED)
            .unwrap()
            .expect("exception must remain awaiting_review");
    assert_eq!(exc.status, "awaiting_review");
    assert!(
        !f.db
            .approve_merge_intent_after_delta_review(&f.intent.id, FIXED)
            .unwrap()
    );
    let still_waiting =
        f.db.awaiting_broken_main_test_exception(&f.intent.id, FIXED)
            .unwrap()
            .expect("pre-exception batch must not reject exception");
    assert_eq!(still_waiting.status, "awaiting_review");
}

#[tokio::test]
async fn kill_switch_off_before_and_during_exception_restores_outside_scope_ending() {
    // 1. Off before admission: ends immediately as repair_outside_scope with original detail.
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
    let original_detail = note.detail.clone();
    let review = StaticReview(Decision::NeedsOwnerJudgement(
        boss_engine_merge_intent_review::OwnerJudgementEscalation {
            broken_main_exception_eligible: true,
            reason: note.detail.clone(),
            detail: note.detail.clone(),
            review: None,
            ending: Some(Box::new(note)),
        },
    ));
    let _ = settle_with_remediation_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        RemediationSettleOptions {
            settle: SettleOptions::default(),
            remediation_diff_review: true,
            broken_main_test_exception: false,
            broken_main_probe: None,
        },
        false,
    )
    .await
    .unwrap();
    let ended = f.card().merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
    assert!(f.db.broken_main_test_exception(&f.intent.id, FIXED).unwrap().is_none());
    let ended_detail = f
        .card()
        .merge_popover_status
        .and_then(|s| s.ended_request)
        .expect("ended request")
        .detail;
    assert_eq!(ended_detail, original_detail);

    // 2. Turned off while an exception is already awaiting review.
    let f2 = Scene::new(APPROVED, FIXED);
    f2.seed_ci_remediation(
        (&f2.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f2.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note2 = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
    assert!(
        try_start_broken_main_exception_with_probe(
            &f2.db,
            &f2.intent,
            FIXED,
            Some(f2.dispatcher.as_ref()),
            &mut note2,
            &StubMainProbe::empty(),
        )
        .await
        .unwrap()
        .is_some()
    );
    let _ = settle_with_remediation_options(
        &f2.db,
        &f2.candidate,
        f2.executor.as_ref(),
        &StaticReview(Decision::Equivalent("ok".into())),
        Some(f2.dispatcher.as_ref()),
        RemediationSettleOptions {
            settle: SettleOptions::default(),
            remediation_diff_review: true,
            broken_main_test_exception: false,
            broken_main_probe: None,
        },
        false,
    )
    .await
    .unwrap();
    let ended2 = f2.card().merge_intent.unwrap();
    assert_eq!(ended2.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended2.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
    assert_eq!(
        f2.db
            .broken_main_test_exception(&f2.intent.id, FIXED)
            .unwrap()
            .unwrap()
            .status,
        "rejected"
    );
}

#[tokio::test]
async fn dispatch_error_and_already_reviewed_exhaustion_end_exception_naming_condition_3() {
    struct FailingDispatcher {
        already_reviewed: bool,
    }

    #[async_trait]
    impl DeltaReviewDispatcher for FailingDispatcher {
        async fn dispatch_delta_review(
            &self,
            _db: &WorkDb,
            _work_item_id: &str,
            _pr_url: &str,
            _expected_head: &str,
        ) -> anyhow::Result<boss_work_db::ReviewBatchDispatch> {
            if self.already_reviewed {
                Ok(boss_work_db::ReviewBatchDispatch::AlreadyReviewed)
            } else {
                anyhow::bail!("simulated dispatch outage")
            }
        }
    }

    for already_reviewed in [false, true] {
        let f = Scene::new(APPROVED, FIXED);
        f.seed_ci_remediation(
            (&f.candidate.work_item_id, PR, 5738),
            (APPROVED, Some(FIXED)),
            Some(BROKEN_TEST),
            "bazel-build-test",
        );
        f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
        let dispatcher = FailingDispatcher { already_reviewed };
        let mut note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
        assert!(
            try_start_broken_main_exception_with_probe(
                &f.db,
                &f.intent,
                FIXED,
                Some(&dispatcher),
                &mut note,
                &StubMainProbe::empty(),
            )
            .await
            .unwrap()
            .is_some()
        );
        for _ in 0..MAX_DELTA_REVIEW_DISPATCH_ATTEMPTS {
            {
                let conn = f.db.connect().unwrap();
                conn.execute(
                    "UPDATE merge_intent_review_attempts SET last_attempt = 0 WHERE intent_id = ?1 AND head_sha = ?2",
                    rusqlite::params![f.intent.id, FIXED],
                )
                .unwrap();
            }
            let refreshed = f.active_intent();
            let Some(intent) = refreshed else {
                break;
            };
            let _ = continuation::dispatch_delta_review_for_head(&f.db, &intent, FIXED, &dispatcher)
                .await
                .unwrap();
        }
        let card = f.card();
        let ended = card.merge_intent.unwrap();
        assert_eq!(
            ended.status, MERGE_INTENT_NEEDS_REVIEW,
            "already_reviewed={already_reviewed}"
        );
        assert_eq!(
            ended.reason.as_deref(),
            Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE),
            "already_reviewed={already_reviewed}"
        );
        let detail = card
            .merge_popover_status
            .and_then(|s| s.ended_request)
            .expect("ended request")
            .detail;
        assert!(
            detail.contains("Condition 3"),
            "expected Condition 3 for already_reviewed={already_reviewed}, got {detail}"
        );
    }
}

#[tokio::test]
async fn verdict_apply_continues_and_rejects_broken_main_exception() {
    assert_verdict_apply_broken_main_exception(false).await;
    assert_verdict_apply_broken_main_exception(true).await;
}

async fn assert_verdict_apply_broken_main_exception(disable_before_verdict: bool) {
    // Continuing path via production apply_observed_review_verdict_proposal_reporting.
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    static PROBE: StubMainProbe = StubMainProbe {
        evidence: Vec::new(),
        lineage: Some(false),
    };
    let note = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
    let review = StaticReview(Decision::NeedsOwnerJudgement(
        boss_engine_merge_intent_review::OwnerJudgementEscalation {
            broken_main_exception_eligible: true,
            reason: note.detail.clone(),
            detail: note.detail.clone(),
            ending: Some(Box::new(note)),
            review: None,
        },
    ));
    let _ = settle_with_remediation_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        RemediationSettleOptions {
            settle: SettleOptions::default(),
            remediation_diff_review: true,
            broken_main_test_exception: true,
            broken_main_probe: Some(&PROBE),
        },
        false,
    )
    .await
    .unwrap();
    assert!(
        f.db.awaiting_broken_main_test_exception(&f.intent.id, FIXED)
            .unwrap()
            .is_some()
    );
    if disable_before_verdict {
        f.db.connect().unwrap().execute(
            "INSERT INTO metadata(key, value) VALUES (?1, 'false') ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [boss_protocol::MERGE_INTENT_BROKEN_MAIN_TEST_EXCEPTION_FLAG],
        ).unwrap();
    }
    let batch_id: String = f
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM pr_review_batches WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND target_sha = ?2 ORDER BY generation DESC LIMIT 1",
            rusqlite::params![f.candidate.work_item_id, FIXED],
            |row| row.get(0),
        )
        .unwrap();
    let exec =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&f.candidate.work_item_id)
                .kind(ExecutionKind::PrReview)
                .repo_remote_url(PR)
                .build(),
        )
        .unwrap();
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
            [&batch_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
                (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status, updated_at, execution_id)
             VALUES ('m_sup_clean', ?1, 1, datetime('now'), 'medium', 'claude', 'claude', 'supervisor', 'running', datetime('now'), ?2)",
            rusqlite::params![batch_id, exec.id],
        )
        .unwrap();
    }
    let payload = serde_json::json!({
        "batch_id": batch_id,
        "verdict": {
            "batch_id": batch_id,
            "pr_url": PR,
            "target_sha": FIXED,
            "phase": "pre_merge",
            "summary": "Only fixes the broken-main test without weakening it.",
            "revision_warranted": false,
            "findings": [],
            "rejected": [],
            "contradictions": [],
            "broken_main_test_fix_approved": true
        }
    })
    .to_string();
    let submitted =
        f.db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &exec.id,
            work_item_id: &f.candidate.work_item_id,
            kind: ProposalKind::ReviewVerdict,
            idempotency_key: "verdict-apply-clean",
            payload_json: &payload,
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        submitted.state,
        boss_protocol::ProposalState::Proposed,
        "{:?}",
        submitted.decision_reason
    );
    let proposal_id = submitted.id;
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'applying', final_verdict_proposal_id = ?2 WHERE id = ?1",
            rusqlite::params![batch_id, proposal_id],
        )
        .unwrap();
    }
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(FIXED);
    let inputs = f.db.review_verdict_comparison(&proposal_id).unwrap();
    let obs = ReviewVerdictObservation {
        head_observation_generation: f.db.pr_head_observation_generation(&inputs.cycle_root_id).unwrap(),
        inputs,
        freshness: Some(boss_work_db::PreMergeTargetFreshness::Current),
        deletions: Some(Vec::new()),
        severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
        post_merge_pr_metadata_followup_completion: true,
    };
    let _app =
        f.db.apply_observed_review_verdict_proposal_reporting(&proposal_id, &checker, obs)
            .unwrap();
    if disable_before_verdict {
        assert!(f.active_intent().is_none());
        let ended = f.card().merge_intent.unwrap();
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
        assert_eq!(ended.approved_head_sha.as_deref(), Some(APPROVED));
        assert!(f.executor.merges().is_empty());
        assert_eq!(
            f.db.broken_main_test_exception(&f.intent.id, FIXED)
                .unwrap()
                .unwrap()
                .status,
            "rejected"
        );
        return;
    }
    let after = f.active_intent().expect("request must stay active after approval");
    assert_eq!(after.approved_head_sha.as_deref(), Some(FIXED));
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
              WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1 AND execution_id IS NOT NULL)",
            [&batch_id],
        )
        .unwrap();
    }
    let _ = settle_with_delta_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &StaticReview(Decision::Equivalent("ok".into())),
        Some(f.dispatcher.as_ref()),
        SettleOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(f.executor.merges(), vec![FIXED.to_owned()]);

    // Completed-with-findings rejection path via the same production function.
    let f2 = Scene::new(APPROVED, FIXED);
    f2.seed_ci_remediation(
        (&f2.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f2.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    let mut note2 = Scene::outside_scope_note(APPROVED, FIXED, &[TEST_FILE]);
    assert!(
        try_start_broken_main_exception_with_probe(
            &f2.db,
            &f2.intent,
            FIXED,
            Some(f2.dispatcher.as_ref()),
            &mut note2,
            &StubMainProbe::empty(),
        )
        .await
        .unwrap()
        .is_some()
    );
    let batch2_id: String = f2
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM pr_review_batches WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND target_sha = ?2 ORDER BY generation DESC LIMIT 1",
            rusqlite::params![f2.candidate.work_item_id, FIXED],
            |row| row.get(0),
        )
        .unwrap();
    let leaf_member2: (String, String) = f2
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id, execution_id FROM pr_review_batch_members WHERE batch_id = ?1 AND role != 'supervisor' LIMIT 1",
            [&batch2_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let leaf_report2 = serde_json::json!({
        "batch_id": batch2_id,
        "target_sha": FIXED,
        "report": {
            "batch_id": batch2_id,
            "pr_url": PR,
            "target_sha": FIXED,
            "phase": "pre_merge",
            "summary": "Product behaviour changed outside scope.",
            "coverage": { "files_inspected": [TEST_FILE], "files_omitted": [], "limitations": [] },
            "findings": [{
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": TEST_FILE,
                "title": "Product behaviour changed",
                "problem": "Changes product behaviour outside scope.",
                "impact": "Violates broken-main test-fix exception.",
                "suggested_fix": "Revert the product change.",
                "static_evidence": "test fixture",
                "needs_runtime_verification": false
            }]
        }
    })
    .to_string();
    let leaf_prop2 = f2
        .db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &leaf_member2.1,
            work_item_id: &f2.candidate.work_item_id,
            kind: ProposalKind::ReviewReport,
            idempotency_key: "leaf-report-findings-2",
            payload_json: &leaf_report2,
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        leaf_prop2.state,
        boss_protocol::ProposalState::Applied,
        "{:?}",
        leaf_prop2.decision_reason
    );
    let leaf_role2: String = f2
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT role FROM pr_review_batch_members WHERE id = ?1",
            [&leaf_member2.0],
            |row| row.get(0),
        )
        .unwrap();
    let leaf_source_prefix = leaf_role2.strip_suffix("_reviewer").unwrap_or(&leaf_role2);
    let leaf_source2 = format!("{leaf_source_prefix}-1");
    let exec2 = f2
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&f2.candidate.work_item_id)
                .kind(ExecutionKind::PrReview)
                .repo_remote_url(PR)
                .build(),
        )
        .unwrap();
    {
        let conn = f2.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
            [&batch2_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
                (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status, updated_at, execution_id)
             VALUES ('m_sup_findings', ?1, 1, datetime('now'), 'medium', 'claude', 'claude', 'supervisor', 'running', datetime('now'), ?2)",
            rusqlite::params![batch2_id, exec2.id],
        )
        .unwrap();
    }
    let payload2 = serde_json::json!({
        "batch_id": batch2_id,
        "verdict": {
            "batch_id": batch2_id,
            "pr_url": PR,
            "target_sha": FIXED,
            "phase": "pre_merge",
            "summary": "Changes product behaviour outside scope.",
            "revision_warranted": true,
            "findings": [{
                "id": "F1",
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": TEST_FILE,
                "title": "Product behaviour changed",
                "detail": "Changes product behaviour outside scope.",
                "sources": [leaf_source2]
            }],
            "rejected": [],
            "contradictions": [],
            "broken_main_test_fix_approved": false
        }
    })
    .to_string();
    let submitted2 = f2
        .db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &exec2.id,
            work_item_id: &f2.candidate.work_item_id,
            kind: ProposalKind::ReviewVerdict,
            idempotency_key: "verdict-apply-findings",
            payload_json: &payload2,
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        submitted2.state,
        boss_protocol::ProposalState::Proposed,
        "{:?}",
        submitted2.decision_reason
    );
    let proposal_id2 = submitted2.id;
    {
        let conn = f2.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batches SET status = 'applying', final_verdict_proposal_id = ?2 WHERE id = ?1",
            rusqlite::params![batch2_id, proposal_id2],
        )
        .unwrap();
    }
    let inputs2 = f2.db.review_verdict_comparison(&proposal_id2).unwrap();
    let obs2 = ReviewVerdictObservation {
        head_observation_generation: f2.db.pr_head_observation_generation(&inputs2.cycle_root_id).unwrap(),
        inputs: inputs2,
        freshness: Some(boss_work_db::PreMergeTargetFreshness::Current),
        deletions: Some(Vec::new()),
        severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
        post_merge_pr_metadata_followup_completion: true,
    };
    let _ = f2
        .db
        .apply_observed_review_verdict_proposal_reporting(&proposal_id2, &checker, obs2)
        .unwrap();
    let ended = f2.card().merge_intent.unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE));
    assert!(f2.executor.merges().is_empty());
}

#[tokio::test]
async fn unavailable_owner_verdict_ends_without_broken_main_exception() {
    static PROBE: StubMainProbe = StubMainProbe {
        evidence: Vec::new(),
        lineage: Some(false),
    };
    let f = Scene::new(APPROVED, FIXED);
    f.seed_ci_remediation(
        (&f.candidate.work_item_id, PR, 5738),
        (APPROVED, Some(FIXED)),
        Some(BROKEN_TEST),
        "bazel-build-test",
    );
    f.seed_other_pr_failure(Some(BROKEN_TEST), "bazel-build-test");
    struct FailingOwnerReview;
    #[async_trait]
    impl boss_engine_merge_intent_review::SourceFetcher for FailingOwnerReview {
        async fn metadata(
            &self,
            _: &str,
        ) -> Result<boss_github::pr_files::PrComparisonMetadata, boss_engine_merge_intent_review::SourceError> {
            Ok(boss_github::pr_files::PrComparisonMetadata::builder()
                .number(5738)
                .title("Repair")
                .base_repository("spinyfin/mono")
                .head_repository("spinyfin/mono")
                .head_ref_name("repair")
                .base_sha("base")
                .head_sha(FIXED)
                .changed_files(2)
                .build())
        }
        async fn compare(
            &self,
            _: &str,
            _: &str,
            head: &str,
        ) -> Result<serde_json::Value, boss_engine_merge_intent_review::SourceError> {
            let mut files = vec![serde_json::json!({
                "filename": "src/feature.rs", "status": "modified", "additions": 1, "deletions": 1,
                "patch": "@@ -1 +1 @@\n-before\n+approved"
            })];
            if head == FIXED {
                files.push(serde_json::json!({
                    "filename": TEST_FILE, "status": "modified", "additions": 1, "deletions": 1,
                    "patch": "@@ -1 +1 @@\n-broken\n+fixed"
                }));
            }
            Ok(serde_json::json!({"merge_base_commit": {"sha": "base"}, "files": files}))
        }
    }
    #[async_trait]
    impl boss_engine_merge_intent_review::RepairReviewAgent for FailingOwnerReview {
        fn enabled(&self) -> bool {
            true
        }
        async fn review(
            &self,
            request: boss_engine_merge_intent_review::RepairReviewRequest,
        ) -> Result<boss_engine_merge_intent_review::AcceptedReview, String> {
            assert!(request.user_prompt.contains("Keep exponential backoff"));
            Err("reviewer unavailable".into())
        }
    }
    #[async_trait]
    impl RepairReview for FailingOwnerReview {
        async fn assess_for_ready(
            &self,
            pr: &str,
            approved: &str,
            head: &str,
            _: &RepairReviewContext,
        ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
            let decision = boss_engine_merge_intent_review::LiveRepairReview::new()
                .with_workspace_snapshots_enabled(|| false)
                .with_main_snapshot_recovery_enabled(|| false)
                .with_lockfile_verification_enabled(|| false)
                .with_main_aware_enabled(|| false)
                .with_repair_review_agent(Arc::new(FailingOwnerReview))
                .assess_for_ready_with(
                    self,
                    pr,
                    approved,
                    head,
                    &RepairReviewContext {
                        owner_decisions: vec!["Keep exponential backoff".into()],
                    },
                )
                .await?;
            assert!(
                matches!(&decision, Decision::NeedsOwnerJudgement(escalation)
                if !escalation.broken_main_exception_eligible),
                "{decision:?}"
            );
            Ok(decision)
        }
    }
    let review = FailingOwnerReview;
    settle_with_remediation_options(
        &f.db,
        &f.candidate,
        f.executor.as_ref(),
        &review,
        Some(f.dispatcher.as_ref()),
        RemediationSettleOptions {
            settle: SettleOptions::default(),
            remediation_diff_review: true,
            broken_main_test_exception: true,
            broken_main_probe: Some(&PROBE),
        },
        false,
    )
    .await
    .unwrap();
    assert!(f.active_intent().is_none());
    assert!(f.db.broken_main_test_exception(&f.intent.id, FIXED).unwrap().is_none());
    assert!(f.executor.merges().is_empty());
}
