use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_engine_utility_model::{UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
use serde_json::{Value, json};

use super::*;
use crate::source::SourceFetcher;

const PR_URL: &str = "https://github.com/acme/widget/pull/1";

struct Fetcher;

fn comparison(base: &str, patch: &str) -> Value {
    json!({"merge_base_commit": {"sha": base}, "files": [{
        "filename": "src/feature.rs", "status": "modified", "patch": patch, "additions": 1, "deletions": 1
    }]})
}

fn example_comparison(base: &str, patch: &str) -> Value {
    let files: Vec<Value> = ["path/a.rs", "path/b.rs"]
        .into_iter()
        .map(|path| {
            json!({
                "filename": path, "status": "modified", "patch": patch, "additions": 1, "deletions": 1
            })
        })
        .collect();
    json!({"merge_base_commit": {"sha": base}, "files": files})
}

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
        Ok(if head == "repaired" {
            comparison("base-new", "@@ -1 +1 @@\n-a\n+c")
        } else {
            comparison("base-old", "@@ -1 +1 @@\n-a\n+b")
        })
    }
}

struct ReviewFixFetcher;

#[async_trait]
impl SourceFetcher for ReviewFixFetcher {
    async fn metadata(&self, _pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Review fix")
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
            ("base-new", "@@ -1 +1 @@\n-old\n+clarified")
        } else {
            ("base-old", "@@ -1 +1 @@\n-old\n+new")
        };
        Ok(json!({"merge_base_commit": {"sha": base}, "files": [{
            "filename": "docs/a.txt", "status": "modified", "patch": patch, "additions": 1, "deletions": 1
        }]}))
    }
}

struct ExampleFetcher;

#[async_trait]
impl SourceFetcher for ExampleFetcher {
    async fn metadata(&self, _pr_url: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Repair review")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("base-new")
            .head_sha("repaired")
            .changed_files(2u64)
            .build())
    }

    async fn compare(&self, _repository: &str, _base: &str, head: &str) -> Result<Value, SourceError> {
        Ok(if head == "repaired" {
            example_comparison("base-new", "@@ -1 +1 @@\n-a\n+c")
        } else {
            example_comparison("base-old", "@@ -1 +1 @@\n-a\n+b")
        })
    }
}

/// Submits its scripted answers in order until the check accepts one, the way a
/// run corrects itself. Each answer is a patch over a well-formed one.
struct ScriptedAgent {
    enabled: bool,
    answers: Vec<Value>,
    refusals: Mutex<Vec<SubmissionRefusal>>,
    prompts: Mutex<Vec<String>>,
}

impl ScriptedAgent {
    fn new(answers: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            enabled: true,
            answers,
            refusals: Mutex::default(),
            prompts: Mutex::default(),
        })
    }
}

#[async_trait]
impl RepairReviewAgent for ScriptedAgent {
    fn enabled(&self) -> bool {
        self.enabled
    }

    async fn review(&self, request: RepairReviewRequest) -> Result<AcceptedReview, String> {
        self.prompts.lock().unwrap().push(request.user_prompt);
        for overrides in &self.answers {
            let mut payload = json!({
                "approved_head": request.binding.approved_head,
                "repaired_head": request.binding.repaired_head,
                "comparison_digest": request.binding.comparison_digest,
                "decision": "equivalent",
                "verdict": "The repair preserves the approved behavior.",
                "differences": [],
                "primary_concern": "",
                "files": ["src/feature.rs"],
            });
            for (key, value) in overrides.as_object().expect("answer overrides are an object") {
                payload[key] = value.clone();
            }
            match request.check.check(&payload.to_string()) {
                Ok(accepted) => return Ok(accepted),
                Err(refusal) => self.refusals.lock().unwrap().push(refusal),
            }
        }
        Err("the run ended without an accepted submission".into())
    }
}

async fn assess_with(fetcher: &dyn SourceFetcher, agent: &Arc<ScriptedAgent>) -> Result<Decision, TransientFailure> {
    LiveRepairReview::new()
        .with_workspace_snapshots_enabled(|| false)
        .with_lockfile_verification_enabled(|| false)
        .with_main_snapshot_recovery_enabled(|| false)
        .with_main_aware_enabled(|| false)
        .with_repair_review_agent(agent.clone())
        .assess_for_merge_intent_with(fetcher, PR_URL, "approved", "repaired", &RepairReviewContext::default())
        .await
}

async fn assess(agent: &Arc<ScriptedAgent>) -> Result<Decision, TransientFailure> {
    assess_with(&Fetcher, agent).await
}

#[tokio::test]
async fn an_accepted_equivalent_answer_passes() {
    let agent = ScriptedAgent::new(vec![json!({})]);
    let decision = assess(&agent).await.unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(agent.refusals.lock().unwrap().is_empty());
    let prompts = agent.prompts.lock().unwrap();
    let data = prompts[0].find("untrusted source data").unwrap();
    assert!(prompts[0].find("propose merge-intent-review").unwrap() < data);
}

