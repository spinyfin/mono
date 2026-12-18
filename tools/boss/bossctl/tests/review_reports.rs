//! End-to-end CLI tests for `bossctl review batches --reports`,
//! `bossctl review live-batches --reports`, and `bossctl review report <id>`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use boss_engine::work::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, ReviewBatchCreateInput,
    ReviewBatchMemberCreateInput, SubmitWorkerProposalInput, WorkDb,
};
use boss_protocol::{
    ProposalKind, ProposalState, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase,
    ReviewClassification, ReviewLanguageBucket, ReviewProfile,
};
use boss_work_db_fixtures::WorkDbFixtures;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bossctl-review-reports-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_bossctl(args: &[&str]) -> Output {
    let bin = std::env::var("BOSSCTL_TEST_BINARY").expect("BOSSCTL_TEST_BINARY must be set");
    Command::new(bin).args(args).output().unwrap()
}

fn sample_classification() -> ReviewClassification {
    ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned(), "src/review.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Light)
        .subsystem_buckets(vec!["tools/boss".to_owned()])
        .additions(40)
        .deletions(5)
        .build()
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct PartialBatchFixture {
    _scratch: ScratchDir,
    state_root: PathBuf,
    work_item_id: String,
    batch_id: String,
    reported_member_id: String,
    pending_member_id: String,
    report_proposal_id: String,
    blocked_proposal_id: String,
    stored_report: serde_json::Value,
}

fn seed_partial_batch(label: &str) -> PartialBatchFixture {
    let scratch = ScratchDir::new(label);
    let state_root = scratch.path().to_path_buf();
    let db = WorkDb::open(state_root.join("state.db")).unwrap();

    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Review Reports Test")
                .repo_remote_url("https://github.com/org/repo")
                .build(),
        )
        .unwrap();
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Test chore")
                .autostart(false)
                .build(),
        )
        .unwrap();

    let codex_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let claude_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    let (batch, members) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(chore.id.clone())
                .base_sha("base_sha_1")
                .classification(sample_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(77)
                .pr_url("https://github.com/org/repo/pull/77")
                .target_sha("head_sha_77")
                .build(),
            &[
                ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("high")
                    .requested_driver("claude")
                    .resolved_model("claude-opus-4-6")
                    .role(ReviewBatchMemberRole::ClaudeReviewer)
                    .status(ReviewBatchMemberStatus::Pending)
                    .execution_id(claude_exec.id.clone())
                    .build(),
                ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("high")
                    .requested_driver("codex")
                    .resolved_model("gpt-5.4")
                    .role(ReviewBatchMemberRole::CodexReviewer)
                    .status(ReviewBatchMemberStatus::Running)
                    .execution_id(codex_exec.id.clone())
                    .build(),
            ],
        )
        .unwrap();

    let pending_member = members
        .iter()
        .find(|m| m.role == ReviewBatchMemberRole::ClaudeReviewer)
        .unwrap();
    let reported_member = members
        .iter()
        .find(|m| m.role == ReviewBatchMemberRole::CodexReviewer)
        .unwrap();

    let payload_json = serde_json::json!({
        "batch_id": batch.id,
        "target_sha": "head_sha_77",
        "report": {
            "batch_id": batch.id,
            "pr_url": "https://github.com/org/repo/pull/77",
            "target_sha": "head_sha_77",
            "phase": "pre_merge",
            "summary": "Found one bounds bug in slice indexing.",
            "coverage": {
                "files_inspected": ["src/lib.rs", "src/review.rs"],
                "files_omitted": ["generated/schema.rs"],
                "limitations": ["Static inspection only; tests were not run."]
            },
            "findings": [{
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": "src/lib.rs",
                "location": "42",
                "title": "Off-by-one slice index",
                "problem": "Indexes items[len] instead of items[len - 1].",
                "impact": "Panics at runtime on non-empty input.",
                "suggested_fix": "Use items.last().",
                "static_evidence": "src/lib.rs line 42 indexes items[items.len()].",
                "needs_runtime_verification": true
            }]
        }
    })
    .to_string();

    let outcome = db
        .submit_worker_proposal_with_liveness(
            SubmitWorkerProposalInput {
                execution_id: &codex_exec.id,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewReport,
                payload_json: &payload_json,
                idempotency_key: "partial-batch-report-1",
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let report_proposal_id = outcome.proposal.id.clone();
    let stored_payload: serde_json::Value = serde_json::from_str(&outcome.proposal.payload_json).unwrap();
    let stored_report = stored_payload["report"].clone();

    // Seed a non-review-report proposal so error handling on wrong proposal kinds is exercised.
    let blocked = db
        .submit_worker_proposal_with_liveness(
            SubmitWorkerProposalInput {
                execution_id: &claude_exec.id,
                work_item_id: &chore.id,
                kind: ProposalKind::Blocked,
                payload_json: r#"{"reason":"waiting on external credential"}"#,
                idempotency_key: "partial-batch-blocked-1",
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();

    PartialBatchFixture::builder()
        .scratch(scratch)
        .state_root(state_root)
        .work_item_id(chore.id)
        .batch_id(batch.id)
        .reported_member_id(reported_member.id.clone())
        .pending_member_id(pending_member.id.clone())
        .report_proposal_id(report_proposal_id)
        .blocked_proposal_id(blocked.proposal.id)
        .stored_report(stored_report)
        .build()
}

#[test]
fn review_batches_and_live_batches_with_reports_handle_partial_batches() {
    let fixture = seed_partial_batch("partial");
    let state_root = fixture.state_root.to_str().unwrap();

    // Default `review batches --json` (without `--reports`) keeps member objects unchanged.
    let default_json_out = run_bossctl(&[
        "--json",
        "review",
        "batches",
        &fixture.work_item_id,
        "--state-root",
        state_root,
    ]);
    assert!(
        default_json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&default_json_out.stderr)
    );
    let default_json: serde_json::Value = serde_json::from_slice(&default_json_out.stdout).unwrap();
    let default_members = default_json["batches"][0]["members"].as_array().unwrap();
    assert_eq!(default_members.len(), 2);
    for member in default_members {
        assert!(member.get("report").is_none(), "unexpected report key: {member}");
    }

    // `review batches --reports` (human): renders reported member's findings & coverage while pending sibling stays clean.
    let human_out = run_bossctl(&[
        "review",
        "batches",
        &fixture.work_item_id,
        "--reports",
        "--state-root",
        state_root,
    ]);
    assert!(
        human_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let stdout = String::from_utf8(human_out.stdout).unwrap();
    assert!(stdout.contains("[pre_merge/collecting]"), "{stdout}");
    assert!(
        stdout.contains(&format!("id={}", fixture.reported_member_id)),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("id={}", fixture.pending_member_id)),
        "{stdout}"
    );
    assert!(
        stdout.contains("summary: Found one bounds bug in slice indexing."),
        "{stdout}"
    );
    assert!(
        stdout.contains("files inspected (2): src/lib.rs, src/review.rs"),
        "{stdout}"
    );
    assert!(stdout.contains("files omitted (1): generated/schema.rs"), "{stdout}");
    assert!(
        stdout.contains("Static inspection only; tests were not run."),
        "{stdout}"
    );
    assert!(
        stdout.contains("[high/correctness, confidence=high] codex-1 src/lib.rs:42 — Off-by-one slice index"),
        "{stdout}"
    );
    assert!(
        stdout.contains("problem:       Indexes items[len] instead of items[len - 1]."),
        "{stdout}"
    );
    assert!(stdout.contains("runtime check: required"), "{stdout}");
    assert!(stdout.contains("report=(none)"), "{stdout}");

    // `review batches --reports --json`: emits the stored report verbatim on the reported member and `null` on pending.
    let json_out = run_bossctl(&[
        "--json",
        "review",
        "batches",
        &fixture.work_item_id,
        "--reports",
        "--state-root",
        state_root,
    ]);
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let members = parsed["batches"][0]["members"].as_array().unwrap();
    let codex = members.iter().find(|m| m["role"] == "codex_reviewer").unwrap();
    let claude = members.iter().find(|m| m["role"] == "claude_reviewer").unwrap();
    assert_eq!(codex["report"], fixture.stored_report);
    assert!(
        claude["report"].is_null(),
        "pending member report must be null: {claude}"
    );

    // `review live-batches --reports --json` also exposes the partial collecting batch's member report.
    let live_out = run_bossctl(&[
        "--json",
        "review",
        "live-batches",
        "--reports",
        "--state-root",
        state_root,
    ]);
    assert!(
        live_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_json: serde_json::Value = serde_json::from_slice(&live_out.stdout).unwrap();
    let live_batch = live_json["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == fixture.batch_id)
        .expect("live batch present");
    let live_codex = live_batch["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "codex_reviewer")
        .unwrap();
    assert_eq!(live_codex["report"], fixture.stored_report);
}

#[test]
fn review_report_resolves_proposal_id_and_member_id_and_emits_verbatim_json() {
    let fixture = seed_partial_batch("direct-lookup");
    let state_root = fixture.state_root.to_str().unwrap();

    for lookup_id in [&fixture.report_proposal_id, &fixture.reported_member_id] {
        let human_out = run_bossctl(&["review", "report", lookup_id, "--state-root", state_root]);
        assert!(
            human_out.status.success(),
            "lookup {lookup_id} failed; stderr: {}",
            String::from_utf8_lossy(&human_out.stderr)
        );
        let stdout = String::from_utf8(human_out.stdout).unwrap();
        assert!(
            stdout.contains(&format!(
                "report {} (batch {}, pre_merge, head head_sha_77)",
                fixture.report_proposal_id, fixture.batch_id
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "member:  {} [codex_reviewer] attempt=1 status=reported model=gpt-5.4",
                fixture.reported_member_id
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains("summary: Found one bounds bug in slice indexing."),
            "{stdout}"
        );
        assert!(
            stdout.contains("[high/correctness, confidence=high] codex-1 src/lib.rs:42 — Off-by-one slice index"),
            "{stdout}"
        );

        let json_out = run_bossctl(&["--json", "review", "report", lookup_id, "--state-root", state_root]);
        assert!(
            json_out.status.success(),
            "json lookup {lookup_id} failed; stderr: {}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert_eq!(parsed, fixture.stored_report);
    }
}

#[test]
fn review_report_and_batches_handle_completed_batch_with_empty_findings() {
    let scratch = ScratchDir::new("empty-findings");
    let state_root = scratch.path().to_path_buf();
    let db = WorkDb::open(state_root.join("state.db")).unwrap();

    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Empty Findings Test")
                .repo_remote_url("https://github.com/org/repo")
                .build(),
        )
        .unwrap();
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Clean chore")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let (batch, members) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(chore.id.clone())
                .base_sha("base_clean")
                .classification(sample_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(88)
                .pr_url("https://github.com/org/repo/pull/88")
                .target_sha("head_clean")
                .build(),
            &[ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("low")
                .requested_driver("claude")
                .resolved_model("claude-sonnet-4-6")
                .role(ReviewBatchMemberRole::ClaudeReviewer)
                .status(ReviewBatchMemberStatus::Running)
                .execution_id(exec.id.clone())
                .build()],
        )
        .unwrap();

    let payload_json = serde_json::json!({
        "batch_id": batch.id,
        "target_sha": "head_clean",
        "report": {
            "batch_id": batch.id,
            "pr_url": "https://github.com/org/repo/pull/88",
            "target_sha": "head_clean",
            "phase": "pre_merge",
            "summary": "No defects found.",
            "coverage": {
                "files_inspected": ["src/lib.rs"],
                "files_omitted": [],
                "limitations": []
            },
            "findings": []
        }
    })
    .to_string();

    let outcome = db
        .submit_worker_proposal_with_liveness(
            SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &chore.id,
                kind: ProposalKind::ReviewReport,
                payload_json: &payload_json,
                idempotency_key: "empty-findings-report-1",
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let proposal_id = outcome.proposal.id;
    let stored_payload: serde_json::Value = serde_json::from_str(&outcome.proposal.payload_json).unwrap();
    let stored_report = stored_payload["report"].clone();

    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'completed', completed_at = '2026-12-04T00:00:00Z' WHERE id = ?1",
            [batch.id.as_str()],
        )
        .unwrap();
    drop(db);

    let state_root_str = state_root.to_str().unwrap();

    // `review batches --reports` on completed batch with empty findings.
    let batches_out = run_bossctl(&[
        "review",
        "batches",
        &chore.id,
        "--reports",
        "--state-root",
        state_root_str,
    ]);
    assert!(
        batches_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&batches_out.stderr)
    );
    let batches_stdout = String::from_utf8(batches_out.stdout).unwrap();
    assert!(batches_stdout.contains("[pre_merge/completed]"), "{batches_stdout}");
    assert!(
        batches_stdout.contains("summary: No defects found."),
        "{batches_stdout}"
    );
    assert!(
        batches_stdout.contains("files inspected (1): src/lib.rs"),
        "{batches_stdout}"
    );
    assert!(batches_stdout.contains("files omitted (0): (none)"), "{batches_stdout}");
    assert!(batches_stdout.contains("limitations (0): (none)"), "{batches_stdout}");
    assert!(batches_stdout.contains("findings (0): (none)"), "{batches_stdout}");

    // `review report <member-id>` (human) and `--json` (verbatim).
    let member_id = &members[0].id;
    let report_out = run_bossctl(&["review", "report", member_id, "--state-root", state_root_str]);
    assert!(
        report_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&report_out.stderr)
    );
    let report_stdout = String::from_utf8(report_out.stdout).unwrap();
    assert!(report_stdout.contains(&proposal_id), "{report_stdout}");
    assert!(report_stdout.contains("findings (0): (none)"), "{report_stdout}");

    let report_json_out = run_bossctl(&[
        "--json",
        "review",
        "report",
        &proposal_id,
        "--state-root",
        state_root_str,
    ]);
    assert!(
        report_json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&report_json_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&report_json_out.stdout).unwrap();
    assert_eq!(parsed, stored_report);
    assert_eq!(parsed["findings"], serde_json::json!([]));
}

#[test]
fn review_report_errors_cleanly_on_pending_member_wrong_kind_or_unknown_id() {
    let fixture = seed_partial_batch("errors");
    let state_root = fixture.state_root.to_str().unwrap();

    let pending_out = run_bossctl(&[
        "review",
        "report",
        &fixture.pending_member_id,
        "--state-root",
        state_root,
    ]);
    assert!(!pending_out.status.success());
    let pending_err = String::from_utf8(pending_out.stderr).unwrap();
    assert!(
        pending_err.contains("has not submitted a report yet"),
        "unexpected stderr: {pending_err}"
    );

    let wrong_kind_out = run_bossctl(&[
        "review",
        "report",
        &fixture.blocked_proposal_id,
        "--state-root",
        state_root,
    ]);
    assert!(!wrong_kind_out.status.success());
    let wrong_kind_err = String::from_utf8(wrong_kind_out.stderr).unwrap();
    assert!(
        wrong_kind_err.contains("expected review_report"),
        "unexpected stderr: {wrong_kind_err}"
    );

    let missing_out = run_bossctl(&["review", "report", "prp_does_not_exist", "--state-root", state_root]);
    assert!(!missing_out.status.success());
    let missing_err = String::from_utf8(missing_out.stderr).unwrap();
    assert!(
        missing_err.contains("no review batch member or proposal found"),
        "unexpected stderr: {missing_err}"
    );
}
