//! One seeded database for the review and comment reads, with stable output:
//! every timestamp is fixed, and [`ReviewFixture::normalize`] replaces the
//! generated ids with names.

use std::path::Path;

use boss_protocol::{
    CommentAnchor, CreateCommentInput, ProposalKind, ProposalState, ReviewBatchMemberRole, ReviewBatchMemberStatus,
    ReviewBatchPhase, ReviewClassification, ReviewComplexityFlag, ReviewLanguageBucket, ReviewMetadataField,
    ReviewProfile,
};
use boss_work_db::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, ReviewBatchCreateInput,
    ReviewBatchMemberCreateInput, SubmitWorkerProposalInput, WorkDb,
};
use boss_work_db_fixtures::WorkDbFixtures;

pub const PR_URL: &str = "https://github.com/spinyfin/mono/pull/77";
/// The stored spelling of the commented-on document's repository.
pub const DOC_ARTIFACT: &str = "pr_doc:git@github.com:spinyfin/mono.git:main:docs/a.md";
/// The same document under a slug spelling, which resolves to [`DOC_ARTIFACT`].
pub const DOC_ARTIFACT_SLUG: &str = "pr_doc:spinyfin/mono:main:docs/a.md";
/// The same branch and path in a repository that does not resolve, only hints.
pub const DOC_ARTIFACT_OTHER_HOST: &str = "pr_doc:gitlab.example/x/y:main:docs/a.md";

macro_rules! sql {
    ($db:expr, $statement:expr, $($param:expr),+) => {{
        let changed = $db.connect().unwrap().execute($statement, [$($param),+]).unwrap();
        assert!(changed > 0, "fixture statement changed nothing: {}", $statement);
    }};
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewFixture {
    pub db: WorkDb,
    pub task_id: String,
    pub reported_member_id: String,
    pub pending_member_id: String,
    pub report_proposal_id: String,
    pub blocked_proposal_id: String,
    pub question_comment_id: String,
    pub resolved_comment_id: String,
    names: Vec<(String, String)>,
}

impl ReviewFixture {
    /// Replace every generated id with the name it was seeded under.
    pub fn normalize(&self, output: &str) -> String {
        self.names
            .iter()
            .fold(output.to_owned(), |text, (id, name)| text.replace(id, name))
    }
}

struct Names(Vec<(String, String)>);

impl Names {
    fn add(&mut self, id: &str, name: &str) -> String {
        self.0.push((id.to_owned(), format!("<{name}>")));
        id.to_owned()
    }
}

fn classification() -> ReviewClassification {
    ReviewClassification::builder()
        .changed_files(vec!["tools/boss/engine/work-db/src/lib.rs".to_owned()])
        .complexity_flags(vec![ReviewComplexityFlag::DatabaseSchemaMigration])
        .has_production_code(true)
        .metadata_missing(vec![ReviewMetadataField::ChangedFiles])
        .production_languages(vec![ReviewLanguageBucket::Rust])
        .profile(ReviewProfile::Standard)
        .subsystem_buckets(vec!["tools/boss".to_owned()])
        .additions(40)
        .deletions(5)
        .build()
}

fn execution(db: &WorkDb, work_item_id: &str, status: ExecutionStatus) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::PrReview)
            .status(status)
            .build(),
    )
    .unwrap()
    .id
}

fn member(
    role: ReviewBatchMemberRole,
    status: ReviewBatchMemberStatus,
    execution_id: &str,
) -> ReviewBatchMemberCreateInput {
    ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort("high")
        .requested_driver("claude")
        .resolved_model("claude-opus-4-6")
        .role(role)
        .status(status)
        .execution_id(execution_id)
        .build()
}