#[tokio::test]
async fn the_files_example_is_in_the_instructions_and_passes_real_validation() {
    let example = crate::agent::FILES_EXAMPLE;
    let files: Value = serde_json::from_str(example).expect("the example is a JSON array");
    let agent = ScriptedAgent::new(vec![json!({"files": files})]);
    let decision = assess_with(&ExampleFetcher, &agent).await.unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(agent.refusals.lock().unwrap().is_empty());
    assert!(agent.prompts.lock().unwrap()[0].contains(example));
}

#[tokio::test]
async fn an_accepted_needs_review_answer_blocks() {
    let agent = ScriptedAgent::new(vec![json!({
        "decision": "needs_review",
        "verdict": "The repair changes what the feature returns.",
        "differences": [{"file": "src/feature.rs", "kind": "behavior_change", "detail": "returns a different value"}],
        "primary_concern": "The returned value changed.",
    })]);
    let decision = assess(&agent).await.unwrap();
    let Decision::StructuredNeedsReview(review) = decision else {
        panic!("expected a hold, got {decision:?}");
    };
    assert_eq!(review.items.len(), 1);
    assert_eq!(review.items[0].file, "src/feature.rs");
}

#[tokio::test]
async fn an_invalid_answer_is_refused_and_the_correction_decides() {
    let agent = ScriptedAgent::new(vec![json!({"files": ["src/elsewhere.rs"]}), json!({})]);
    let decision = assess(&agent).await.unwrap();
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    let refusals = agent.refusals.lock().unwrap();
    assert!(
        matches!(&refusals[..], [SubmissionRefusal::Invalid(message)] if message.contains("src/elsewhere.rs")),
        "got {refusals:?}"
    );
    assert_eq!(agent.prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_answer_about_another_head_or_comparison_never_approves() {
    let agent = ScriptedAgent::new(vec![
        json!({"repaired_head": "older"}),
        json!({"approved_head": "older"}),
        json!({"comparison_digest": "0000"}),
    ]);
    let failure = assess(&agent).await.unwrap_err();
    assert!(failure.0.contains("without an accepted submission"), "{}", failure.0);
    let refusals = agent.refusals.lock().unwrap();
    assert_eq!(refusals.len(), 3);
    assert!(
        refusals
            .iter()
            .all(|refusal| matches!(refusal, SubmissionRefusal::NotCurrent(_)))
    );
}

#[tokio::test]
async fn a_run_without_an_answer_is_an_unavailable_model() {
    let agent = ScriptedAgent::new(Vec::new());
    assert!(assess(&agent).await.is_err());
    assert_eq!(agent.prompts.lock().unwrap().len(), 1, "one run per assessment");
}

/// A provider with no credential, so the structured call cannot reach the network.
#[derive(Debug)]
struct NoCredentials;

impl UtilityModel for NoCredentials {
    fn provider_id(&self) -> &str {
        "test"
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Err(UtilityModelError::NoCredentials {
            task,
            provider: "test".into(),
            tried: Vec::new(),
        })
    }
}

#[tokio::test]
async fn a_disabled_agent_is_not_run_and_the_structured_call_answers() {
    boss_engine_utility_model::install(Arc::new(NoCredentials));
    let mut agent = ScriptedAgent::new(vec![json!({})]);
    Arc::get_mut(&mut agent).unwrap().enabled = false;
    let decision = assess(&agent).await.unwrap();
    // What the structured call does without a key: hold for a person.
    assert!(!matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(agent.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_review_fix_uses_the_agent_path_for_one_pass_and_one_hold() {
    let context = ReviewFixContext {
        finding_files: vec!["docs/a.txt".into()],
        finding_summaries: vec!["Clarify the retry wording".into()],
    };
    let review = |agent: &Arc<ScriptedAgent>| {
        let agent = agent.clone();
        let context = context.clone();
        async move {
            LiveRepairReview::new()
                .with_workspace_snapshots_enabled(|| false)
                .with_lockfile_verification_enabled(|| false)
                .with_main_snapshot_recovery_enabled(|| false)
                .with_main_aware_enabled(|| false)
                .with_repair_review_agent(agent)
                .assess_review_fix_with(&ReviewFixFetcher, PR_URL, "approved", "repaired", &context)
                .await
                .unwrap()
        }
    };

    let passing = ScriptedAgent::new(vec![json!({"files": ["docs/a.txt"]})]);
    let decision = review(&passing).await;
    assert!(matches!(decision, Decision::Equivalent(_)), "got {decision:?}");
    assert!(passing.refusals.lock().unwrap().is_empty());

    let holding = ScriptedAgent::new(vec![json!({
        "decision": "needs_review",
        "verdict": "The retry wording change also alters behavior.",
        "differences": [{
            "file": "docs/a.txt",
            "kind": "behavior_change",
            "detail": "The clarification changes what the retry message promises"
        }],
        "primary_concern": "The wording change needs the owner's review.",
        "files": ["docs/a.txt"],
    })]);
    let decision = review(&holding).await;
    assert!(
        matches!(decision, Decision::StructuredNeedsReview(_)),
        "got {decision:?}"
    );
    assert!(holding.refusals.lock().unwrap().is_empty());
}
