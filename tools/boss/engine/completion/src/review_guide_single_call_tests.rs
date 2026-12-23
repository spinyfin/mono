use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};

use boss_engine_utility_model::{CallMeter, UtilityCall, UtilityModel, UtilityModelError};

use crate::review_guide_capture::admit_review_guide_generation_for as admit;
use crate::test_support::{create_active_chore, create_product, open_db, source_capture_packet};
use crate::tests::TestHarness;
use crate::work::{PrSourceCapturePersistOutcome, PrSourceCaptureTrigger};

#[path = "review_guide_single_call_correction_tests.rs"]
mod correction;

const PR_URL: &str = "https://github.com/acme/widget/pull/9";

const VALID_GUIDE: &str = "# Add the widget\n\n## Orientation\n\nThis change adds the widget.\n\n## Problem\n\nNothing rendered a widget.\n\n## Walkthrough\n\nThe widget is rendered once.\n\n## Example\n\nInput A renders output B.\n\n## Tests\n\nOne test covers the render.\n\n## Evidence\n\nNo validation reported.\n";

/// Hands every task a fixed model, so admission can pick the single call.
#[derive(Debug)]
struct FakeUtility;

impl UtilityModel for FakeUtility {
    fn provider_id(&self) -> &str {
        "fake"
    }

    fn resolve(&self, _task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Ok(UtilityCall {
            provider: "fake".to_owned(),
            endpoint: "http://127.0.0.1:1/never".to_owned(),
            model: "fake-model".to_owned(),
            api_key: "not-a-key".to_owned(),
            meter: CallMeter::unmetered(UtilityTask::ReviewGuide),
        })
    }
}

fn install_fake_provider() {
    // The first install wins for the whole test process; nothing else in this
    // crate resolves a utility model, so the fake is the only candidate.
    boss_engine_utility_model::install(Arc::new(FakeUtility));
}

/// A model that answers with a canned reply and counts its calls.
struct FakeModel {
    reply: Result<String, String>,
    delay: Duration,
    calls: AtomicUsize,
}

