use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use boss_engine_merge_intent_review::{
    ChangedLineSpan, Decision, RemediationDiff, RemediationFileScope, RepairReview, RepairReviewContext,
};
use boss_engine_merge_poller::ConflictHandling;
use boss_execution_contracts::NoopExecutionPublisher;
use boss_feature_flags::{FeatureFlagsStore, MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG};
use boss_protocol::{
    CreateChoreInput, MERGE_INTENT_ACTIVE, MERGE_INTENT_INVALIDATED, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
    MergeRepairReview, MergeRepairReviewItem, ProposalKind, ReviewBatchMemberRole, ReviewBatchPhase,
    ReviewClassification, ReviewLanguageBucket, ReviewProfile, ReviewReportProposalPayload, ReviewSection,
    ReviewVerdictProposalPayload, TaskKind, TaskStatus, WorkItem, WorkItemPatch,
};
use boss_work_db::{
    ConflictResolutionInsertInput, FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState, PrPollStateInput,
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, ReviewBatchCreateInput,
    ReviewBatchDispatch, SubmitWorkerProposalInput, WorkDbTestCreators,
};

use super::*;
use crate::review_verdict_apply_sweep::{ReviewVerdictExperiments, apply_review_verdict_proposal_with};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/4785";
const REPO_REMOTE: &str = "https://github.com/spinyfin/mono";
const APPROVED_HEAD: &str = "a217816baf000000000000000000000000000000";
const REPAIRED_HEAD: &str = "0530cd35ff000000000000000000000000000000";

struct RecordingMergeExecutor {
    merges: Mutex<Vec<String>>,
}

impl RecordingMergeExecutor {
    fn new() -> Self {
        Self {
            merges: Mutex::new(Vec::new()),
        }
    }

