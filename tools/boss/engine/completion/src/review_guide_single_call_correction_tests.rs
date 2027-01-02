//! Correcting a reply the validator refused: within an attempt and on Retry.

use std::collections::VecDeque;

use boss_review_guide::SINGLE_CALL_CORRECTION_LIMIT;
use boss_work_db::{GuideRunner, RetryReviewGuideOutcome};

use super::*;
use crate::feature_flags::REVIEW_GUIDE_SINGLE_CALL_CORRECTION_FLAG;

/// Answers with the scripted replies in order, repeating the last, and keeps
/// every request.
struct ScriptedModel {
    replies: Mutex<VecDeque<Result<String, String>>>,
    requests: Mutex<Vec<(String, String)>>,
}

impl ScriptedModel {
    fn new(replies: impl IntoIterator<Item = Result<String, String>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::default(),
        })
    }

    fn prompts(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|(_, prompt)| prompt.clone()).collect()
    }

    fn systems(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|(system, _)| system.clone()).collect()
    }
}

#[async_trait]
impl GuideModel for ScriptedModel {
    async fn complete(
        &self,
        _attribution: &UtilityAttribution,
        system: &str,
        prompt: &str,
    ) -> Result<GuideCompletion, String> {
        self.requests
            .lock()
            .unwrap()
            .push((system.to_owned(), prompt.to_owned()));
        let mut replies = self.replies.lock().unwrap();
        let reply = if replies.len() > 1 {
            replies.pop_front().unwrap()
        } else {
            replies.front().expect("a scripted reply").clone()
        };
        reply.map(|text| GuideCompletion {
            text,
            input_tokens: 1200,
            output_tokens: 340,
            model: "fake-model".to_owned(),
        })
    }
}

fn verdict_without_values() -> String {
    VALID_GUIDE.replace("No validation reported.", "Verdict: faster — p95 latency 30% lower")
}

/// Runs one attempt whose first reply is `refused` and whose second is valid,
/// and checks the second request showed the model that reply and `error`.
async fn assert_corrected(refused: String, error: &str) {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = ScriptedModel::new([Ok(refused.clone()), Ok(VALID_GUIDE.to_owned())]);
    let (handler, _) = harness(&f, model.clone());

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].starts_with(&prompts[0]), "the request is kept whole");
    assert!(prompts[1].contains(&refused), "{}", prompts[1]);
    assert!(prompts[1].contains(error), "{}", prompts[1]);
}

#[tokio::test]
async fn an_invalid_verdict_line_is_corrected() {
    assert_corrected(
        verdict_without_values(),
        "each quantity must show its before → after values",
    )
    .await;
}

#[tokio::test]
async fn a_guide_without_a_core_implementation_section_is_corrected() {
    assert_corrected(
        "# Add the widget\n\n## Orientation\n\nThis change adds the widget.\n\n## Problems and fixes\n\nNo widget → one widget.\n\n## Evidence\n\nNo behavioural evidence reported.\n".to_owned(),
        "no `## Core implementation` section",
    )
    .await;
}

#[tokio::test]
async fn a_link_with_a_truncated_commit_hash_is_corrected() {
    let href = format!(
        "https://github.com/acme/widget/blob/{}/src/widget.rs#L1",
        "a".repeat(39)
    );
    assert_corrected(
        VALID_GUIDE.replace("adds the widget.", &format!("adds [the widget]({href}).")),
        &format!("reference `{href}` does not resolve"),
    )
    .await;
}