impl FakeModel {
    fn replying(reply: Result<&str, &str>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.map(str::to_owned).map_err(str::to_owned),
            delay: Duration::ZERO,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl GuideModel for FakeModel {
    async fn complete(
        &self,
        attribution: &UtilityAttribution,
        system: &str,
        prompt: &str,
    ) -> Result<GuideCompletion, String> {
        // A published guide's spend must land on its family, in treatment.
        assert!(attribution.owner_task_id.is_some());
        let arm = format!(r#"{{"{REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT}":"treatment"}}"#);
        assert_eq!(attribution.experiment_arms.as_deref(), Some(arm.as_str()));
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(system, boss_review_guide::SINGLE_CALL_INSTRUCTIONS);
        assert!(prompt.contains(PR_URL), "the prompt must name the pull request");
        tokio::time::sleep(self.delay).await;
        self.reply.clone().map(|text| GuideCompletion {
            text,
            input_tokens: 1200,
            output_tokens: 340,
            model: "fake-model".to_owned(),
        })
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _dir: tempfile::TempDir,
    db: Arc<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
    root: String,
    series: String,
    comparison: String,
}

impl Fixture {
    fn new() -> Self {
        Self::with_pr_body(None)
    }

    fn with_pr_body(body: Option<&str>) -> Self {
        let (dir, db) = open_db();
        let product = create_product(&db);
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.load().unwrap();
        let root = create_active_chore(&db, &product, "single call fixture");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET repo_remote_url = ?1 WHERE id = ?2",
                ["https://github.com/acme/widget.git", root.as_str()],
            )
            .unwrap();
        let mut packet = source_capture_packet(PR_URL, "base", "head");
        packet.body = body.map(str::to_owned);
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture must persist")
        };
        Self {
            _dir: dir,
            db: Arc::new(db),
            flags,
            root,
            series: capture.series_id,
            comparison: capture.comparison_id,
        }
    }

    fn treat(&self) {
        self.flags.set(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT, true).unwrap();
        self.flags
            .set(crate::feature_flags::REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG, false)
            .unwrap();
    }

    /// A started single-call attempt for the fixture's comparison.
    fn started_attempt(&self) -> PrReviewGuideAttempt {
        let attempt = self
            .db
            .create_automatic_pr_review_guide_attempt(&self.series, &self.comparison)
            .unwrap();
        self.db
            .start_single_call_pr_review_guide_attempt(
                &attempt.id,
                "fake-model",
                boss_review_guide::SINGLE_CALL_PROMPT_VERSION,
            )
            .unwrap()
            .expect("a plain queued full run starts as a single call")
    }

    fn attempt(&self, id: &str) -> PrReviewGuideAttempt {
        self.db.get_pr_review_guide_attempt(id).unwrap().unwrap()
    }
}

async fn run_to_completion(handler: &crate::WorkerCompletionHandler) {
    for handle in handler.run_pending_single_call_guides() {
        handle.await.unwrap();
    }
}

fn harness(
    f: &Fixture,
    model: Arc<dyn GuideModel>,
) -> (
    crate::WorkerCompletionHandler,
    Arc<crate::test_support::RecordingPublisher>,
) {
    let TestHarness { handler, publisher, .. } = TestHarness::new(f.db.clone(), crate::tests::StubPrDetector::ok(None));
    (
        handler
            .with_feature_flags(f.flags.clone())
            .with_review_guide_model(model),
        publisher,
    )
}

#[tokio::test]
async fn a_valid_reply_is_published_as_the_readable_guide() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = FakeModel::replying(Ok(VALID_GUIDE));
    let (handler, publisher) = harness(&f, model.clone());

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "succeeded", "error: {:?}", stored.error);
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    let usage: serde_json::Value = serde_json::from_str(&stored.provider_usage_json.unwrap()).unwrap();
    assert_eq!(usage["input_tokens"], 1200);
    assert_eq!(usage["output_tokens"], 340);
    assert_eq!(usage["model"], "fake-model");
    let summary = f.db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    assert!(summary.readable_version_id.is_some(), "the guide must be readable");
    let reasons: Vec<_> = publisher
        .events
        .lock()
        .await
        .iter()
        .map(|event| event.2.clone())
        .collect();
    assert!(reasons.contains(&"review_guide_ready".to_owned()), "got {reasons:?}");
}

#[tokio::test]
async fn the_concise_format_flag_controls_the_verdict_check() {
    for (concise_enabled, expected_status) in [(true, "failed"), (false, "succeeded")] {
        let f = Fixture::new();
        f.flags
            .set(crate::feature_flags::REVIEW_GUIDE_CONCISE_FORMAT_FLAG, concise_enabled)
            .unwrap();
        let attempt = f.started_attempt();
        let guide = VALID_GUIDE.replace("No validation reported.", "Verdict: faster — p95 latency 30% lower");
        let (handler, _) = harness(&f, FakeModel::replying(Ok(&guide)));

        run_to_completion(&handler).await;

        let stored = f.attempt(&attempt.id);
        assert_eq!(
            stored.status, expected_status,
            "concise_enabled={concise_enabled}: error: {:?}",
            stored.error
        );
    }
}

#[tokio::test]
async fn a_reply_that_is_not_a_guide_fails_the_attempt_with_the_reason() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let (handler, publisher) = harness(&f, FakeModel::replying(Ok("I could not read the repository.")));

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "failed");
    assert!(stored.error.unwrap().contains("not a valid guide"));
    assert!(
        stored.provider_usage_json.is_some(),
        "a billed call records its usage even when rejected"
    );
    assert!(
        f.db.get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .readable_version_id
            .is_none()
    );
    let reasons: Vec<_> = publisher
        .events
        .lock()
        .await
        .iter()
        .map(|event| event.2.clone())
        .collect();
    assert!(reasons.contains(&"review_guide_failed".to_owned()), "got {reasons:?}");
}

#[tokio::test]
async fn a_failed_call_fails_the_attempt_without_usage() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let (handler, _) = harness(&f, FakeModel::replying(Err("the review-guide model call failed: 529")));

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "failed");
    assert!(stored.error.unwrap().contains("529"));
    assert!(stored.provider_usage_json.is_none());
}