    fn merges(&self) -> Vec<String> {
        self.merges.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DirectMergeExecutor for RecordingMergeExecutor {
    async fn execute(&self, _pr_url: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        self.execute_matching_head(_pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        _pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        let head = expected_head_sha.unwrap_or(APPROVED_HEAD).to_owned();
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

struct FixedDecisionReview {
    decision: Decision,
    calls: AtomicUsize,
}

impl FixedDecisionReview {
    fn new(decision: Decision) -> Self {
        Self {
            decision,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl RepairReview for FixedDecisionReview {
    async fn assess(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.decision.clone())
    }

    async fn assess_for_merge_intent(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
        _context: &RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.decision.clone())
    }
}

struct RecordingDeltaReviewDispatcher {
    dispatched_heads: Mutex<Vec<String>>,
}

impl RecordingDeltaReviewDispatcher {
    fn new() -> Self {
        Self {
            dispatched_heads: Mutex::new(Vec::new()),
        }
    }

    fn dispatched(&self) -> Vec<String> {
        self.dispatched_heads.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DeltaReviewDispatcher for RecordingDeltaReviewDispatcher {
    async fn dispatch_delta_review(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        expected_head: &str,
    ) -> anyhow::Result<ReviewBatchDispatch> {
        self.dispatched_heads.lock().unwrap().push(expected_head.to_owned());
        let metadata = serde_json::json!({
            "state": "OPEN",
            "baseRefOid": "base-after",
            "headRefOid": expected_head,
            "files": [{"path": "tools/boss/engine/core/src/conflict.rs"}],
            "additions": 6,
            "deletions": 2
        });
        let mut input = boss_engine_completion::review_batch_input_from_metadata(db, work_item_id, pr_url, metadata)?;
        input.single_reviewer_light = false;
        db.request_delta_review_batch_for_pool(input, 16)
    }
}

fn sample_conflict_remediation_diff() -> RemediationDiff {
    RemediationDiff {
        approved_head: APPROVED_HEAD.to_owned(),
        repaired_head: REPAIRED_HEAD.to_owned(),
        approved_merge_base: "base-before".to_owned(),
        repaired_merge_base: "base-after".to_owned(),
        changed_files: vec!["tools/boss/engine/core/src/conflict.rs".to_owned()],
        files: vec![RemediationFileScope {
            path: "tools/boss/engine/core/src/conflict.rs".to_owned(),
            previous_path: None,
            whole_file: false,
            changed_spans: vec![ChangedLineSpan { start: 40, end: 48 }],
        }],
        unified_diff: "diff --git a/tools/boss/engine/core/src/conflict.rs b/tools/boss/engine/core/src/conflict.rs\n--- a/tools/boss/engine/core/src/conflict.rs\n+++ b/tools/boss/engine/core/src/conflict.rs\n@@ -40,3 +40,4 @@\n context();\n+reconciled_conflict_resolution();\n tail();\n".to_owned(),
        approved_hunks_reference: String::new(),
    }
}

struct ConflictRemediationScene {
    db: WorkDb,
    candidate: PendingMergeCheck,
    proposal_id: String,
}

impl ConflictRemediationScene {
    /// Description of the one task whose `created_via` matches `pattern`.
    fn task_created_via(&self, pattern: &str) -> String {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT description FROM tasks WHERE created_via LIKE ?1 AND deleted_at IS NULL",
                [pattern],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// `(title, holds_merge_intent)` for every persisted scope decision.
    fn scope_decisions(&self) -> Vec<(String, bool)> {
        let conn = self.db.connect().unwrap();
        let mut statement = conn
            .prepare("SELECT finding_title, holds_merge_intent FROM pr_review_scope_decisions ORDER BY finding_title")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn stage_with_findings(findings: serde_json::Value) -> Self {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        crate::test_support::insert_host_capability(&db, "local", "driver=claude", "auto");
        crate::test_support::insert_host_capability(&db, "local", "driver=codex", "auto");
        let product = crate::test_support::create_test_product_named(&db, "Conflict remediation merge");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET merge_mechanism = 'direct', repo_remote_url = ?2 WHERE id = ?1",
                rusqlite::params![product.id, REPO_REMOTE],
            )
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Design completion gate")
                    .description("Enforce project-plan admission gate.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR_URL.into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2, pr_mergeable_state = 'mergeable',
                                  ci_required_state = 'success', last_reviewed_sha = ?2,
                                  repo_remote_url = ?3
                 WHERE id = ?1",
                rusqlite::params![chore.id, APPROVED_HEAD, REPO_REMOTE],
            )
            .unwrap();

        // Owner requests merge at `APPROVED_HEAD`.
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&chore.id)
                .pr_url(PR_URL)
                .head_sha(APPROVED_HEAD)
                .build(),
            "{}",
        )
        .unwrap();
        db.record_merge_intent(&chore.id, PR_URL, Some(APPROVED_HEAD)).unwrap();
        db.retire_github_merge_intent(&chore.id, PR_URL, "dequeued").unwrap();
        db.set_task_merge_queue_state(&chore.id, None, None).unwrap();

        // Merge flow resolves a conflict with `main` and pushes `REPAIRED_HEAD`.
        let conflict = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: PR_URL.to_owned(),
                pr_number: 4785,
                head_branch: "feature".to_owned(),
                base_branch: "main".to_owned(),
                base_sha_at_trigger: Some("base-after".to_owned()),
                head_sha_before: Some(APPROVED_HEAD.to_owned()),
            })
            .unwrap()
            .unwrap();
        db.mark_conflict_resolution_succeeded(&conflict.id, Some(REPAIRED_HEAD))
            .unwrap();
        db.update_task_pr_poll_state(
            &chore.id,
            PrPollStateInput {
                caller: "merge_intent_remediation_review_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(REPAIRED_HEAD),
                ..Default::default()
            },
        )
        .unwrap();

        // Moved-head / revision completion admits a pre-merge review batch on `REPAIRED_HEAD`
        // while `merge_intents.reason` is still `NULL`.
        let classification = ReviewClassification::builder()
            .changed_files(vec![
                "tools/boss/engine/work-db/src/project_plans.rs".to_owned(),
                "tools/boss/engine/completion/src/pr_transition.rs".to_owned(),
                "tools/boss/engine/core/src/conflict.rs".to_owned(),
            ])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![ReviewLanguageBucket::Rust])
            .profile(ReviewProfile::Standard)
            .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
            .additions(85)
            .deletions(14)
            .build();
        let (batch, _execs) = match db
            .create_pre_merge_review_batch(
                ReviewBatchCreateInput::builder()
                    .cycle_root_id(chore.id.clone())
                    .base_sha("base-after")
                    .classification(classification)
                    .phase(ReviewBatchPhase::PreMerge)
                    .pr_number(4785)
                    .pr_url(PR_URL)
                    .target_sha(REPAIRED_HEAD)
                    .build(),
                REPO_REMOTE,
            )
            .unwrap()
        {
            ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
            other => panic!("expected pre-merge batch, got {other:?}"),
        };
        let leaf_members: Vec<_> = db
            .review_batch_members(&batch.id)
            .unwrap()
            .into_iter()
            .filter(|m| m.role != ReviewBatchMemberRole::Supervisor)
            .collect();
        let finding_arr = findings.as_array().expect("findings json array");
        let leaf_findings: Vec<serde_json::Value> = finding_arr
            .iter()
            .map(|f| {
                serde_json::json!({
                    "severity": f["severity"],
                    "category": f["category"],
                    "confidence": f["confidence"],
                    "file": f["file"],
                    "location": f["location"],
                    "title": f["title"],
                    "problem": f["detail"],
                    "impact": f["detail"],
                    "suggested_fix": "Fix the reported defect.",
                    "static_evidence": f["location"],
                    "needs_runtime_verification": false
                })
            })
            .collect();
        let mut role_prefixes = Vec::new();
        for member in &leaf_members {
            let exec_id = member.execution_id.as_deref().expect("leaf execution id");
            let prefix = match member.role {
                ReviewBatchMemberRole::ClaudeReviewer => "claude",
                ReviewBatchMemberRole::CodexReviewer => "codex",
                ReviewBatchMemberRole::AgyReviewer => "agy",
                ReviewBatchMemberRole::GrokReviewer => "grok",
                _ => unreachable!(),
            };
            role_prefixes.push(prefix);
            let report = ReviewReportProposalPayload {
                batch_id: batch.id.clone(),
                target_sha: REPAIRED_HEAD.to_owned(),
                report: serde_json::json!({
                    "batch_id": batch.id,
                    "pr_url": PR_URL,
                    "target_sha": REPAIRED_HEAD,
                    "phase": "pre_merge",
                    "summary": "Review report.",
                    "coverage": {
                        "files_inspected": ["tools/boss/engine/core/src/conflict.rs"],
                        "files_omitted": [],
                        "limitations": []
                    },
                    "findings": leaf_findings
                }),
            };
            let report_out = db
                .submit_worker_proposal(SubmitWorkerProposalInput {
                    execution_id: exec_id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::ReviewReport,
                    payload_json: &serde_json::to_string(&report).unwrap(),
                    idempotency_key: &format!("report-{exec_id}"),
                })
                .unwrap()
                .unwrap();
            assert_eq!(
                report_out.proposal.state,
                boss_protocol::ProposalState::Applied,
                "{:?}",
                report_out.proposal.decision_reason
            );
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                    [exec_id],
                )
                .unwrap();
        }
        let verdict_findings: Vec<serde_json::Value> = finding_arr
            .iter()
            .enumerate()
            .map(|(idx, f)| {
                let mut item = f.clone();
                let sources: Vec<String> = role_prefixes.iter().map(|p| format!("{p}-{}", idx + 1)).collect();
                item["sources"] = serde_json::json!(sources);
                item
            })
            .collect();
        let supervisor_exec = db
            .review_batch_members(&batch.id)
            .unwrap()
            .into_iter()
            .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
            .and_then(|m| m.execution_id)
            .expect("supervisor execution");
        let verdict = ReviewVerdictProposalPayload {
            batch_id: batch.id.clone(),
            verdict: serde_json::json!({
                "batch_id": batch.id,
                "pr_url": PR_URL,
                "target_sha": REPAIRED_HEAD,
                "phase": "pre_merge",
                "summary": "Review findings.",
                "revision_warranted": true,
                "findings": verdict_findings,
                "rejected": [],
                "contradictions": []
            }),
        };
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &supervisor_exec,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &serde_json::to_string(&verdict).unwrap(),
                idempotency_key: "verdict-repaired-head",
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            submitted.proposal.state,
            boss_protocol::ProposalState::Proposed,
            "{:?}",
            submitted.proposal.decision_reason
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&supervisor_exec],
            )
            .unwrap();

        Self {
            db,
            candidate: PendingMergeCheck {
                work_item_id: chore.id,
                product_id: product.id,
                pr_url: PR_URL.to_owned(),
            },
            proposal_id: submitted.proposal.id,
        }
    }
}

#[tokio::test]
async fn unrelated_full_review_findings_after_conflict_fix_do_not_end_merge_intent_and_are_recorded() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {
            "id": "C1",
            "severity": "high",
            "category": "architecture",
            "confidence": "high",
            "file": "tools/boss/engine/work-db/src/project_plans.rs",
            "location": "L88",
            "title": "Design-completion gate has no runtime kill switch",
            "detail": "Gate blocks admission with no feature flag.",
            "sources": ["claude-1", "codex-1"]
        },
        {
            "id": "C2",
            "severity": "medium",
            "category": "correctness",
            "confidence": "high",
            "file": "tools/boss/engine/completion/src/pr_transition.rs",
            "location": "L144",
            "title": "Review batch is admitted before the missing-plan gate refuses",
            "detail": "Still unresolved from an earlier round.",
            "sources": ["claude-1"]
        }
    ]));

    let posted_comments: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let comments_sink = Arc::clone(&posted_comments);
    let rem_diff = sample_conflict_remediation_diff();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(FeatureFlagsStore::default_path(
        flags_dir.path(),
    )));
    let experiments = ReviewVerdictExperiments::new(Arc::clone(&flags))
        .with_comment_poster(Arc::new(move |pr_url, body| {
            comments_sink.lock().unwrap().push((pr_url.to_owned(), body.to_owned()));
            Ok(())
        }))
        .with_remediation_diff_observer(Arc::new(move |pr_url, approved, target| {
            assert_eq!(pr_url, PR_URL);
            assert_eq!(approved, APPROVED_HEAD);
            assert_eq!(target, REPAIRED_HEAD);
            Ok(rem_diff.clone())
        }));

    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);
    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();

    // 1. Standing merge request stays active (NOT cleared as `non_remediation_revision`).
    let standing = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .expect("standing merge request must remain active");
    assert_eq!(standing.status, MERGE_INTENT_ACTIVE);

    // 2. No in-PR revision child was created; instead a standalone `depends_on`-gated follow-up was minted.
    let revisions = scene
        .db
        .list_revisions(
            &scene.candidate.product_id,
            None,
            false,
            Some(&scene.candidate.work_item_id),
        )
        .unwrap();
    assert!(
        revisions.is_empty(),
        "out-of-diff findings must not mint an in-PR revision that cancels the merge request: {revisions:?}"
    );
    let followup_id = applied
        .remediation_id
        .expect("above-bar out-of-diff findings must still surface as a standalone follow-up");
    let WorkItem::Chore(followup) = scene.db.get_work_item(&followup_id).unwrap() else {
        panic!("expected follow-up task");
    };
    assert_eq!(followup.kind, TaskKind::Followup);
    assert_eq!(followup.status, TaskStatus::Blocked);
    let prereq_ids: Vec<String> = scene
        .db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: followup.id.clone(),
            direction: Some(boss_protocol::DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites
        .into_iter()
        .map(|edge| edge.prerequisite_id)
        .collect();
    assert_eq!(
        prereq_ids,
        vec![scene.candidate.work_item_id.clone()],
        "follow-up must wait on the origin PR without blocking its merge"
    );
    assert!(
        followup
            .description
            .contains("Design-completion gate has no runtime kill switch")
    );
    assert_eq!(
        followup.name,
        "Follow-up from PR #4785's review: 2 findings that didn't block the merge"
    );
    assert!(followup.description.contains("during pre-merge review"));
    assert!(!followup.description.contains("post-merge review"));
    assert!(
        followup
            .description
            .contains("Review batch is admitted before the missing-plan gate refuses")
    );

    // 3. Findings are recorded in `pr_review_verdicts` and on the card badge, and posted to the PR.
    let (findings_count, revision_warranted, gate_outcome): (i64, bool, String) = scene
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT findings_count, revision_warranted, gate_outcome
             FROM pr_review_verdicts WHERE work_item_id = ?1",
            [&scene.candidate.work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(findings_count, 2);
    assert!(!revision_warranted);
    assert_eq!(gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);

    let WorkItem::Chore(card) = scene
        .db
        .get_work_item_for_merge_readiness(&scene.candidate.work_item_id)
        .unwrap()
    else {
        panic!("expected root chore");
    };
    assert_eq!(card.review_section, Some(ReviewSection::Ready));
    let badge = card.ai_review_badge.expect("review badge must carry recorded findings");
    assert_eq!(badge.finding_count, Some(2));
    assert!(
        badge.label.contains("non-blocking"),
        "expected non-blocking badge label, got {:?}",
        badge.label
    );
    assert!(
        badge
            .findings_markdown
            .as_deref()
            .is_some_and(|md| md.contains("Design-completion gate has no runtime kill switch")),
        "expected recorded findings markdown on card badge"
    );

    {
        let comments = posted_comments.lock().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].0, PR_URL);
        assert!(
            comments[0]
                .1
                .contains("in parts of the PR that the automatic fix didn't change")
        );
        assert!(
            comments[0]
                .1
                .contains("Design-completion gate has no runtime kill switch")
        );
        assert!(
            comments[0]
                .1
                .contains("Review batch is admitted before the missing-plan gate refuses")
        );
    }

    // 4. Settlement recognizes the clean post-request remediation review batch on `REPAIRED_HEAD`
    // and merges `REPAIRED_HEAD` without dispatching a second duplicate review batch.
    let executor = Arc::new(RecordingMergeExecutor::new());
    let repair_review = Arc::new(FixedDecisionReview::new(Decision::StructuredNeedsReview(
        MergeRepairReview {
            summary: "Conflict fix touched conflict.rs".into(),
            primary_concern: Some("Verify conflict reconciliation".into()),
            items: vec![MergeRepairReviewItem {
                file: "tools/boss/engine/core/src/conflict.rs".into(),
                description: "Adjusted call site for main".into(),
            }],
            detail: "Adjusted call site for main in conflict.rs.".into(),
        },
    )));
    let dispatcher = Arc::new(RecordingDeltaReviewDispatcher::new());
    let host = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)
        .with_merge_executor(executor.clone())
        .with_merge_review(repair_review)
        .with_delta_review_dispatcher(dispatcher.clone())
        .with_feature_flags(flags);

    host.resume_merge_after_conflict(&scene.db, &NoopExecutionPublisher, &scene.candidate)
        .await;

    assert!(
        dispatcher.dispatched().is_empty(),
        "must not remint a second review batch when post-request remediation batch already completed cleanly"
    );
    assert_eq!(executor.merges(), vec![REPAIRED_HEAD.to_owned()]);
}