pub fn seed(dir: &Path) -> ReviewFixture {
    let db = WorkDb::open(dir.join("state.db")).unwrap();
    let mut names = Names(Vec::new());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Review Parity")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    names.add(&product.id, "product");
    let task = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Reviewed chore")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let task_id = names.add(&task.id, "task");
    sql!(
        db,
        "UPDATE tasks SET pr_url = ?2, pr_mergeable_state = 'mergeable', pr_merge_state_status = 'clean',
             pr_head_sha = 'head_new', pr_status_observed_at = '1700000500' WHERE id = ?1",
        task_id.as_str(),
        PR_URL
    );

    let codex_exec = names.add(&execution(&db, &task_id, ExecutionStatus::Running), "codex-execution");
    let claude_exec = names.add(&execution(&db, &task_id, ExecutionStatus::Ready), "claude-execution");
    let supervisor_exec = names.add(
        &execution(&db, &task_id, ExecutionStatus::Ready),
        "supervisor-execution",
    );

    let (report_proposal_id, blocked_proposal_id, reported_member_id, pending_member_id) =
        seed_completed_batch(&db, &mut names, &task_id, &codex_exec, &claude_exec, &supervisor_exec);
    seed_live_batch(&db, &mut names, &task_id, &supervisor_exec, &blocked_proposal_id);
    seed_verdict_history(&db, &task_id, &codex_exec, &claude_exec);
    seed_scope_decisions(&db, &product.id, &task_id);
    let (question_comment_id, resolved_comment_id) = seed_comments(&db, &mut names, &task_id, &codex_exec);

    ReviewFixture {
        db,
        task_id,
        reported_member_id,
        pending_member_id,
        report_proposal_id,
        blocked_proposal_id,
        question_comment_id,
        resolved_comment_id,
        names: names.0,
    }
}

/// A completed batch with one reported and one pending reviewer, and a staged
/// supervisor verdict.
fn seed_completed_batch(
    db: &WorkDb,
    names: &mut Names,
    task_id: &str,
    codex_exec: &str,
    claude_exec: &str,
    supervisor_exec: &str,
) -> (String, String, String, String) {
    let (batch, members) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(task_id)
                .base_sha("base_sha")
                .classification(classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(77)
                .pr_url(PR_URL)
                .target_sha("head_old")
                .build(),
            &[
                member(
                    ReviewBatchMemberRole::ClaudeReviewer,
                    ReviewBatchMemberStatus::Pending,
                    claude_exec,
                ),
                member(
                    ReviewBatchMemberRole::CodexReviewer,
                    ReviewBatchMemberStatus::Running,
                    codex_exec,
                ),
            ],
        )
        .unwrap();
    names.add(&batch.id, "completed-batch");
    let by_role = |role| members.iter().find(|member| member.role == role).unwrap().id.clone();
    let pending = names.add(&by_role(ReviewBatchMemberRole::ClaudeReviewer), "pending-member");
    let reported = names.add(&by_role(ReviewBatchMemberRole::CodexReviewer), "reported-member");

    let report = serde_json::json!({
        "batch_id": batch.id,
        "target_sha": "head_old",
        "report": {
            "batch_id": batch.id,
            "pr_url": PR_URL,
            "target_sha": "head_old",
            "phase": "pre_merge",
            "summary": "Found one bounds bug.",
            "coverage": {
                "files_inspected": ["src/lib.rs"],
                "files_omitted": ["generated/schema.rs"],
                "limitations": ["Static inspection only."]
            },
            "findings": [{
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": "src/lib.rs",
                "location": "42",
                "title": "Off-by-one slice index",
                "problem": "Indexes items[len].",
                "impact": "Panics on non-empty input.",
                "suggested_fix": "Use items.last().",
                "static_evidence": "Line 42 indexes items[items.len()].",
                "needs_runtime_verification": true
            }]
        }
    })
    .to_string();
    let submit = |execution_id: &str, kind, payload_json: &str, key: &str| {
        let proposal = db
            .submit_worker_proposal_with_liveness(
                SubmitWorkerProposalInput {
                    execution_id,
                    work_item_id: task_id,
                    kind,
                    payload_json,
                    idempotency_key: key,
                },
                &|_| false,
            )
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, ProposalState::Applied);
        proposal.id
    };
    let report_id = submit(codex_exec, ProposalKind::ReviewReport, &report, "report");
    let report_id = names.add(&report_id, "report-proposal");
    let blocked_id = submit(
        claude_exec,
        ProposalKind::Blocked,
        r#"{"reason":"waiting on a credential"}"#,
        "blocked",
    );
    let blocked_id = names.add(&blocked_id, "blocked-proposal");

    let verdict = serde_json::json!({
        "batch_id": batch.id,
        "verdict": {
            "batch_id": batch.id,
            "pr_url": PR_URL,
            "target_sha": "head_old",
            "phase": "pre_merge",
            "summary": "One high finding.",
            "revision_warranted": true,
            "findings": [{
                "id": "f1",
                "severity": "high",
                "category": "correctness",
                "confidence": "high",
                "file": "src/lib.rs",
                "location": "42",
                "title": "Off-by-one slice index",
                "detail": "Index with len - 1.",
                "sources": ["codex:0"]
            }],
            "contradictions": []
        }
    })
    .to_string();
    sql!(
        db,
        "INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
         VALUES ('wp_verdict', ?1, ?2, 'review_verdict', ?3, 'verdict', 'applied', '1700000100')",
        supervisor_exec,
        task_id,
        verdict.as_str()
    );
    sql!(
        db,
        "UPDATE pr_review_batches SET status = 'completed', created_at = '1700000000',
             updated_at = '1700000150', completed_at = '1700000150', final_verdict_proposal_id = 'wp_verdict'
         WHERE id = ?1",
        batch.id.as_str()
    );
    sql!(
        db,
        "UPDATE pr_review_batch_members SET created_at = '1700000000', updated_at = '1700000050',
             terminal_at = CASE WHEN terminal_at IS NULL THEN NULL ELSE '1700000050' END
         WHERE batch_id = ?1",
        batch.id.as_str()
    );
    sql!(
        db,
        "UPDATE worker_proposals SET created_at = '1700000040', decided_at = '1700000041' WHERE id IN (?1, ?2)",
        report_id.as_str(),
        blocked_id.as_str()
    );
    (report_id, blocked_id, reported, pending)
}