#[tokio::test]
async fn a_reply_that_stays_invalid_stops_at_the_limit() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = ScriptedModel::new([Ok(verdict_without_values())]);
    let (handler, _) = harness(&f, model.clone());

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "failed");
    let error = stored.error.unwrap();
    assert!(
        error.contains(&format!("after {SINGLE_CALL_CORRECTION_LIMIT} corrections")),
        "{error}"
    );
    assert!(error.contains("verdict line is invalid"), "{error}");
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 1 + SINGLE_CALL_CORRECTION_LIMIT);
    for pair in prompts.windows(2) {
        assert_ne!(pair[0], pair[1], "no request is sent twice");
    }
    assert_eq!(
        prompts.last().unwrap().matches("Rejected reply:").count(),
        1,
        "refused replies must not pile up"
    );
    assert_eq!(
        f.db.pr_review_guide_rejected_reply(&attempt.id).unwrap(),
        Some(verdict_without_values())
    );
    let usage: serde_json::Value = serde_json::from_str(&stored.provider_usage_json.unwrap()).unwrap();
    assert_eq!(usage["input_tokens"], 1200 * (1 + SINGLE_CALL_CORRECTION_LIMIT));
}

#[tokio::test]
async fn a_failed_correction_call_keeps_the_rejected_reply() {
    let f = Fixture::new();
    let attempt = f.started_attempt();
    let model = ScriptedModel::new([Ok(verdict_without_values()), Err("529 overloaded".to_owned())]);
    let (handler, _) = harness(&f, model);

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "failed");
    assert!(stored.error.unwrap().contains("529"));
    assert_eq!(
        f.db.pr_review_guide_rejected_reply(&attempt.id).unwrap(),
        Some(verdict_without_values())
    );
}

/// What the app's Retry does for a treated family.
fn retry(f: &Fixture) -> PrReviewGuideAttempt {
    let version = boss_review_guide::SINGLE_CALL_PROMPT_VERSION;
    let runner = GuideRunner::SingleCall {
        model: "fake-model",
        prompt_version: version,
    };
    match f.db.retry_pr_review_guide_on(&f.root, None, version, runner).unwrap() {
        RetryReviewGuideOutcome::Created(attempt) => attempt,
        other => panic!("expected a new attempt, got {other:?}"),
    }
}

#[tokio::test]
async fn a_retry_starts_from_the_rejected_reply_and_recovers() {
    let f = Fixture::new();
    f.started_attempt();
    // Every call of the first attempt is refused; the Retry's first is not.
    let replies = std::iter::repeat_n(Ok(verdict_without_values()), 1 + SINGLE_CALL_CORRECTION_LIMIT)
        .chain([Ok(VALID_GUIDE.to_owned())]);
    let model = ScriptedModel::new(replies);
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;

    let second = retry(&f);
    run_to_completion(&handler).await;

    let stored = f.attempt(&second.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let prompts = model.prompts();
    let retried = prompts.last().unwrap();
    assert_ne!(retried, &prompts[0], "a Retry must not resend the request that failed");
    assert!(retried.contains("an earlier attempt"), "{retried}");
    assert!(retried.contains(&verdict_without_values()), "{retried}");
    assert!(retried.contains("each quantity must show"), "{retried}");

    // Once an attempt has succeeded there is nothing left to correct.
    retry(&f);
    run_to_completion(&handler).await;
    assert_eq!(model.prompts().last().unwrap(), &prompts[0]);
}

#[tokio::test]
async fn with_correction_off_only_wording_is_regenerated_and_a_retry_starts_afresh() {
    let f = Fixture::new();
    f.flags.set(REVIEW_GUIDE_SINGLE_CALL_CORRECTION_FLAG, false).unwrap();
    let first = f.started_attempt();
    let model = ScriptedModel::new([Ok(verdict_without_values())]);
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;

    assert_eq!(model.prompts().len(), 1);
    let error = f.attempt(&first.id).error.unwrap();
    assert!(error.starts_with("the reply was not a valid guide: "), "{error}");

    retry(&f);
    run_to_completion(&handler).await;
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0], prompts[1]);
}

const DETERMINISM_PR_BODY: &str = "## Summary

Make `widget_sync_test` deterministic. It waited on wall-clock time and failed under load.

## Evidence

| run | passed | pass rate |
| --- | --- | --- |
| before | 37/50 | 74% |
| after | 200/200 | 100% |

| run | test duration |
| --- | --- |
| before | 4.1 s |
| after | 0.3 s |
";