#[test]
fn finding_inside_conflict_fix_diff_creates_in_pr_revision_and_ends_standing_merge_intent() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {
            "id": "C1",
            "severity": "high",
            "category": "correctness",
            "confidence": "high",
            "file": "tools/boss/engine/core/src/conflict.rs",
            "location": "L43",
            "title": "Conflict resolution dropped lock release on error return",
            "detail": "The merged hunk returns early before releasing the guard.",
            "sources": ["claude-1", "codex-1"]
        },
        {
            "id": "C2",
            "severity": "high",
            "category": "architecture",
            "confidence": "high",
            "file": "tools/boss/engine/work-db/src/project_plans.rs",
            "location": "L88",
            "title": "Unrelated finding outside conflict fix",
            "detail": "Outside remediation diff.",
            "sources": ["claude-1"]
        },
        {
            "id": "C3",
            "severity": "high",
            "category": "architecture",
            "confidence": "high",
            "file": "tools/boss/engine/work-db/src/project_plans.rs",
            "location": "L90",
            "title": "Unrelated plans need a new capability",
            "detail": "Requires an additional capability.",
            "scope_expanding": true,
            "scope_reason": "A",
            "sources": ["claude-1"]
        }
    ]));

    let rem_diff = sample_conflict_remediation_diff();
    let comments = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&comments);
    let experiments = ReviewVerdictExperiments::default()
        .with_comment_poster(Arc::new(move |_, body| {
            sink.lock().unwrap().push(body.to_owned());
            Ok(())
        }))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);

    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();

    // An in-PR revision IS created for the finding inside the conflict-fix diff.
    let revisions = scene
        .db
        .list_revisions(
            &scene.candidate.product_id,
            None,
            false,
            Some(&scene.candidate.work_item_id),
        )
        .unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(applied.remediation_id.as_deref(), Some(revisions[0].id.as_str()));
    assert_eq!(revisions[0].status, TaskStatus::Todo);
    assert!(
        revisions[0]
            .description
            .contains("Conflict resolution dropped lock release")
    );
    assert!(
        !revisions[0]
            .description
            .contains("Unrelated finding outside conflict fix")
    );
    // The out-of-diff findings get their own homes: an ordinary one in a
    // follow-up, a scope-expanding one in the owner's scope decision.
    let followup = scene.task_created_via("pr_review:out-of-diff:%");
    assert!(followup.contains("Unrelated finding outside conflict fix"));
    assert!(!followup.contains("Unrelated plans need a new capability"));
    assert!(!followup.contains("Conflict resolution dropped lock release"));
    assert_eq!(
        scene.scope_decisions(),
        vec![("Unrelated plans need a new capability".to_owned(), false)]
    );

    let comments = comments.lock().unwrap();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("Unrelated finding outside conflict fix"));
    assert!(!comments[0].contains("Conflict resolution dropped lock release"));

    let (revision_warranted, gate_outcome): (bool, String) = scene
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT revision_warranted, gate_outcome FROM pr_review_verdicts WHERE work_item_id = ?1",
            [&scene.candidate.work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(revision_warranted);
    assert_eq!(gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);

    // Standing merge request IS ended with `invalidated` / `non_remediation_revision`.
    assert!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
            .unwrap()
            .is_none(),
        "in-diff blocking finding must end the standing merge request"
    );
    let (ended_status, ended_reason): (String, Option<String>) = scene
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, reason FROM merge_intents WHERE work_item_id = ?1 ORDER BY created_at DESC LIMIT 1",
            [&scene.candidate.work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(ended_status, MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended_reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
}

#[test]
fn out_of_diff_scope_expanding_finding_awaits_the_owner_without_holding_the_merge_request() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([{
        "id": "C1", "severity": "high", "category": "architecture", "confidence": "high",
        "file": "tools/boss/engine/work-db/src/project_plans.rs", "location": "L88",
        "title": "Unrelated plans need a new capability", "detail": "Requires an additional capability.",
        "scope_expanding": true, "scope_reason": "A", "sources": ["claude-1"]
    }]));
    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::default()
        .with_comment_poster(Arc::new(|_, _| Ok(())))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);

    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();

    assert_eq!(applied.remediation_id, None, "no automatic work for a scoped finding");
    assert_eq!(
        scene.scope_decisions(),
        vec![("Unrelated plans need a new capability".to_owned(), false)]
    );
    assert!(
        applied
            .below_bar_comment
            .unwrap()
            .body
            .contains("held for an owner scope decision")
    );
    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .expect("an out-of-diff decision must not end the merge request");
    assert_ne!(
        scene.db.merge_intent_delta_findings_wait(&intent).unwrap(),
        boss_work_db::MergeIntentDeltaFindingsWait::Waiting,
    );

    // The projected question stays visible on the PR card, but running the
    // settle sweep must still proceed past it because holds_merge_intent = 0.
    let WorkItem::Chore(card) = scene
        .db
        .get_work_item_for_merge_readiness(&scene.candidate.work_item_id)
        .unwrap()
    else {
        panic!("expected root chore");
    };
    assert!(card.operator_question.is_some(), "question stays visible on PR card");
    assert_eq!(card.review_section, Some(ReviewSection::NeedsAttention));
    assert!(!scene.db.operator_question_holds_merge_intent(&card).unwrap());

    let executor = RecordingMergeExecutor::new();
    let review = FixedDecisionReview::new(Decision::Equivalent("conflict fix only".to_owned()));
    let delta_review = RecordingDeltaReviewDispatcher::new();
    let publisher = NoopExecutionPublisher;
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(settle_after_clean_probe_with_options(
            &scene.db,
            &publisher,
            &scene.candidate,
            &executor,
            &review,
            Some(&delta_review),
            SettleOptions {
                auto_review_bounce: true,
                review_wakeup: true,
                ..Default::default()
            },
        ));
    assert!(
        !executor.merges().is_empty()
            || !delta_review.dispatched().is_empty()
            || scene
                .db
                .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
                .unwrap()
                .and_then(|i| i.head_bounce)
                .is_some(),
        "settle sweep must not stall on a non-holding projected scope question"
    );
}