#[tokio::test]
async fn an_attempt_is_run_once_however_often_the_runner_is_triggered() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = Arc::new(FakeModel {
        reply: Ok(VALID_GUIDE.to_owned()),
        delay: Duration::from_millis(100),
        calls: AtomicUsize::new(0),
    });
    let (handler, _) = harness(&f, model.clone());

    let mut handles = handler.run_pending_single_call_guides();
    // The poller triggers the runner again while the first call is in flight.
    handles.extend(handler.run_pending_single_call_guides());
    assert_eq!(handles.len(), 1, "the second trigger must find the attempt claimed");
    for handle in handles {
        handle.await.unwrap();
    }

    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.attempt(&attempt.id).status, "succeeded");
    assert!(
        handler.run_pending_single_call_guides().is_empty(),
        "a finished attempt is not pending"
    );
}

#[tokio::test]
async fn a_cancelled_attempt_is_not_called() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = FakeModel::replying(Ok(VALID_GUIDE));
    let (handler, _) = harness(&f, model.clone());
    f.db.fail_pr_review_guide_attempt(&attempt.id, "cancelled before the call")
        .unwrap();

    run_to_completion(&handler).await;

    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_treated_family_starts_its_guide_as_a_single_call() {
    install_fake_provider();
    let f = Fixture::new();
    f.treat();
    assert_eq!(
        review_guide_single_call_arm(&f.db, &f.flags, &f.root),
        Some(ExperimentArm::Treatment)
    );

    assert!(admit(&f.db, &f.flags, &f.root, &f.series, &f.comparison));

    let pending = f.db.pending_single_call_pr_review_guide_attempts().unwrap();
    assert_eq!(pending.len(), 1, "the attempt is waiting for the runner");
    assert_eq!(
        pending[0].driver.as_deref(),
        Some(boss_review_guide::SINGLE_CALL_DRIVER)
    );
    assert_eq!(pending[0].model.as_deref(), Some("fake-model"));
    assert!(pending[0].execution_id.is_none(), "a single call has no execution");
}

#[test]
fn an_untreated_family_keeps_the_agent_session() {
    let f = Fixture::new();
    assert_eq!(review_guide_single_call_arm(&f.db, &f.flags, &f.root), None);

    assert!(admit(&f.db, &f.flags, &f.root, &f.series, &f.comparison));

    assert!(f.db.pending_single_call_pr_review_guide_attempts().unwrap().is_empty());
    let attempt =
        f.db.live_pr_review_guide_attempts_for_series(&f.series)
            .unwrap()
            .pop()
            .expect("the attempt is live");
    assert!(attempt.execution_id.is_some(), "the agent session is dispatched");
}

#[tokio::test]
async fn vague_replies_are_regenerated_and_never_published() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let raw = VALID_GUIDE.replace("This change adds the widget.", "The original change adds the widget.");
    let model = FakeModel::replying(Ok(&raw));
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        1 + boss_review_guide::SINGLE_CALL_CORRECTION_LIMIT
    );
    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "failed");
    assert!(stored.error.unwrap().contains("must be followed at once"));
    assert!(
        f.db.get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .readable_version_id
            .is_none()
    );
}

struct RegeneratingModel(AtomicUsize);

#[async_trait]
impl GuideModel for RegeneratingModel {
    async fn complete(
        &self,
        attribution: &UtilityAttribution,
        _system: &str,
        prompt: &str,
    ) -> Result<GuideCompletion, String> {
        // The regeneration is billed to the same family and arm.
        assert!(attribution.owner_task_id.is_some());
        assert!(attribution.experiment_arms.is_some());
        let call = self.0.fetch_add(1, Ordering::SeqCst);
        let text = if call == 0 {
            VALID_GUIDE.replace("This change", "The original change")
        } else {
            assert!(prompt.contains("previous reply was rejected"));
            assert!(prompt.contains("The original change adds the widget."));
            VALID_GUIDE.replace("This change", "The original change (commit abc1234)")
        };
        Ok(GuideCompletion {
            text,
            input_tokens: 1200,
            output_tokens: 340,
            model: "fake-model".into(),
        })
    }
}