/// A live batch whose member report and verdict can't be read.
fn seed_live_batch(db: &WorkDb, names: &mut Names, task_id: &str, execution_id: &str, blocked_proposal_id: &str) {
    let (batch, members) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(task_id)
                .base_sha("base_sha")
                .classification(classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(77)
                .pr_url(PR_URL)
                .target_sha("head_new")
                .build(),
            &[member(
                ReviewBatchMemberRole::GrokReviewer,
                ReviewBatchMemberStatus::Running,
                execution_id,
            )],
        )
        .unwrap();
    names.add(&batch.id, "live-batch");
    names.add(&members[0].id, "live-member");
    sql!(
        db,
        "UPDATE pr_review_batches SET created_at = '1700000600', updated_at = '1700000600',
             final_verdict_proposal_id = 'wp_missing' WHERE id = ?1",
        batch.id.as_str()
    );
    sql!(
        db,
        "UPDATE pr_review_batch_members SET created_at = '1700000600', updated_at = '1700000600',
             report_proposal_id = ?2 WHERE batch_id = ?1",
        batch.id.as_str(),
        blocked_proposal_id
    );
}

/// An informative verdict against an older head with recorded outcomes, and a
/// newer uninformative one.
fn seed_verdict_history(db: &WorkDb, task_id: &str, codex_exec: &str, claude_exec: &str) {
    sql!(
        db,
        "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, head_sha, findings_count,
             revision_warranted, gate_outcome, proposal_id, created_at)
         VALUES ('rvv_informative', ?1, ?2, 'head_old', 1, 1, 'completed_with_findings', 'wp_verdict', '1700000200')",
        codex_exec,
        task_id
    );
    sql!(
        db,
        "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, head_sha, findings_count,
             revision_warranted, gate_outcome, created_at)
         VALUES ('rvv_dropped', ?1, ?2, 'head_new', 0, 0, 'dropped_duplicate_head', '1700000300')",
        claude_exec,
        task_id
    );
    let outcomes = serde_json::json!({
        "pr_url": PR_URL,
        "submission": { "outcomes": [{ "finding_id": "f1", "outcome": "fixed", "reason": "Indexes len - 1.", "commit_sha": "abc123" }] }
    })
    .to_string();
    sql!(
        db,
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key,
             state, applied_ref, created_at)
         VALUES ('wp_outcomes', ?1, ?2, 'review_outcomes', ?3, 'outcomes', 'applied', 'rvv_informative',
             '1700000400')",
        codex_exec,
        task_id,
        outcomes.as_str()
    );
}

fn seed_scope_decisions(db: &WorkDb, product_id: &str, task_id: &str) {
    for (id, finding, trigger_a, trigger_c, answer, raised, answered) in [
        ("rsd_1", "f1", "1", "0", "unanswered", "1700000700", None),
        ("rsd_2", "f2", "0", "1", "in_scope", "1700000800", Some("1700000900")),
    ] {
        sql!(
            db,
            "INSERT INTO pr_review_scope_decisions (id, product_id, work_item_id, decision_task_id,
                 proposal_id, pr_number, review_round, finding_id, finding_file, finding_title, finding_key,
                 severity, scope_reason, trigger_a, trigger_b, trigger_c, trigger_d, answer, raised_at,
                 answered_at)
             VALUES (?1, ?2, ?3, ?3, 'wp_verdict', 77, 1, ?4, 'src/lib.rs', 'Widens the change', ?4,
                 'high', 'A', ?5, 0, ?6, 0, ?7, ?8, ?9)",
            Some(id),
            Some(product_id),
            Some(task_id),
            Some(finding),
            Some(trigger_a),
            Some(trigger_c),
            Some(answer),
            Some(raised),
            answered
        );
    }
}