#[test]
fn finding_in_same_file_but_untouched_hunk_does_not_end_standing_merge_intent() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {
            "id": "C1",
            "severity": "high",
            "category": "correctness",
            "confidence": "high",
            "file": "tools/boss/engine/core/src/conflict.rs",
            "location": "L320-L330",
            "title": "Pre-existing PR hunk in conflict.rs outside conflict-fix lines",
            "detail": "Lines 320-330 were already approved before the conflict fix at lines 40-48.",
            "sources": ["codex-1"]
        }
    ]));

    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::default()
        .with_comment_poster(Arc::new(|_, _| Ok(())))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);

    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();

    assert!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
            .unwrap()
            .is_some(),
        "finding in an untouched hunk of the same file must not end the standing merge request"
    );
    assert!(
        scene
            .db
            .list_revisions(
                &scene.candidate.product_id,
                None,
                false,
                Some(&scene.candidate.work_item_id),
            )
            .unwrap()
            .is_empty()
    );
    assert!(applied.remediation_id.is_some());
    assert!(applied.below_bar_comment.is_some());
}

#[test]
fn explicitly_requested_review_keeps_full_pr_scope() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([{
        "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
        "file": "tools/boss/engine/work-db/src/project_plans.rs", "location": "L88",
        "title": "Full review defect", "detail": "An explicit review must cover this unchanged file.",
        "sources": ["claude-1"]
    }]));
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET explicit = 1 WHERE cycle_root_id = ?1",
            [&scene.candidate.work_item_id],
        )
        .unwrap();
    assert!(
        scene
            .db
            .review_verdict_active_remediation_scope(&scene.proposal_id)
            .unwrap()
            .is_none()
    );
    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::default()
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);
    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();
    let revisions = scene
        .db
        .list_revisions(
            &scene.candidate.product_id,
            None,
            false,
            Some(&scene.candidate.work_item_id),
        )
        .unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(applied.remediation_id.as_deref(), Some(revisions[0].id.as_str()));
    assert!(revisions[0].description.contains("Full review defect"));
}