#[tokio::test]
async fn a_concrete_regeneration_is_published_with_both_calls_usage() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = Arc::new(RegeneratingModel(AtomicUsize::new(0)));
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;
    assert_eq!(model.0.load(Ordering::SeqCst), 2);
    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let usage: serde_json::Value = serde_json::from_str(&stored.provider_usage_json.unwrap()).unwrap();
    assert_eq!(usage["input_tokens"], 2400);
    assert_eq!(usage["output_tokens"], 680);
}

const BARE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct HashRegeneratingModel(AtomicUsize);

#[async_trait]
impl GuideModel for HashRegeneratingModel {
    async fn complete(
        &self,
        attribution: &UtilityAttribution,
        _system: &str,
        prompt: &str,
    ) -> Result<GuideCompletion, String> {
        assert!(attribution.owner_task_id.is_some());
        assert!(attribution.experiment_arms.is_some());
        let call = self.0.fetch_add(1, Ordering::SeqCst);
        let text = if call == 0 {
            VALID_GUIDE.replace(
                "This change adds the widget.",
                &format!("Commit {BARE_HASH} adds the widget."),
            )
        } else {
            assert!(prompt.contains("previous reply was rejected"), "{prompt}");
            assert!(prompt.contains("first 7 characters"), "{prompt}");
            assert!(prompt.contains(BARE_HASH), "{prompt}");
            VALID_GUIDE.replace(
                "This change adds the widget.",
                "Commit [aaaaaaa adds the widget](https://github.com/acme/widget/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) on the head.",
            )
        };
        Ok(GuideCompletion {
            text,
            input_tokens: 1200,
            output_tokens: 340,
            model: "fake-model".into(),
        })
    }
}

#[tokio::test]
async fn a_bare_hash_reply_is_regenerated_with_short_commit_links() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = Arc::new(HashRegeneratingModel(AtomicUsize::new(0)));
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;
    assert_eq!(model.0.load(Ordering::SeqCst), 2);
    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let summary = f.db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    assert!(
        summary.readable_version_id.is_some(),
        "the rewritten guide must be readable"
    );
}

#[test]
fn review_guide_request_sets_effort_and_omits_forbidden_fields() {
    let model = UtilityTask::ReviewGuide.default_model();
    let req = review_guide_request(model, "system instructions", "prompt text");
    let body = serde_json::to_value(&req).unwrap();
    assert_eq!(
        body["model"],
        boss_engine_utility_model::UtilityModelFamily::Sonnet.current_model()
    );
    assert_eq!(body["max_tokens"], MAX_OUTPUT_TOKENS);
    assert_eq!(body["system"], "system instructions");
    assert_eq!(body["output_config"]["effort"], "medium");
    for forbidden in ["temperature", "top_p", "top_k", "thinking"] {
        assert!(body.get(forbidden).is_none(), "unexpected {forbidden}: {body}");
    }
    assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["role"], "user");

    let unknown = serde_json::to_value(review_guide_request("custom-override", "sys", "prompt")).unwrap();
    assert!(unknown.get("output_config").is_none(), "{unknown}");
}

#[test]
fn extract_guide_text_skips_leading_thinking_block() {
    let response: boss_claude_client::MessagesResponse = serde_json::from_value(serde_json::json!({
        "stop_reason": "end_turn",
        "content": [
            {"type": "thinking", "thinking": "drafting guide", "signature": "sig"},
            {"type": "text", "text": VALID_GUIDE},
        ],
    }))
    .unwrap();
    assert_eq!(extract_guide_text(&response).unwrap(), VALID_GUIDE);
}

#[test]
fn extract_guide_text_rejects_refusal_and_max_tokens_stops() {
    for stop_reason in ["refusal", "max_tokens"] {
        let response: boss_claude_client::MessagesResponse = serde_json::from_value(serde_json::json!({
            "stop_reason": stop_reason,
            "content": [{"type": "text", "text": VALID_GUIDE}],
        }))
        .unwrap();
        let err = extract_guide_text(&response).unwrap_err();
        assert!(err.contains(stop_reason), "expected {stop_reason} in: {err}");
    }
}
