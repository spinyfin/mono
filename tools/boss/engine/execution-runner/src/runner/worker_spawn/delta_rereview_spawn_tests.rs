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
use boss_work_db_test_support::WorkDbFixtures as _;
use tempfile::TempDir;

fn open_memory_db() -> WorkDb {
    WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap()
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
    let db = open_memory_db();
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
    let db = open_memory_db();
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

#[derive(Debug)]
struct ScriptedDeltaDiffSource {
    history_projection: &'static str,
    full_pr_diff: Option<String>,
    compare_diff: Option<String>,
    pr_diff_calls: std::sync::atomic::AtomicUsize,
    compare_diff_calls: std::sync::atomic::AtomicUsize,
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
            pr_diff_calls: std::sync::atomic::AtomicUsize::new(0),
            compare_diff_calls: std::sync::atomic::AtomicUsize::new(0),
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
        let db = open_memory_db();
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
    let db = open_memory_db();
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
        let db = open_memory_db();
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