#[test]
fn scope_only_blocker_still_surfaces_unrelated_ordinary_findings() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {"id":"C1", "severity":"high", "category":"architecture", "confidence":"high",
         "file":"tools/boss/engine/core/src/conflict.rs", "location":"L43",
         "title":"Repair needs a wider design", "detail":"Requires an additional capability.",
         "scope_expanding":true, "scope_reason":"A", "sources":["claude-1"]},
        {"id":"C2", "severity":"high", "category":"correctness", "confidence":"high",
         "file":"tools/boss/engine/work-db/src/project_plans.rs", "location":"L88",
         "title":"Unchanged code defect", "detail":"Must be surfaced separately.", "sources":["claude-1"]}
    ]));
    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::default()
        .with_comment_poster(Arc::new(|_, _| Ok(())))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);
    let applied =
        apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();
    assert!(
        applied
            .below_bar_comment
            .unwrap()
            .body
            .contains("Unchanged code defect")
    );
    assert!(
        scene
            .db
            .list_revisions(
                &scene.candidate.product_id,
                None,
                false,
                Some(&scene.candidate.work_item_id)
            )
            .unwrap()
            .is_empty()
    );
}

/// A delta review on `REPAIRED_HEAD` that commits clean but leaves a
/// low-severity in-diff scope decision unanswered.
fn low_severity_scope_hold_scene(veto_enabled: bool) -> ConflictRemediationScene {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {"id":"C1", "severity":"low", "category":"architecture", "confidence":"high",
         "file":"tools/boss/engine/core/src/conflict.rs", "location":"L43",
         "title":"Low-severity repair widens design scope", "detail":"Requires an owner scope decision.",
         "scope_expanding":true, "scope_reason":"A", "sources":["claude-1"]}
    ]));
    scene
        .db
        .set_metadata(
            boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG,
            &veto_enabled.to_string(),
        )
        .unwrap();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET reason = ?2, decided_head_sha = ?3 WHERE work_item_id = ?1 AND status = 'active'",
            rusqlite::params![
                scene.candidate.work_item_id,
                boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                REPAIRED_HEAD
            ],
        )
        .unwrap();
    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::default()
        .with_comment_poster(Arc::new(|_, _| Ok(())))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);

    apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();
    scene
}