fn seed_comments(db: &WorkDb, names: &mut Names, task_id: &str, execution_id: &str) -> (String, String) {
    let mut comment = |kind: &str, artifact: &str, body: &str, name: &str, created: &str| {
        let id = db
            .create_comment(
                CreateCommentInput::builder()
                    .artifact_kind(kind)
                    .artifact_id(artifact)
                    .anchor(CommentAnchor {
                        exact: "the anchored text".into(),
                        prefix: "before ".into(),
                        suffix: " after".into(),
                    })
                    .author("human")
                    .body(body)
                    .doc_version("v1")
                    .build(),
            )
            .unwrap()
            .id;
        sql!(
            db,
            "UPDATE work_comments SET created_at = ?2, updated_at = ?2 WHERE id = ?1",
            id.as_str(),
            created
        );
        names.add(&id, name)
    };
    let question = comment(
        "work_item",
        task_id,
        "Why is this retried?",
        "question-comment",
        "1700001000",
    );
    let resolved = comment("work_item", task_id, "Fix the typo.", "resolved-comment", "1700001100");
    comment(
        "pr_doc",
        DOC_ARTIFACT,
        "Name the flag here.",
        "doc-comment",
        "1700001200",
    );

    sql!(
        db,
        "UPDATE work_comments SET intent = 'question', intent_confidence = 0.9,
             intent_classified_at = '1700001001' WHERE id = ?1",
        question.as_str()
    );
    sql!(
        db,
        "UPDATE work_comments SET status = 'resolved', intent = 'change', status_actor = 'human',
             dismissed_at = NULL WHERE id = ?1",
        resolved.as_str()
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET cube_workspace_id = 'mono-agent-007' WHERE id = ?1",
            [execution_id],
        )
        .unwrap();
    // The last run names an execution that no longer exists, so its workspace
    // lookup fails.
    let connection = db.connect().unwrap();
    connection.execute("PRAGMA foreign_keys = OFF", []).unwrap();
    for (id, turn, status, reply, error, created, completed, execution) in [
        (
            "aar_done",
            "0",
            "completed",
            Some("Because the call can time out."),
            None,
            "1700001010",
            Some("1700001020"),
            Some(execution_id),
        ),
        ("aar_queued", "1", "running", None, None, "1700001030", None, None),
        (
            "aar_lost",
            "2",
            "failed",
            None,
            Some("spawn_failed"),
            "1700001040",
            Some("1700001050"),
            Some("exec_missing"),
        ),
    ] {
        connection
            .execute(
                "INSERT INTO answer_agent_runs (id, comment_id, artifact_kind, artifact_id, doc_version,
                     thread_turn, status, reply_body, error_kind, created_at, completed_at, execution_id)
                 VALUES (?1, ?2, 'work_item', ?3, 'v1', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                [
                    Some(id),
                    Some(question.as_str()),
                    Some(task_id),
                    Some(turn),
                    Some(status),
                    reply,
                    error,
                    Some(created),
                    completed,
                    execution,
                ],
            )
            .unwrap();
    }
    connection.execute("PRAGMA foreign_keys = ON", []).unwrap();
    drop(connection);

    let proposed_edit = serde_json::json!({
        "proposal": {
            "version": 1,
            "title": "Explain the retry",
            "instruction": "Say why the call is retried.",
            "replacements": [{ "path": "docs/a.md", "old_text": "Retried.", "new_text": "Retried on timeout." }]
        },
        "state": "proposed"
    })
    .to_string();
    for (id, kind, author, body, run, created, edit) in [
        (
            "cte_answer",
            "answer",
            "answer-agent",
            "Because the call can time out.",
            Some("aar_done"),
            "1700001020",
            Some(proposed_edit.as_str()),
        ),
        (
            "cte_followup",
            "operator_followup",
            "human",
            "How often?",
            None,
            "1700001025",
            None,
        ),
    ] {
        sql!(
            db,
            "INSERT INTO comment_thread_entries
                 (id, comment_id, entry_kind, author, body, answer_agent_run_id, created_at, proposed_edit)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            Some(id),
            Some(question.as_str()),
            Some(kind),
            Some(author),
            Some(body),
            run,
            Some(created),
            edit
        );
    }
    (question, resolved)
}
