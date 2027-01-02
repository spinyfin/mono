use std::sync::{Arc, Mutex};

use async_trait::async_trait;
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
    BrokenMainEvidence, BrokenMainEvidenceSource, CandidateMainRedWait, CiRemediationInsertInput, FakePrStateChecker,
    PrOpenState, PrPollStateInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    SubmitWorkerProposalInput, WorkDb, WorkDbTestCreators,
};

use super::broken_main::{MainTestEvidenceProbe, try_start_broken_main_exception};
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
    evidence: Vec<BrokenMainEvidence>,
}

impl StubMainProbe {
    fn empty() -> Self {
        Self { evidence: Vec::new() }
    }

    fn with_test(target: &str, url: &str) -> Self {
        Self {
            evidence: vec![
                BrokenMainEvidence::builder()
                    .target(target)
                    .source(BrokenMainEvidenceSource::MainBuild)
                    .check_name("bazel-build-test")
                    .url(url)
                    .commit_sha(MAIN_SHA)
                    .summary(format!(
                        "`{target}` failed in main build `eeee555` for check `bazel-build-test` ({url})"
                    ))
                    .build(),
            ],
        }
    }
}

#[async_trait]
impl MainTestEvidenceProbe for StubMainProbe {
    async fn failing_targets_for_main_wait(
        &self,
        _wait: &CandidateMainRedWait,
        candidate_targets: &[String],
    ) -> Vec<BrokenMainEvidence> {
        self.evidence
            .iter()
            .filter(|e| candidate_targets.contains(&e.target))
            .cloned()
            .collect()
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

    let started = try_start_broken_main_exception(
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

    let started = try_start_broken_main_exception(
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

    let started = try_start_broken_main_exception(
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

    let started = try_start_broken_main_exception(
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
        try_start_broken_main_exception(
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
        try_start_broken_main_exception(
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
async fn product_behaviour_change_or_missing_confirmation_ends_request() {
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
        try_start_broken_main_exception(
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
        try_start_broken_main_exception(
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
    let second_started = try_start_broken_main_exception(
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
        let started = try_start_broken_main_exception(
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