#[test]
fn low_severity_in_diff_scope_decision_prevents_merge_intent_approval() {
    let scene = low_severity_scope_hold_scene(true);

    assert_eq!(
        scene.scope_decisions(),
        vec![("Low-severity repair widens design scope".to_owned(), true)]
    );
    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .expect("intent should remain active awaiting owner scope decision");
    assert_eq!(
        intent.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW),
        "low-severity in-diff scope hold must prevent approving the merge intent"
    );
    assert_eq!(intent.approved_head_sha.as_deref(), Some(APPROVED_HEAD));
    assert!(
        !scene
            .db
            .merge_intent_has_clean_post_request_review_batch(&intent, REPAIRED_HEAD)
            .unwrap(),
        "clean-batch check must respect unanswered scope hold"
    );
    assert!(
        !scene
            .db
            .record_merge_intent_remediation_batch_approved(&intent.id, REPAIRED_HEAD)
            .unwrap(),
        "remediation batch approval update must respect unanswered scope hold"
    );
}

#[tokio::test]
async fn settlement_waits_on_unanswered_scope_hold_instead_of_requesting_repair_review() {
    let scene = low_severity_scope_hold_scene(true);
    let executor = RecordingMergeExecutor::new();
    let review = FixedDecisionReview::new(Decision::Equivalent("Same change.".to_owned()));
    let dispatcher = RecordingDeltaReviewDispatcher::new();
    // The clean batch on `REPAIRED_HEAD` is this request's delta review.
    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .unwrap();
    let batch_id: String = scene
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM pr_review_batches WHERE cycle_root_id = ?1 AND target_sha = ?2",
            rusqlite::params![scene.candidate.work_item_id, REPAIRED_HEAD],
            |row| row.get(0),
        )
        .unwrap();
    scene
        .db
        .record_merge_intent_delta_review_batch(&intent.id, REPAIRED_HEAD, &batch_id)
        .unwrap();
    // Past the attempt backoff, so a repair review would run if not held.
    scene
        .db
        .connect()
        .unwrap()
        .execute("UPDATE merge_intent_review_attempts SET last_attempt = 0", [])
        .unwrap();

    settle_after_clean_probe_with_remediation_review(
        &scene.db,
        &NoopExecutionPublisher,
        &scene.candidate,
        &executor,
        &review,
        Some(&dispatcher),
        RemediationSettleOptions {
            settle: SettleOptions {
                delta_ai_review: true,
                ..Default::default()
            },
            remediation_diff_review: true,
        },
    )
    .await;

    assert_eq!(review.calls.load(Ordering::SeqCst), 0);
    assert!(dispatcher.dispatched().is_empty());
    assert!(executor.merges().is_empty());
    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .unwrap();
    assert_eq!(
        intent.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(intent.approved_head_sha.as_deref(), Some(APPROVED_HEAD));
    assert!(
        !scene
            .db
            .record_merge_intent_review(&intent.id, REPAIRED_HEAD, "Same change.")
            .unwrap(),
        "repair review record must respect unanswered scope hold"
    );
}

