//! The merge-intent review run against a real engine: a shell script stands in
//! for the model and submits with the real `boss` binary.
use super::*;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_merge_intent_review::{
    Decision, LiveRepairReview, RepairReviewAgent, RepairReviewContext, SourceError, SourceFetcher, TransientFailure,
};
use boss_feature_flags::MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG;
use boss_protocol::{CreateChoreInput, CreateProductInput};
use boss_work_db::WorkDbTestCreators;
use serde_json::{Value, json};

use super::super::merge_intent_review::EngineRepairReviewAgent;

const PR_URL: &str = "https://github.com/acme/widget/pull/1";

/// Long enough that only a test about lateness can reach it.
const PATIENT: Duration = Duration::from_secs(30);

struct Fetcher;

#[async_trait]
impl SourceFetcher for Fetcher {
    async fn metadata(&self, _pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Repair review")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("base-new")
            .head_sha("repaired")
            .changed_files(1u64)
            .build())
    }

    async fn compare(&self, _repository: &str, _base: &str, head: &str) -> Result<Value, SourceError> {
        let (base, patch) = if head == "repaired" {
            ("base-new", "@@ -1 +1 @@\n-a\n+c")
        } else {
            ("base-old", "@@ -1 +1 @@\n-a\n+b")
        };
        Ok(json!({"merge_base_commit": {"sha": base}, "files": [{
            "filename": "src/feature.rs", "status": "modified", "patch": patch, "additions": 1, "deletions": 1
        }]}))
    }
}

async fn assess(agent: Arc<dyn RepairReviewAgent>) -> Result<Decision, TransientFailure> {
    LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_recovery_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .with_repair_review_agent(agent)
        .assess_for_merge_intent_with(
            &Fetcher,
            PR_URL,
            "approved",
            "repaired",
            &RepairReviewContext::default(),
        )
        .await
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Shell that writes an "equivalent" answer about `file` for the binding in
/// input.json and submits it, leaving the exit status of `boss` in `$status`.
fn submit(file: &str) -> String {
    format!(
        "field() {{ sed -n \"s/.*\\\"$1\\\": *\\\"\\([^\\\"]*\\)\\\".*/\\1/p\" input.json; }}\n\
         cat > scratch/review.json <<JSON\n\
         {{\"approved_head\":\"$(field approved_head)\",\"repaired_head\":\"$(field repaired_head)\",\
         \"comparison_digest\":\"$(field comparison_digest)\",\"decision\":\"equivalent\",\
         \"verdict\":\"The repair preserves the approved behavior.\",\"differences\":[],\
         \"primary_concern\":\"\",\"files\":[\"{file}\"]}}\n\
         JSON\n\
         status=0\n\
         \"$BOSS_BIN\" propose merge-intent-review --file scratch/review.json >/dev/null 2>&1 || status=$?"
    )
}

fn accepted_then_exit(expect_accepted: &Path) -> String {
    format!(
        "{}\ntest \"$status\" -eq 0 && touch '{}'",
        submit("src/feature.rs"),
        expect_accepted.display()
    )
}

fn server(
    agent: PathBuf,
) -> (
    Arc<ServerState>,
    tempfile::TempDir,
    finding_decision_loop::EphemeralFrontendSocket,
) {
    finding_decision_loop::server_state_with_socket(ServerStateOverrides {
        propose_agent_program: Some(agent),
        ..Default::default()
    })
}

fn engine_agent(state: &Arc<ServerState>, deadline: Duration) -> Arc<dyn RepairReviewAgent> {
    Arc::new(EngineRepairReviewAgent::with_deadline(state, deadline))
}

#[tokio::test]
async fn an_accepted_submission_decides_the_merge() {
    let dir = tempfile::tempdir().unwrap();
    let accepted = dir.path().join("accepted");
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", &accepted_then_exit(&accepted)));

    let decision = assess(engine_agent(&state, PATIENT)).await.unwrap();

    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(accepted.exists());
}

#[tokio::test]
async fn a_refused_submission_is_corrected_in_the_same_run() {
    let dir = tempfile::tempdir().unwrap();
    let refused = dir.path().join("refused");
    let accepted = dir.path().join("accepted");
    let body = format!(
        "{}\ntest \"$status\" -ne 0 && touch '{}'\n{}",
        submit("src/elsewhere.rs"),
        refused.display(),
        accepted_then_exit(&accepted)
    );
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", &body));

    let decision = assess(engine_agent(&state, PATIENT)).await.unwrap();

    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(refused.exists(), "the first answer names a file outside the PR");
    assert!(accepted.exists());
}

#[tokio::test]
async fn an_answer_for_a_head_the_pr_has_left_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let refused = dir.path().join("refused");
    let body = format!(
        "{}\ntest \"$status\" -ne 0 && touch '{}'",
        submit("src/feature.rs"),
        refused.display()
    );
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", &body));
    let product = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Merges")
                .repo_remote_url("https://github.com/acme/widget")
                .build(),
        )
        .unwrap();
    let task = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Repaired change")
                .build(),
        )
        .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1, pr_head_sha = 'newer', pr_status_observed_at = '10' WHERE id = ?2",
            rusqlite::params![PR_URL, task.id],
        )
        .unwrap();

    let failure = assess(engine_agent(&state, PATIENT)).await.unwrap_err();

    assert!(refused.exists());
    assert!(failure.0.contains("without an accepted proposal"), "{}", failure.0);
}

