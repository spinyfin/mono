//! Single-reviewer delta re-review spawn wiring: Light-tier Claude model
//! resolution, experiment-arm recording, prior-round findings loaded from
//! storage, delta-only scope + whole-PR duplication check, and direct
//! `boss propose review-verdict` submission.

use super::*;
use crate::feature_flags::{DELTA_REREVIEW_EXPERIMENT, ExperimentArm, ExperimentArmSet};
use crate::test_support::{create_test_product, insert_host_capability};
use crate::work::{
    FakePrStateChecker, PrOpenState, PreMergeTargetFreshness, ReviewBatchCreateInput, ReviewBatchDispatch,
    ReviewVerdictObservation, SubmitWorkerProposalInput,
};
use boss_protocol::{
    CreateChoreInput, CreateRevisionInput, ProposalKind, ReviewBatchMemberRole, ReviewBatchPhase, ReviewClassification,
    ReviewLanguageBucket, ReviewProfile, ReviewReportProposalPayload, ReviewVerdictProposalPayload, WorkItemPatch,
};
use tempfile::TempDir;

fn open_memory_db() -> (TempDir, WorkDb) {
    crate::test_support::open_db()
}

fn batch_classification() -> ReviewClassification {
    ReviewClassification::builder()
        .changed_files(vec!["tools/boss/engine/pr-review/src/brief.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Light)
        .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
        .additions(12)
        .deletions(3)
        .build()
}

#[tokio::test]
async fn solo_delta_batch_renders_delta_brief_with_prior_findings_and_light_tier_config() {
    let workspace = TempDir::new().unwrap();
    let (_db_dir, db) = open_memory_db();
    insert_host_capability(&db, "local", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Delta re-review target")
                .description("Implement feature X.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/3099";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Seed round 1 (two-leaf + supervisor) so storage holds structured prior findings.
    let r1_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-0")
        .classification(batch_classification())
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(3099)
        .pr_url(pr_url)
        .target_sha("sha-round-1")
        .build();
    let (r1_batch, r1_execs) = match db
        .create_pre_merge_review_batch(r1_input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected round 1 batch, got {other:?}"),
    };
    for exec in &r1_execs {
        let payload = ReviewReportProposalPayload {
            batch_id: r1_batch.id.clone(),
            target_sha: "sha-round-1".to_owned(),
            report: serde_json::json!({
                "batch_id": r1_batch.id,
                "pr_url": pr_url,
                "target_sha": "sha-round-1",
                "phase": "pre_merge",
                "summary": "Found null deref.",
                "coverage": {
                    "files_inspected": ["src/parser.rs"],
                    "files_omitted": [],
                    "limitations": [],
                },
                "findings": [{
                    "severity": "high",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/parser.rs",
                    "location": "fn parse, ~L88",
                    "title": "Unchecked slice index on empty input",
                    "problem": "parse() indexes bytes[0] without checking len.",
                    "impact": "Panics on empty input.",
                    "suggested_fix": "Check bytes.is_empty() before indexing.",
                    "static_evidence": "Direct index bytes[0] in fn parse.",
                    "needs_runtime_verification": false,
                }]
            }),
        };
        db.submit_worker_proposal_with_liveness(
            SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewReport,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: &format!("r1-report-{}", exec.id),
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();
    }
    let sup_exec = db
        .review_batch_members(&r1_batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|m| m.execution_id)
        .expect("round 1 supervisor execution");
    let r1_verdict = ReviewVerdictProposalPayload {
        batch_id: r1_batch.id.clone(),
        verdict: serde_json::json!({
            "batch_id": r1_batch.id,
            "pr_url": pr_url,
            "target_sha": "sha-round-1",
            "phase": "pre_merge",
            "summary": "Round 1 flagged unchecked slice index.",
            "revision_warranted": true,
            "findings": [{
                "id": "C1",
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": "src/parser.rs",
                "location": "fn parse, ~L88",
                "title": "Unchecked slice index on empty input",
                "detail": "parse() indexes bytes[0] without checking len.",
                "sources": ["claude-1", "codex-1"]
            }],
            "rejected": [],
            "contradictions": []
        }),
    };
    let r1_prop = db
        .submit_worker_proposal_with_liveness(
            SubmitWorkerProposalInput {
                execution_id: &sup_exec,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &serde_json::to_string(&r1_verdict).unwrap(),
                idempotency_key: "r1-verdict",
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();
    let inputs = db.review_verdict_comparison(&r1_prop.proposal.id).unwrap();
    let revision_id = db
        .apply_observed_review_verdict_proposal_reporting(
            &r1_prop.proposal.id,
            &FakePrStateChecker::always(PrOpenState::Open),
            ReviewVerdictObservation {
                head_observation_generation: db.pr_head_observation_generation(&inputs.cycle_root_id).unwrap(),
                inputs,
                freshness: Some(PreMergeTargetFreshness::Current),
                deletions: Some(Vec::new()),
                severity_gate_bar: Default::default(),
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap()
        .remediation_id
        .expect("round 1 minted revision");

    // Now create round 2 as a one-member delta batch.
    let r2_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-0")
        .classification(batch_classification())
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(3099)
        .pr_url(pr_url)
        .target_sha("sha-round-2")
        .legacy_task_id(revision_id)
        .single_reviewer_light(true)
        .build();
    let (r2_batch, r2_execs) = match db
        .create_pre_merge_review_batch(r2_input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected round 2 solo batch, got {other:?}"),
    };
    assert!(r2_batch.single_reviewer);
    assert_eq!(r2_execs.len(), 1);

    let mut arms = ExperimentArmSet::new();
    arms.insert(DELTA_REREVIEW_EXPERIMENT, ExperimentArm::Treatment);
    let root_work_item = db.get_work_item(&chore.id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "review-1",
        &r2_execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .experiment_arms(arms)
            .delta_diff_source(ScriptedDeltaDiffSource::new("ahead\t0", None, None))
            .build(),
    )
    .await
    .unwrap();

    assert_eq!(composed.spawn_config.driver, "claude");
    assert_eq!(composed.spawn_config.model, "sonnet");
    assert_eq!(composed.spawn_config.effort_level, Some(EffortLevel::Medium));
    assert_eq!(composed.spawn_config.effort_value, Some("high"));
    assert_eq!(
        composed.spawn_config.experiment_arms.as_deref(),
        Some(r#"{"delta_rereview":"treatment"}"#)
    );

    let prompt = &composed.prompt_text;
    assert!(prompt.contains("**Trust Bazel's caching.**"));
    assert!(
        prompt.contains("# Delta PR re-review"),
        "must render delta brief:\n{prompt}"
    );
    assert!(
        prompt.contains("Unchecked slice index on empty input"),
        "must carry prior round finding from storage:\n{prompt}"
    );
    assert!(
        prompt.contains("sha-round-1") && prompt.contains("sha-round-2"),
        "must reference prior and target SHAs for delta diff:\n{prompt}"
    );
    assert!(
        prompt.contains("propose review-verdict"),
        "solo delta reviewer must submit via review-verdict:\n{prompt}"
    );
    assert!(
        !prompt.contains("propose review-report"),
        "solo delta reviewer must not instruct review-report:\n{prompt}"
    );
    assert!(
        !prompt.contains("Do not scope your review to a diff-only view"),
        "delta brief must replace the whole-PR re-review instruction:\n{prompt}"
    );
    assert!(
        prompt.contains("Whole-PR duplication check"),
        "delta brief must keep one explicit whole-PR duplication check:\n{prompt}"
    );
    assert!(
        !prompt.contains("delta_rereview"),
        "prompt must not leak internal experiment names:\n{prompt}"
    );
}

#[tokio::test]
async fn standard_two_leaf_batch_still_renders_review_report_brief() {
    let workspace = TempDir::new().unwrap();
    let (_db_dir, db) = open_memory_db();
    insert_host_capability(&db, "local", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Control batch target")
                .description("Implement feature Y.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/3100";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(chore.id.clone())
                .description("Address control review.")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-0")
        .classification(batch_classification())
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(3100)
        .pr_url(pr_url)
        .target_sha("sha-control-r2")
        .legacy_task_id(revision.id)
        .build();
    let (_, execs) = match db
        .create_pre_merge_review_batch(input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected control batch, got {other:?}"),
    };
    let root_work_item = db.get_work_item(&chore.id).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "review-1",
        &execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
    )
    .await
    .unwrap();
    assert!(composed.prompt_text.contains("propose review-report"));
    assert!(!composed.prompt_text.contains("# Delta PR re-review"));
}

#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct ScriptedDeltaDiffSource {
    history_projection: &'static str,
    full_pr_diff: Option<String>,
    compare_diff: Option<String>,
    remediation_diff: Option<boss_engine_merge_intent_review::RemediationDiff>,
    #[builder(default)]
    pr_diff_calls: std::sync::atomic::AtomicUsize,
    #[builder(default)]
    compare_diff_calls: std::sync::atomic::AtomicUsize,
    #[builder(default)]
    remediation_diff_calls: std::sync::atomic::AtomicUsize,
}

impl ScriptedDeltaDiffSource {
    fn new(
        history_projection: &'static str,
        full_pr_diff: Option<&str>,
        compare_diff: Option<&str>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            history_projection,
            full_pr_diff: full_pr_diff.map(str::to_owned),
            compare_diff: compare_diff.map(str::to_owned),
            remediation_diff: None,
            pr_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            compare_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            remediation_diff_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn with_remediation_diff(
        history_projection: &'static str,
        full_pr_diff: Option<&str>,
        remediation_diff: boss_engine_merge_intent_review::RemediationDiff,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            history_projection,
            full_pr_diff: full_pr_diff.map(str::to_owned),
            compare_diff: None,
            remediation_diff: Some(remediation_diff),
            pr_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            compare_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            remediation_diff_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl DeltaDiffSource for ScriptedDeltaDiffSource {
    async fn fetch_delta_history(&self, _repo_slug: &str, _last_sha: &str, _target_sha: &str) -> DeltaHistory {
        classify_delta_history(self.history_projection)
    }

    async fn fetch_compare_diff(&self, _repo_slug: &str, _last_sha: &str, _target_sha: &str) -> Option<String> {
        self.compare_diff_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.compare_diff.clone()
    }

    async fn fetch_pr_diff(&self, _pr_url: &str) -> Option<String> {
        self.pr_diff_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.full_pr_diff.clone()
    }

    async fn fetch_remediation_diff(
        &self,
        _pr_url: &str,
        _approved_sha: &str,
        _target_sha: &str,
    ) -> Option<boss_engine_merge_intent_review::RemediationDiff> {
        self.remediation_diff_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.remediation_diff.clone()
    }
}

/// Seed a solo round-2 delta review batch with `review_cycle = 1` and
/// `last_reviewed_sha = "sha-round-1"`, ready for `compose_worker_spawn`.
fn seed_solo_round2_execution(db: &WorkDb, pr_number: i64) -> (WorkItem, WorkExecution) {
    insert_host_capability(db, "local", "driver=claude", "auto");
    let product = create_test_product(db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Rebased delta target")
                .description("Implement feature Z.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_cycle = 1, last_reviewed_sha = 'sha-round-1' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    let revision = db
        .fixture_revision(
            CreateRevisionInput::builder()
                .parent_task_id(chore.id.clone())
                .description("Address round 1 findings.")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let r2_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-0")
        .classification(batch_classification())
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(pr_number)
        .pr_url(pr_url)
        .target_sha("sha-round-2")
        .legacy_task_id(revision.id)
        .single_reviewer_light(true)
        .build();
    let (_, mut execs) = match db
        .create_pre_merge_review_batch(r2_input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected solo batch, got {other:?}"),
    };
    (db.get_work_item(&chore.id).unwrap(), execs.remove(0))
}

#[tokio::test]
async fn solo_delta_spawn_for_rebased_and_amended_heads_embeds_full_pr_diff_and_full_scope() {
    for (label, projection, pr_number) in [("rebased", "diverged\t0", 3101), ("amended", "behind\t0", 3102)] {
        let workspace = TempDir::new().unwrap();
        let (_db_dir, db) = open_memory_db();
        let (root_work_item, exec) = seed_solo_round2_execution(&db, pr_number);
        let source = ScriptedDeltaDiffSource::new(
            projection,
            Some("diff --git a/src/full.rs b/src/full.rs\n+full_pr_diff_marker();\n"),
            Some("diff --git a/src/old.rs b/src/old.rs\n+stale_compare_diff_marker();\n"),
        );
        let mut arms = ExperimentArmSet::new();
        arms.insert(DELTA_REREVIEW_EXPERIMENT, ExperimentArm::Treatment);
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &exec,
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .max_embed_diff_lines(500)
                .experiment_arms(arms)
                .delta_diff_source(source.clone())
                .build(),
        )
        .await
        .unwrap();

        assert_eq!(
            source.pr_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{label}: must fetch full PR diff"
        );
        assert_eq!(
            source.compare_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{label}: must not fetch old-head compare diff"
        );
        assert_eq!(
            composed.applications.get(DELTA_REREVIEW_EXPERIMENT),
            Some(&crate::work::TreatmentApplication::not_applied(
                "retired_adopted_unconditionally"
            ))
        );
        let prompt = &composed.prompt_text;
        assert!(prompt.contains("+full_pr_diff_marker();"), "{label}:\n{prompt}");
        assert!(!prompt.contains("+stale_compare_diff_marker();"), "{label}:\n{prompt}");
        assert!(
            prompt.contains("## Full PR diff (history rewritten)"),
            "{label}:\n{prompt}"
        );
        assert!(
            prompt.contains("## Full-PR re-review scope (history rewritten)"),
            "{label}:\n{prompt}"
        );
        assert!(
            prompt.contains("out of scope: do not raise findings against upstream code"),
            "{label}:\n{prompt}"
        );
        for forbidden in [
            "review **only the delta**",
            "## Delta-only review scope",
            "Review only the delta",
            "scoped strictly to the delta",
            "## Delta review rubric",
        ] {
            assert!(
                !prompt.contains(forbidden),
                "{label}: rewritten prompt must not contain {forbidden:?}:\n{prompt}"
            );
        }
    }
}

#[tokio::test]
async fn solo_delta_spawn_for_linear_head_embeds_compare_diff_and_delta_scope() {
    let workspace = TempDir::new().unwrap();
    let (_db_dir, db) = open_memory_db();
    let (root_work_item, exec) = seed_solo_round2_execution(&db, 3103);
    let source = ScriptedDeltaDiffSource::new(
        "ahead\t0",
        Some("diff --git a/src/full.rs b/src/full.rs\n+full_pr_diff_marker();\n"),
        Some("diff --git a/src/delta.rs b/src/delta.rs\n+linear_compare_diff_marker();\n"),
    );
    let composed = compose_worker_spawn(
        &db,
        "review-1",
        &exec,
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .delta_diff_source(source.clone())
            .build(),
    )
    .await
    .unwrap();

    assert_eq!(source.compare_diff_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(source.pr_diff_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let prompt = &composed.prompt_text;
    assert!(prompt.contains("+linear_compare_diff_marker();"), "{prompt}");
    assert!(!prompt.contains("+full_pr_diff_marker();"), "{prompt}");
    assert!(prompt.contains("## Delta diff"), "{prompt}");
    assert!(prompt.contains("## Delta-only review scope"), "{prompt}");
}

#[tokio::test]
async fn solo_delta_spawn_for_rewritten_head_handles_oversized_and_unfetchable_diffs() {
    for (label, diff, cap, pr_number) in [
        ("oversized", Some("line1\nline2\nline3\nline4\n"), 2u64, 3104),
        ("unfetchable", None, 500u64, 3105),
    ] {
        let workspace = TempDir::new().unwrap();
        let (_db_dir, db) = open_memory_db();
        let (root_work_item, exec) = seed_solo_round2_execution(&db, pr_number);
        let source = ScriptedDeltaDiffSource::new("diverged\t0", diff, Some("+never_used();\n"));
        let composed = compose_worker_spawn(
            &db,
            "review-1",
            &exec,
            &root_work_item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .max_embed_diff_lines(cap)
                .delta_diff_source(source.clone())
                .build(),
        )
        .await
        .unwrap();

        let prompt = &composed.prompt_text;
        assert!(
            !prompt.contains("## Full PR diff (history rewritten)"),
            "{label}:\n{prompt}"
        );
        assert!(
            !prompt.contains("compare/sha-round-1...sha-round-2"),
            "{label}:\n{prompt}"
        );
        assert!(
            prompt.contains(&format!("gh pr diff {pr_number} --repo spinyfin/mono")),
            "{label}:\n{prompt}"
        );
        assert!(
            prompt.contains("## Full-PR re-review scope (history rewritten)"),
            "{label}:\n{prompt}"
        );
        assert!(!prompt.contains("## Delta-only review scope"), "{label}:\n{prompt}");
    }
}

#[tokio::test]
async fn conflict_fix_under_standing_merge_request_scopes_review_prompts_to_remediation_diff() {
    let workspace = TempDir::new().unwrap();
    let (_db_dir, db) = open_memory_db();
    insert_host_capability(&db, "local", "driver=claude", "auto");
    let product = create_test_product(&db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Design completion gate")
                .description("Gate execution admission on project plan.")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/4785";
    let approved_head = "a217816baf000000000000000000000000000000";
    let repaired_head = "0530cd35ff000000000000000000000000000000";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Round 1 pre-approval review recorded a below-bar finding on unrelated PR content.
    let r1_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-before")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec![
                    "tools/boss/engine/work-db/src/project_plans.rs".to_owned(),
                    "tools/boss/engine/completion/src/pr_transition.rs".to_owned(),
                    "tools/boss/engine/core/src/conflict.rs".to_owned(),
                ])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Light)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(40)
                .deletions(10)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(4785)
        .pr_url(pr_url)
        .target_sha(approved_head)
        .build();
    let (r1_batch, r1_execs) = match db
        .create_pre_merge_review_batch(r1_input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected round 1 batch, got {other:?}"),
    };
    for exec in &r1_execs {
        let report_payload = ReviewReportProposalPayload {
            batch_id: r1_batch.id.clone(),
            target_sha: approved_head.to_owned(),
            report: serde_json::json!({
                "batch_id": r1_batch.id,
                "pr_url": pr_url,
                "target_sha": approved_head,
                "phase": "pre_merge",
                "summary": "One low-severity note.",
                "coverage": {
                    "files_inspected": ["tools/boss/engine/completion/src/pr_transition.rs"],
                    "files_omitted": [],
                    "limitations": [],
                },
                "findings": [{
                    "severity": "high",
                    "category": "architecture",
                    "confidence": "high",
                    "file": "tools/boss/engine/completion/src/pr_transition.rs",
                    "location": "L112",
                    "title": "Review batch ordering note",
                    "problem": "Pre-approval note on pr_transition.rs.",
                    "impact": "Minor ordering note.",
                    "suggested_fix": "Reorder check.",
                    "static_evidence": "L112",
                    "needs_runtime_verification": false,
                }]
            }),
        };
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &exec.id,
            work_item_id: &chore.id,
            kind: ProposalKind::ReviewReport,
            payload_json: &serde_json::to_string(&report_payload).unwrap(),
            idempotency_key: &format!("r1-report-{}", exec.id),
        })
        .unwrap()
        .unwrap();
    }
    let r1_sup_exec = db
        .review_batch_members(&r1_batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|m| m.execution_id)
        .expect("round 1 supervisor execution");
    let r1_verdict = ReviewVerdictProposalPayload {
        batch_id: r1_batch.id.clone(),
        verdict: serde_json::json!({
            "batch_id": r1_batch.id,
            "pr_url": pr_url,
            "target_sha": approved_head,
            "phase": "pre_merge",
            "summary": "Prior round finding on pr_transition.rs.",
            "revision_warranted": true,
            "findings": [{
                "id": "C1",
                "severity": "high",
                "category": "architecture",
                "confidence": "high",
                "file": "tools/boss/engine/completion/src/pr_transition.rs",
                "location": "L112",
                "title": "Review batch ordering note",
                "detail": "Pre-approval note on pr_transition.rs.",
                "sources": ["claude-1", "codex-1"]
            }],
            "rejected": [],
            "contradictions": []
        }),
    };
    let r1_prop = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &r1_sup_exec,
            work_item_id: &chore.id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &serde_json::to_string(&r1_verdict).unwrap(),
            idempotency_key: "r1-verdict",
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        r1_prop.proposal.state,
        boss_protocol::ProposalState::Proposed,
        "{:?}",
        r1_prop.proposal.decision_reason
    );
    let inputs = db.review_verdict_comparison(&r1_prop.proposal.id).unwrap();
    let r1_revision_id = db
        .apply_observed_review_verdict_proposal(
            &r1_prop.proposal.id,
            &FakePrStateChecker::always(PrOpenState::Open).with_head_sha(approved_head),
            ReviewVerdictObservation {
                head_observation_generation: db.pr_head_observation_generation(&inputs.cycle_root_id).unwrap(),
                inputs,
                freshness: Some(PreMergeTargetFreshness::Current),
                deletions: Some(Vec::new()),
                severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap()
        .expect("round 1 minted revision");
    db.update_work_item(
        &r1_revision_id,
        WorkItemPatch {
            status: Some("done".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Owner requests merge at `approved_head`, then merge flow resolves a conflict with `main`
    // (rewriting history) and pushes `repaired_head`.
    db.record_merge_intent(&chore.id, pr_url, Some(approved_head)).unwrap();
    let conflict = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 4785,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base-after".to_owned()),
            head_sha_before: Some(approved_head.to_owned()),
        })
        .unwrap()
        .unwrap();
    db.mark_conflict_resolution_succeeded(&conflict.id, Some(repaired_head))
        .unwrap();

    let remediation_diff = boss_engine_merge_intent_review::RemediationDiff {
        approved_head: approved_head.to_owned(),
        repaired_head: repaired_head.to_owned(),
        approved_merge_base: "base-before".to_owned(),
        repaired_merge_base: "base-after".to_owned(),
        changed_files: vec!["tools/boss/engine/core/src/conflict.rs".to_owned()],
        files: vec![boss_engine_merge_intent_review::RemediationFileScope {
            path: "tools/boss/engine/core/src/conflict.rs".to_owned(),
            previous_path: None,
            whole_file: false,
            changed_spans: vec![boss_engine_merge_intent_review::ChangedLineSpan { start: 40, end: 48 }],
        }],
        unified_diff: "diff --git a/tools/boss/engine/core/src/conflict.rs b/tools/boss/engine/core/src/conflict.rs\n--- a/tools/boss/engine/core/src/conflict.rs\n+++ b/tools/boss/engine/core/src/conflict.rs\n@@ -40,3 +40,4 @@\n context();\n+reconciled_conflict_resolution_only();\n tail();\n".to_owned(),
        approved_hunks_reference: "@@ -40,3 +40,4 @@\n context();\n+original_approved_call();\n tail();".to_owned(),
    };
    let full_pr_diff = "diff --git a/tools/boss/engine/work-db/src/project_plans.rs b/tools/boss/engine/work-db/src/project_plans.rs\n+unrelated_project_plans_full_pr_hunk();\n";

    // 1. Solo delta re-review batch spawned by moved-head / revision completion (`reason = NULL`).
    let solo_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-after")
        .classification(batch_classification())
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(4785)
        .pr_url(pr_url)
        .target_sha(repaired_head)
        .single_reviewer_light(true)
        .build();
    let (_, solo_execs) = match db
        .create_pre_merge_review_batch(solo_input, "git@github.com:spinyfin/mono.git")
        .unwrap()
    {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected solo batch, got {other:?}"),
    };
    let source =
        ScriptedDeltaDiffSource::with_remediation_diff("diverged\t0", Some(full_pr_diff), remediation_diff.clone());
    let root_work_item = db.get_work_item(&chore.id).unwrap();
    let solo_composed = compose_worker_spawn(
        &db,
        "review-1",
        &solo_execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .delta_diff_source(source.clone())
            .build(),
    )
    .await
    .unwrap();

    assert_eq!(
        source.remediation_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        source.pr_diff_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "must not fall back to full PR diff when conflict resolution rewrote history"
    );
    let solo_prompt = &solo_composed.prompt_text;
    assert!(
        solo_prompt.contains("# Automatic merge-remediation diff review"),
        "{solo_prompt}"
    );
    assert!(
        solo_prompt.contains("+reconciled_conflict_resolution_only();"),
        "{solo_prompt}"
    );
    assert!(
        solo_prompt.contains("+original_approved_call();"),
        "must show replaced approved hunk as reference:\n{solo_prompt}"
    );
    assert!(
        !solo_prompt.contains("+unrelated_project_plans_full_pr_hunk();"),
        "must exclude unrelated PR diff:\n{solo_prompt}"
    );
    assert!(
        !solo_prompt.contains("Review batch ordering note"),
        "must not inject pre-approval prior-round findings for re-verification:\n{solo_prompt}"
    );
    assert!(
        !solo_prompt.contains("## Full-PR re-review scope (history rewritten)"),
        "{solo_prompt}"
    );

    // Runtime kill switch `merge_intent_remediation_diff_review = false` restores rewritten-history full-PR fallback.
    let flags_dir = TempDir::new().unwrap();
    let flags = std::sync::Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        crate::feature_flags::FeatureFlagsStore::default_path(flags_dir.path()),
    ));
    flags
        .set(crate::feature_flags::MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG, false)
        .unwrap();
    let flag_off_composed = compose_worker_spawn(
        &db,
        "review-1",
        &solo_execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .feature_flags(flags)
            .delta_diff_source(source.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(
        flag_off_composed
            .prompt_text
            .contains("## Full-PR re-review scope (history rewritten)"),
        "{}",
        flag_off_composed.prompt_text
    );
    assert!(
        flag_off_composed
            .prompt_text
            .contains("+unrelated_project_plans_full_pr_hunk();"),
        "{}",
        flag_off_composed.prompt_text
    );

    // 2. Two-reviewer batch leaf and supervisor (`single_reviewer_light = false`) also enforce the hard boundary.
    let pair_repaired_head = "9988776655000000000000000000000000000000";
    let conflict2 = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: pr_url.to_owned(),
            pr_number: 4785,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base-after-2".to_owned()),
            head_sha_before: Some(repaired_head.to_owned()),
        })
        .unwrap()
        .unwrap();
    db.mark_conflict_resolution_succeeded(&conflict2.id, Some(pair_repaired_head))
        .unwrap();
    let mut pair_rem_diff = remediation_diff;
    pair_rem_diff.repaired_head = pair_repaired_head.to_owned();
    let pair_source = ScriptedDeltaDiffSource::with_remediation_diff("diverged\t0", Some(full_pr_diff), pair_rem_diff);
    let pair_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-after-2")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec![
                    "tools/boss/engine/work-db/src/project_plans.rs".to_owned(),
                    "tools/boss/engine/core/src/conflict.rs".to_owned(),
                ])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(50)
                .deletions(12)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(4785)
        .pr_url(pr_url)
        .target_sha(pair_repaired_head)
        .single_reviewer_light(false)
        .build();
    let (pair_batch, pair_execs) = match db.request_delta_review_batch_for_pool(pair_input, 16).unwrap() {
        ReviewBatchDispatch::Created { batch, executions } => (batch, executions),
        other => panic!("expected 2-reviewer delta batch, got {other:?}"),
    };
    let leaf_composed = compose_worker_spawn(
        &db,
        "review-1",
        &pair_execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .delta_diff_source(pair_source.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(
        leaf_composed
            .prompt_text
            .contains("## Automatic merge-remediation diff scope — HARD BOUNDARY"),
        "{}",
        leaf_composed.prompt_text
    );
    assert!(
        leaf_composed
            .prompt_text
            .contains("+reconciled_conflict_resolution_only();"),
        "{}",
        leaf_composed.prompt_text
    );
    assert!(
        !leaf_composed
            .prompt_text
            .contains("+unrelated_project_plans_full_pr_hunk();"),
        "{}",
        leaf_composed.prompt_text
    );

    for exec in &pair_execs {
        let payload = ReviewReportProposalPayload {
            batch_id: pair_batch.id.clone(),
            target_sha: pair_repaired_head.to_owned(),
            report: serde_json::json!({
                "batch_id": pair_batch.id,
                "pr_url": pr_url,
                "target_sha": pair_repaired_head,
                "phase": "pre_merge",
                "summary": "Clean conflict fix.",
                "coverage": {
                    "files_inspected": ["tools/boss/engine/core/src/conflict.rs"],
                    "files_omitted": [],
                    "limitations": [],
                },
                "findings": []
            }),
        };
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &exec.id,
            work_item_id: &chore.id,
            kind: ProposalKind::ReviewReport,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: &format!("pair-report-{}", exec.id),
        })
        .unwrap()
        .unwrap();
    }
    let sup_exec_id = db
        .review_batch_members(&pair_batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|m| m.execution_id)
        .expect("pair supervisor execution");
    let sup_exec = db.get_execution(&sup_exec_id).unwrap();
    let sup_composed = compose_worker_spawn(
        &db,
        "review-1",
        &sup_exec,
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .delta_diff_source(pair_source.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(
        sup_composed
            .prompt_text
            .contains("## Automatic merge-remediation consolidation scope — HARD BOUNDARY"),
        "{}",
        sup_composed.prompt_text
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET explicit = 1 WHERE id = ?1",
            [&pair_batch.id],
        )
        .unwrap();
    let rem_calls_before_explicit = pair_source
        .remediation_diff_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    let explicit_composed = compose_worker_spawn(
        &db,
        "review-1",
        &pair_execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .delta_diff_source(pair_source.clone())
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        pair_source
            .remediation_diff_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        rem_calls_before_explicit,
        "explicit review batches must bypass remediation diff scoping"
    );
    assert!(
        !explicit_composed
            .prompt_text
            .contains("Automatic merge-remediation diff scope")
    );
    assert!(
        !explicit_composed
            .prompt_text
            .contains("+reconciled_conflict_resolution_only();")
    );
}

#[tokio::test]
async fn broken_main_exception_block_renders_when_remediation_diff_review_is_off() {
    use boss_work_db_test_support::WorkDbTestCreators;
    let dir = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let db = WorkDb::open(dir.path().join("work.db")).unwrap();
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/acme/mono")
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/acme/mono/pull/5999";
    let approved_head = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
    let repaired_head = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Broken main exception test")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some(TaskStatus::InReview.as_str().to_owned()),
            pr_url: Some(pr_url.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let intent = db.record_merge_intent(&chore.id, pr_url, Some(approved_head)).unwrap();
    db.record_broken_main_test_exception_awaiting_review(
        &boss_work_db::RecordBrokenMainException::builder()
            .intent_id(&intent.id)
            .approved_head_sha(approved_head)
            .head_sha(repaired_head)
            .out_of_scope_files(vec!["tools/boss/engine/other/src/lib.rs".to_owned()])
            .tests(vec!["//tools/boss/engine/other:other_test".to_owned()])
            .evidence(vec![
                boss_work_db::BrokenMainEvidence::builder()
                    .target("//tools/boss/engine/other:other_test")
                    .source(boss_work_db::BrokenMainEvidenceSource::MainBuild)
                    .summary("failed on main build `eeee555`")
                    .build(),
            ])
            .build(),
    )
    .unwrap();

    let pair_input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-1")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["tools/boss/engine/other/src/lib.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(5999)
        .pr_url(pr_url.to_owned())
        .target_sha(repaired_head.to_owned())
        .single_reviewer_light(false)
        .build();
    let dispatch = db.request_delta_review_batch_for_pool(pair_input, 2).unwrap();
    let execs = match dispatch {
        ReviewBatchDispatch::Created { executions, .. } => executions,
        other => panic!("expected created batch, got {other:?}"),
    };
    let root_work_item = db.get_work_item(&chore.id).unwrap();
    let flags_dir = TempDir::new().unwrap();
    let flags = std::sync::Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        crate::feature_flags::FeatureFlagsStore::default_path(flags_dir.path()),
    ));
    flags
        .set(crate::feature_flags::MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG, false)
        .unwrap();
    let composed = compose_worker_spawn(
        &db,
        "review-1",
        &execs[0],
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .feature_flags(flags.clone())
            .build(),
    )
    .await
    .unwrap();
    assert!(
        !composed.prompt_text.contains("HARD BOUNDARY"),
        "{}",
        composed.prompt_text
    );
    assert!(
        !composed.prompt_text.contains("embedded diff and file list are scoped"),
        "{}",
        composed.prompt_text
    );
    assert!(
        composed
            .prompt_text
            .contains("## Broken-main test-fix exception check — REQUIRED"),
        "exception block must render even when merge_intent_remediation_diff_review is off:\n{}",
        composed.prompt_text
    );
    assert!(
        composed.prompt_text.contains("//tools/boss/engine/other:other_test"),
        "{}",
        composed.prompt_text
    );
    assert!(
        composed.prompt_text.contains("tools/boss/engine/other/src/lib.rs"),
        "{}",
        composed.prompt_text
    );
    assert!(
        composed
            .prompt_text
            .contains("do **not** add `broken_main_test_fix_approved`"),
        "leaf prompt must use ReviewerReport output instruction:\n{}",
        composed.prompt_text
    );
    let batch_id = db
        .review_batch_member_for_execution(&execs[0].id)
        .unwrap()
        .unwrap()
        .batch_id;
    for exec in &execs {
        let payload = ReviewReportProposalPayload {
            batch_id: batch_id.clone(),
            target_sha: repaired_head.to_owned(),
            report: serde_json::json!({
                "batch_id": batch_id, "pr_url": pr_url, "target_sha": repaired_head,
                "phase": "pre_merge", "summary": "Only repairs the broken-main test.",
                "coverage": { "files_inspected": ["tools/boss/engine/other/src/lib.rs"], "files_omitted": [], "limitations": [] },
                "findings": []
            }),
        };
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &exec.id,
            work_item_id: &chore.id,
            kind: ProposalKind::ReviewReport,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: &format!("unscoped-report-{}", exec.id),
        })
        .unwrap()
        .unwrap();
    }
    let supervisor = db
        .review_batch_members(&batch_id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .and_then(|m| m.execution_id)
        .expect("supervisor execution");
    let supervisor = db.get_execution(&supervisor).unwrap();
    let composed = compose_worker_spawn(
        &db,
        "review-1",
        &supervisor,
        &root_work_item,
        workspace.path(),
        None,
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .max_embed_diff_lines(500)
            .feature_flags(flags)
            .build(),
    )
    .await
    .unwrap();
    assert!(
        composed
            .prompt_text
            .contains("## Broken-main test-fix exception check — REQUIRED"),
        "{}",
        composed.prompt_text
    );
    assert!(
        composed.prompt_text.contains("broken_main_test_fix_approved"),
        "{}",
        composed.prompt_text
    );
    assert!(
        !composed.prompt_text.contains("HARD BOUNDARY"),
        "{}",
        composed.prompt_text
    );
}