#[test]
fn scope_hold_veto_kill_switch_restores_approval_despite_unanswered_decision() {
    let scene = low_severity_scope_hold_scene(false);

    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
        .unwrap()
        .unwrap();
    assert_eq!(intent.approved_head_sha.as_deref(), Some(REPAIRED_HEAD));
    assert!(
        scene
            .db
            .merge_intent_has_clean_post_request_review_batch(&intent, REPAIRED_HEAD)
            .unwrap()
    );
    assert!(
        scene
            .db
            .record_merge_intent_remediation_batch_approved(&intent.id, REPAIRED_HEAD)
            .unwrap()
    );
    assert!(
        scene
            .db
            .record_merge_intent_review(&intent.id, REPAIRED_HEAD, "Same change.")
            .unwrap()
    );
}

#[test]
fn runtime_kill_switch_restores_unfiltered_verdict_materialization_without_restart() {
    let scene = ConflictRemediationScene::stage_with_findings(serde_json::json!([
        {
            "id": "C1",
            "severity": "high",
            "category": "architecture",
            "confidence": "high",
            "file": "tools/boss/engine/work-db/src/project_plans.rs",
            "location": "L88",
            "title": "Out-of-diff finding with kill switch off",
            "detail": "With flag off, reverts to minting an in-PR revision.",
            "sources": ["claude-1"]
        }
    ]));

    let flags_dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(FeatureFlagsStore::default_path(
        flags_dir.path(),
    )));
    flags.set(MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG, false).unwrap();
    let rem_diff = sample_conflict_remediation_diff();
    let experiments = ReviewVerdictExperiments::new(flags)
        .with_comment_poster(Arc::new(|_, _| Ok(())))
        .with_remediation_diff_observer(Arc::new(move |_, _, _| Ok(rem_diff.clone())));
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(REPAIRED_HEAD);

    apply_review_verdict_proposal_with(&scene.db, &scene.proposal_id, &checker, &|_| vec![], &experiments).unwrap();

    assert_eq!(
        scene
            .db
            .list_revisions(
                &scene.candidate.product_id,
                None,
                false,
                Some(&scene.candidate.work_item_id),
            )
            .unwrap()
            .len(),
        1
    );
    assert!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR_URL)
            .unwrap()
            .is_none()
    );
}