#[tokio::test]
async fn an_answer_after_the_old_limit_is_accepted_within_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let accepted = dir.path().join("accepted");
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", &accepted_then_exit(&accepted)));

    // Start the run with the budget it would have left after 35 seconds of a
    // 90-second allowance, so the answer lands past the old 35-second limit
    // without spending that long in the test.
    let remaining = super::super::merge_intent_review::DEADLINE - Duration::from_secs(35);
    let decision = assess(engine_agent(&state, remaining)).await.unwrap();

    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(accepted.exists());
}

#[tokio::test]
async fn a_late_answer_is_an_unavailable_model() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", "sleep 60"));

    let failure = assess(engine_agent(&state, Duration::from_millis(400)))
        .await
        .unwrap_err();

    assert!(failure.0.contains("timed out"), "{}", failure.0);
}

#[tokio::test]
async fn a_review_interrupted_by_a_restart_approves_nothing_and_runs_again() {
    let dir = tempfile::tempdir().unwrap();
    let run_file = dir.path().join("run-id");
    let hung = script(
        dir.path(),
        "hung.sh",
        &format!(
            "printf '%s' \"$BOSS_RUN_ID\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\nsleep 60",
            run_file.display()
        ),
    );
    let (before, _before_dir, _before_socket) = server(hung);
    let review = tokio::spawn(assess(engine_agent(&before, PATIENT)));
    tokio::time::timeout(PATIENT, async {
        while !run_file.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first run starts");
    review.abort();
    assert!(review.await.unwrap_err().is_cancelled());
    let old_run = std::fs::read_to_string(&run_file).unwrap();

    let accepted = dir.path().join("accepted");
    let (after, _after_dir, _after_socket) = server(script(dir.path(), "agent.sh", &accepted_then_exit(&accepted)));
    assert!(
        after.propose_runs.allowed_kind(&old_run).is_none(),
        "the restarted engine must not take an answer from the interrupted run"
    );

    let decision = assess(engine_agent(&after, PATIENT)).await.unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(accepted.exists());
}

#[tokio::test]
async fn turning_the_flag_off_stops_the_short_run_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("agent-ran");
    let (state, _state_dir, _socket) = server(script(dir.path(), "agent.sh", &format!("touch '{}'", marker.display())));
    let agent = engine_agent(&state, PATIENT);
    assert!(agent.enabled(), "the flag defaults on");

    state
        .feature_flags
        .set(MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG, false)
        .unwrap();
    assert!(!agent.enabled());
    // The structured call answers instead. A test has no credential for it, so
    // this is its verdict without one, never an approval.
    let decision = assess(agent).await;

    assert!(!matches!(decision, Ok(Decision::Equivalent(_))), "got {decision:?}");
    assert!(!marker.exists(), "no short run while the flag is off");
}