#[tokio::test]
async fn a_test_determinism_pr_with_pass_rate_tables_gets_a_guide_without_a_verdict() {
    let f = Fixture::with_pr_body(Some(DETERMINISM_PR_BODY));
    let attempt = f.started_attempt();
    let refused = VALID_GUIDE.replace(
        "No validation reported.",
        "Verdict: faster — pass rate 74% to 100%, and the test is quicker",
    );
    let corrected = VALID_GUIDE.replace(
        "No validation reported.",
        "The test passed 200 of 200 runs, up from 37 of 50.",
    );
    let model = ScriptedModel::new([Ok(refused), Ok(corrected)]);
    let (handler, _) = harness(&f, model.clone());

    run_to_completion(&handler).await;

    let stored = f.attempt(&attempt.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let prompts = model.prompts();
    assert!(prompts[0].contains("| before | 37/50 | 74% |"), "{}", prompts[0]);
    assert!(model.systems()[0].contains("A non-performance PR must have no `Verdict:` line"),);
    assert!(prompts[1].contains("delete the `Verdict:` line"), "{}", prompts[1]);
}

fn seed_v5_attempt(f: &Fixture) -> PrReviewGuideAttempt {
    let attempt = f.started_attempt();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_attempts SET prompt_version = 'review-guide-single-call-v5' WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    f.attempt(&attempt.id)
}

#[tokio::test]
async fn a_recovered_v5_attempt_runs_and_publishes_under_the_current_prompt() {
    let f = Fixture::new();
    let seeded = seed_v5_attempt(&f);
    let model = ScriptedModel::new([Ok(VALID_GUIDE.to_owned())]);
    let (handler, _) = harness(&f, model.clone());

    run_to_completion(&handler).await;

    let stored = f.attempt(&seeded.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    assert_eq!(stored.prompt_version, boss_review_guide::SINGLE_CALL_PROMPT_VERSION);
    assert_eq!(
        model.systems(),
        vec![boss_review_guide::SINGLE_CALL_INSTRUCTIONS.to_owned()]
    );
    let prompts = model.prompts();
    assert!(prompts[0].contains("### Numbered patches"), "{}", prompts[0]);
    assert!(prompts[0].contains("### Linkable sources"), "{}", prompts[0]);
    let usage: serde_json::Value = serde_json::from_str(&stored.provider_usage_json.unwrap()).unwrap();
    assert_eq!(usage["prompt_version"], boss_review_guide::SINGLE_CALL_PROMPT_VERSION);
    let summary = f.db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    let version =
        f.db.get_pr_review_guide_version(summary.readable_version_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
    assert_eq!(version.prompt_version, boss_review_guide::SINGLE_CALL_PROMPT_VERSION);
}

#[tokio::test]
async fn a_rejected_reply_from_a_recovered_v5_attempt_is_corrected_by_the_retry() {
    let f = Fixture::new();
    let seeded = seed_v5_attempt(&f);
    let replies = std::iter::repeat_n(Ok(verdict_without_values()), 1 + SINGLE_CALL_CORRECTION_LIMIT)
        .chain([Ok(VALID_GUIDE.to_owned())]);
    let model = ScriptedModel::new(replies);
    let (handler, _) = harness(&f, model.clone());
    run_to_completion(&handler).await;

    let first = f.attempt(&seeded.id);
    assert_eq!(first.status, "failed");
    assert_eq!(first.prompt_version, boss_review_guide::SINGLE_CALL_PROMPT_VERSION);

    let second = retry(&f);
    run_to_completion(&handler).await;

    let stored = f.attempt(&second.id);
    assert_eq!(stored.status, "succeeded", "{:?}", stored.error);
    let prompts = model.prompts();
    let retried = prompts.last().unwrap();
    assert!(retried.contains("an earlier attempt"), "{retried}");
    assert!(retried.contains(&verdict_without_values()), "{retried}");
    assert!(retried.contains("each quantity must show"), "{retried}");
}
