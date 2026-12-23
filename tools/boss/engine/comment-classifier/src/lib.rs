//! Detached-async LLM intent classifier wired off `CommentsCreate` — Phase 1
//! task 1a of `comment-triggered-document-revisions.md` ("intent columns +
//! async classifier plumbing"). A cheap, single-shot Claude call that reads
//! one comment's body + anchor and returns one of `revision` / `question`
//! plus a confidence score.
//!
//! Scoping this call to the comment itself (not the full document, not repo
//! context) matches the design's framing: "a fast, cheap, single-call step,
//! not the answer agent" (§ "The classifier (P1 — foundation)"). Which
//! artifact kinds are eligible for classification (the `resolve_doc_owner`
//! scope guard) and what routes on the result (the nudge / answer-agent
//! dispatch) are separate, later-phase tasks — this module only produces
//! the label.
//!
//! Mirrors `crate::attentions_detector`'s backstop-call shape (dedicated
//! billing bucket, JSON-only prompt, `serde_json` parse of the reply) —
//! this is a classification call, not a doc-rewrite call, so it has no need
//! for length/diff sanity checks. Where the call goes — endpoint, model and
//! credential — comes from the engine's `UtilityModel` seam
//! ([`boss_engine_utility_model`]), configured independently of any work
//! item's driver; transport goes through the shared [`boss_claude_client`]
//! pipeline like every other Claude call in the engine.

use std::time::Duration;

use serde::Deserialize;

use boss_protocol::{CommentAnchor, CommentThreadEntry, INTENT_QUESTION, INTENT_REVISION};

use boss_claude_client::{self as claude_client, Message, MessagesRequest};
use boss_engine_utility_model::{UtilityAttribution, UtilityCall};

// The model is no longer pinned here: it comes from the engine's
// `UtilityModel` provider via `UtilityTask::CommentIntent`, whose default is
// the current Haiku — design § "Per-comment LLM cost/latency at scale" calls
// for "a small/cheap model-appropriate call", matching the cheap-classification
// precedent in `live_status.rs`. The provider also still honours this
// feature's `BOSS_INTENT_CLASSIFIER_API_KEY` billing bucket.

/// The reply is one small JSON object. Adaptive thinking shares this budget
/// on Haiku 5.5, so the ceiling leaves room for a thinking block plus the
/// object.
const CLASSIFIER_MAX_TOKENS: u32 = 1024;
/// Design § "The classifier": "a few-hundred-ms-to-low-seconds LLM round
/// trip." 30s is a generous ceiling for a call this small — the create
/// request itself never waits on this (it runs detached).
const CLASSIFIER_TIMEOUT: Duration = Duration::from_secs(30);
/// Retry attempts for a single classification (transport failure, non-2xx,
/// or an unparseable/invalid reply) before giving up. A transient hiccup
/// (rate limit, brief 5xx, one malformed reply) shouldn't abandon a comment
/// to an indefinite "classifying" state on the first miss — see
/// `crate::app::comments::spawn_comment_classifier`, whose caller records a
/// terminal failure only after this is exhausted.
const CLASSIFIER_MAX_ATTEMPTS: u32 = 3;
/// Delay between retry attempts. Small and fixed — this is a detached
/// background call, not on any request's critical path, so there's no need
/// for backoff/jitter at this volume.
const CLASSIFIER_RETRY_DELAY: Duration = Duration::from_secs(2);

/// The classifier's raw JSON reply shape.
#[derive(Deserialize)]
struct ClassifyReply {
    intent: String,
    confidence: f64,
}

/// A validated classification outcome.
#[derive(Debug)]
pub struct Classification {
    pub intent: String,
    pub confidence: f64,
}

/// What the classifier is looking at. Document comments want a doc edit;
/// pull-request comments want an implementation/test change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifierSubject {
    Document,
    PullRequest,
}

impl ClassifierSubject {
    pub fn from_artifact_kind(kind: &str) -> Self {
        if kind == "pr_review_guide" {
            Self::PullRequest
        } else {
            Self::Document
        }
    }
}

fn build_prompt(body: &str, anchor: &CommentAnchor, subject: ClassifierSubject) -> String {
    let (target, revision_rubric, question_rubric) = match subject {
        ClassifierSubject::Document => (
            "a design/investigation document",
            "wants the doc changed — anything from a clear, small, actionable \
instruction (e.g. \"typo, should be X\", \"reword this sentence\", \"add a link to Y \
here\") to a substantive change that isn't a one-line edit (e.g. \"this section needs \
a new alternative considered\", \"rethink this approach\", \"this whole section is \
missing an important case\")",
            "asks something rather than asking for an edit (e.g. \"why did you \
choose X over Y?\", \"what does this mean?\", \"does this handle Z?\"). Not a \
request to change the doc",
        ),
        ClassifierSubject::PullRequest => (
            "a PR review guide (an explanation of a pull request). Feedback targets the PR implementation, not the guide prose",
            "wants the PR implementation or tests changed (e.g. \"this retry should stop on permission errors\", \"add a test for the empty-input case\", \"the guide describes X but the code should do Y\")",
            "asks something about the current or described behavior rather than asking for an implementation change (e.g. \"why did you choose X over Y?\", \"does this handle Z?\"). Not a request to change the PR",
        ),
    };
    format!(
        "You classify a reviewer's comment on {target} into \
exactly one of two intents:\n\
\n\
- \"revision\": {revision_rubric}.\n\
- \"question\": {question_rubric}.\n\
\n\
Quoted section from the document (the highlighted span, with surrounding context):\n\
> {prefix}[[{exact}]]{suffix}\n\
\n\
Comment:\n\
> {body}\n\
\n\
Respond with ONLY a JSON object — no explanation, no markdown fences — of the exact \
shape: {{\"intent\": \"revision\"|\"question\", \"confidence\": \
<number between 0.0 and 1.0>}}. Do not wrap the JSON in a code fence.",
        prefix = anchor.prefix,
        exact = anchor.exact,
        suffix = anchor.suffix,
        body = body,
    )
}

/// Render a follow-up reply's classification prompt (P3c "Reclassifying
/// follow-ups"): the same two-intent rubric as [`build_prompt`], but with
/// the original comment plus the thread's prior turns as context ahead of
/// the reply actually being classified — design § "The classifier":
/// "for a reply — the prior thread turns."
fn build_followup_prompt(
    original_body: &str,
    anchor: &CommentAnchor,
    thread: &[CommentThreadEntry],
    followup_body: &str,
    subject: ClassifierSubject,
) -> String {
    let mut thread_block = String::new();
    for entry in thread {
        thread_block.push_str(&format!("{} ({}):\n{}\n\n", entry.entry_kind, entry.author, entry.body));
    }
    let (target, revision_rubric, question_rubric) = match subject {
        ClassifierSubject::Document => (
            "a design/investigation document comment",
            "wants the doc changed — anything from a clear, small, actionable \
instruction (e.g. \"typo, should be X\", \"reword this sentence\", \"add a link to Y \
here\") to a substantive change that isn't a one-line edit (e.g. \"this section needs \
a new alternative considered\", \"rethink this approach\", \"this whole section is \
missing an important case\")",
            "asks something rather than asking for an edit (e.g. \"why did you \
choose X over Y?\", \"what does this mean?\", \"does this handle Z?\"). Not a \
request to change the doc",
        ),
        ClassifierSubject::PullRequest => (
            "a PR review-guide comment (feedback targets the PR implementation)",
            "wants the PR implementation or tests changed",
            "asks something rather than asking for an implementation change",
        ),
    };
    format!(
        "You classify a reviewer's follow-up reply in an ongoing thread on {target}, into exactly one of two intents:\n\
\n\
- \"revision\": {revision_rubric}.\n\
- \"question\": {question_rubric}.\n\
\n\
Quoted section from the document (the highlighted span, with surrounding context):\n\
> {prefix}[[{exact}]]{suffix}\n\
\n\
Original comment:\n\
> {original_body}\n\
\n\
Prior thread on this comment:\n\
{thread_block}\n\
Follow-up reply to classify:\n\
> {followup_body}\n\
\n\
Respond with ONLY a JSON object — no explanation, no markdown fences — of the exact \
shape: {{\"intent\": \"revision\"|\"question\", \"confidence\": \
<number between 0.0 and 1.0>}}. Do not wrap the JSON in a code fence.",
        prefix = anchor.prefix,
        exact = anchor.exact,
        suffix = anchor.suffix,
    )
}

/// Shared call plumbing for [`classify`] and [`classify_followup`]: send the
/// prompt, parse and validate the reply. Returns `Err(message)` on any
/// failure (transport, non-2xx, malformed/invalid reply) — callers log and
/// leave the comment's state unchanged; there is no retry in this phase.
async fn call_classifier(
    call: &UtilityCall,
    attribution: &UtilityAttribution,
    prompt: String,
) -> Result<Classification, String> {
    let request = classifier_request(&call.model, prompt);
    let config = call.config(CLASSIFIER_TIMEOUT, attribution.clone());

    let response = claude_client::send_messages(&call.api_key, &request, &config)
        .await
        .map_err(|e| e.to_string())?;

    classification_from_response(&response)
}

/// Messages API body for one comment-intent classification.
pub fn classifier_request(model: &str, prompt: String) -> MessagesRequest {
    MessagesRequest::builder()
        .model(model)
        .max_tokens(CLASSIFIER_MAX_TOKENS)
        .messages(vec![Message::user(prompt)])
        .maybe_output_config(claude_client::low_effort_output_config(model))
        .build()
}

/// Interpret one Messages API response. A `refusal` or `max_tokens` stop
/// is unavailable, not an empty classification.
fn classification_from_response(response: &claude_client::MessagesResponse) -> Result<Classification, String> {
    if let Some(stop_reason) = response.unavailable_stop_reason() {
        return Err(unavailable_error(stop_reason));
    }
    parse_classifier_reply(response.first_text().unwrap_or_default())
}

fn unavailable_error(stop_reason: &str) -> String {
    format!("model stopped with stop_reason={stop_reason}")
}

fn is_unavailable_error(err: &str) -> bool {
    err.starts_with("model stopped with stop_reason=")
}

/// The pure parse+validate step of a classifier call: turn the model's raw
/// reply text into a validated [`Classification`], independent of transport.
/// Kept as a standalone helper so its decision behavior (empty-reply,
/// malformed-JSON, unknown-intent, confidence clamping) is unit-testable
/// without a network call. [`call_classifier`] invokes it on the response
/// text — its observable behavior must match what lived inline before,
/// except that a fenced/prose-wrapped reply is now tolerated rather than
/// treated as malformed JSON (see
/// [`boss_engine_utils::json_extract::extract_json_object`]).
fn parse_classifier_reply(text: &str) -> Result<Classification, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Anthropic returned an empty response".to_owned());
    }

    let candidate = boss_engine_utils::json_extract::extract_json_object(text);
    let reply: ClassifyReply = serde_json::from_str(candidate)
        .map_err(|e| format!("failed to parse classifier JSON reply: {e} (raw: {text})"))?;

    match reply.intent.as_str() {
        INTENT_REVISION | INTENT_QUESTION => {}
        other => return Err(format!("classifier returned unknown intent: {other}")),
    }

    Ok(Classification {
        intent: reply.intent,
        confidence: reply.confidence.clamp(0.0, 1.0),
    })
}

/// Retry [`call_classifier`] up to [`CLASSIFIER_MAX_ATTEMPTS`] times, pausing
/// [`CLASSIFIER_RETRY_DELAY`] between attempts. Returns the last error once
/// exhausted — the caller (`spawn_comment_classifier` /
/// `spawn_followup_classifier`) treats that as the terminal outcome rather
/// than retrying further itself.
async fn call_classifier_with_retries(
    call: &UtilityCall,
    attribution: &UtilityAttribution,
    prompt: String,
) -> Result<Classification, String> {
    let mut last_err = String::new();
    for attempt in 1..=CLASSIFIER_MAX_ATTEMPTS {
        match call_classifier(call, attribution, prompt.clone()).await {
            Ok(classification) => return Ok(classification),
            Err(err) => {
                last_err = err;
                if is_unavailable_error(&last_err) {
                    return Err(last_err);
                }
                if attempt < CLASSIFIER_MAX_ATTEMPTS {
                    tokio::time::sleep(CLASSIFIER_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last_err)
}

/// Make a classification call for a fresh top-level comment, retrying
/// transient failures (see [`call_classifier_with_retries`]).
pub async fn classify(
    call: &UtilityCall,
    attribution: &UtilityAttribution,
    body: &str,
    anchor: &CommentAnchor,
    subject: ClassifierSubject,
) -> Result<Classification, String> {
    call_classifier_with_retries(call, attribution, build_prompt(body, anchor, subject)).await
}

/// Make a classification call for an operator's follow-up reply (P3c), with
/// the original comment and the thread's prior turns as context, retrying
/// transient failures (see [`call_classifier_with_retries`]). `subject`
/// selects document- vs PR-flavoured prompt text, matching the fresh-comment
/// classifier's [`classify`].
pub async fn classify_followup(
    call: &UtilityCall,
    attribution: &UtilityAttribution,
    original_body: &str,
    anchor: &CommentAnchor,
    thread: &[CommentThreadEntry],
    followup_body: &str,
    subject: ClassifierSubject,
) -> Result<Classification, String> {
    call_classifier_with_retries(
        call,
        attribution,
        build_followup_prompt(original_body, anchor, thread, followup_body, subject),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_prompt_contains_body_and_anchor() {
        let anchor = CommentAnchor {
            exact: "the retry logic".to_owned(),
            prefix: "before ".to_owned(),
            suffix: " after".to_owned(),
        };
        let prompt = build_prompt("why does this retry three times?", &anchor, ClassifierSubject::Document);
        assert!(prompt.contains("the retry logic"));
        assert!(prompt.contains("why does this retry three times?"));
        assert!(prompt.contains("revision"));
        assert!(prompt.contains("question"));
    }

    #[test]
    fn pull_request_prompt_targets_implementation() {
        let anchor = CommentAnchor {
            exact: "retry on transient failures".to_owned(),
            prefix: String::new(),
            suffix: String::new(),
        };
        let prompt = build_prompt(
            "stop immediately on permission errors",
            &anchor,
            ClassifierSubject::PullRequest,
        );
        assert!(prompt.contains("PR implementation"));
        assert!(!prompt.contains("design/investigation document"));
        assert!(prompt.contains("stop immediately on permission errors"));
    }

    #[test]
    fn classify_reply_parses_valid_json() {
        let raw = r#"{"intent": "question", "confidence": 0.92}"#;
        let reply: ClassifyReply = serde_json::from_str(raw).unwrap();
        assert_eq!(reply.intent, "question");
        assert_eq!(reply.confidence, 0.92);
    }

    #[test]
    fn build_followup_prompt_contains_original_thread_and_followup() {
        let anchor = CommentAnchor {
            exact: "the retry logic".to_owned(),
            prefix: "before ".to_owned(),
            suffix: " after".to_owned(),
        };
        let thread = vec![
            CommentThreadEntry::builder()
                .id("cte_1")
                .comment_id("cmt_1")
                .entry_kind("answer")
                .author("engine")
                .body("The retry backoff is exponential because…")
                .created_at("2026-01-01T00:00:00Z")
                .build(),
        ];
        let prompt = build_followup_prompt(
            "why does this retry three times?",
            &anchor,
            &thread,
            "ok, please document that in the doc then",
            ClassifierSubject::Document,
        );
        assert!(prompt.contains("the retry logic"));
        assert!(prompt.contains("why does this retry three times?"));
        assert!(prompt.contains("The retry backoff is exponential because…"));
        assert!(prompt.contains("ok, please document that in the doc then"));
        assert!(prompt.contains("revision"));
        assert!(prompt.contains("question"));
    }

    #[test]
    fn build_followup_prompt_handles_an_empty_thread() {
        let anchor = CommentAnchor {
            exact: "x".to_owned(),
            prefix: String::new(),
            suffix: String::new(),
        };
        let prompt = build_followup_prompt("original", &anchor, &[], "follow-up", ClassifierSubject::Document);
        assert!(prompt.contains("original"));
        assert!(prompt.contains("follow-up"));
    }

    #[test]
    fn parse_reply_rejects_an_empty_reply() {
        let err = parse_classifier_reply("").unwrap_err();
        assert_eq!(err, "Anthropic returned an empty response");
    }

    #[test]
    fn parse_reply_rejects_a_whitespace_only_reply() {
        let err = parse_classifier_reply("   \n\t ").unwrap_err();
        assert_eq!(err, "Anthropic returned an empty response");
    }

    #[test]
    fn parse_reply_rejects_malformed_json() {
        let err = parse_classifier_reply("not json at all").unwrap_err();
        assert!(err.contains("failed to parse classifier JSON reply"));
    }

    #[test]
    fn parse_reply_tolerates_a_json_fenced_reply() {
        let raw = "```json\n{\"intent\": \"question\", \"confidence\": 0.95}\n```";
        let classification = parse_classifier_reply(raw).unwrap();
        assert_eq!(classification.intent, "question");
        assert_eq!(classification.confidence, 0.95);
    }

    #[test]
    fn parse_reply_tolerates_a_bare_fenced_reply() {
        let raw = "```\n{\"intent\": \"revision\", \"confidence\": 0.8}\n```";
        let classification = parse_classifier_reply(raw).unwrap();
        assert_eq!(classification.intent, "revision");
    }

    #[test]
    fn parse_reply_tolerates_prose_wrapped_json() {
        let raw = "Here's the classification: {\"intent\": \"revision\", \"confidence\": 0.6} Hope that helps!";
        let classification = parse_classifier_reply(raw).unwrap();
        assert_eq!(classification.intent, "revision");
    }

    #[test]
    fn parse_reply_rejects_an_unrecognised_intent() {
        let err = parse_classifier_reply(r#"{"intent": "praise", "confidence": 0.9}"#).unwrap_err();
        assert_eq!(err, "classifier returned unknown intent: praise");
    }

    #[test]
    fn parse_reply_accepts_each_recognised_intent() {
        for intent in [INTENT_REVISION, INTENT_QUESTION] {
            let raw = format!(r#"{{"intent": "{intent}", "confidence": 0.5}}"#);
            let classification = parse_classifier_reply(&raw).unwrap();
            assert_eq!(classification.intent, intent);
        }
    }

    #[test]
    fn parse_reply_passes_an_in_range_confidence_through_unchanged() {
        let classification = parse_classifier_reply(r#"{"intent": "question", "confidence": 0.73}"#).unwrap();
        assert_eq!(classification.confidence, 0.73);
    }

    #[test]
    fn parse_reply_clamps_an_over_range_confidence_to_one() {
        let classification = parse_classifier_reply(r#"{"intent": "revision", "confidence": 1.5}"#).unwrap();
        assert_eq!(classification.confidence, 1.0);
    }

    #[test]
    fn parse_reply_clamps_a_negative_confidence_to_zero() {
        let classification = parse_classifier_reply(r#"{"intent": "revision", "confidence": -0.3}"#).unwrap();
        assert_eq!(classification.confidence, 0.0);
    }

    fn parse_response(value: serde_json::Value) -> claude_client::MessagesResponse {
        serde_json::from_value(value).expect("valid MessagesResponse")
    }

    #[test]
    fn classifier_request_omits_effort_for_haiku_4_5() {
        let body =
            serde_json::to_value(classifier_request("claude-haiku-4-5-20251001", "classify this".into())).unwrap();
        assert_eq!(body["model"], "claude-haiku-4-5-20251001");
        assert!(body.get("output_config").is_none(), "{body}");
    }

    #[test]
    fn classifier_request_is_haiku_5_5_safe() {
        let body = serde_json::to_value(classifier_request("claude-haiku-5-5", "classify this".into())).unwrap();
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["output_config"]["effort"], "low");
        assert!(body.get("temperature").is_none(), "{body}");
        assert!(body.get("top_p").is_none(), "{body}");
        assert!(body.get("top_k").is_none(), "{body}");
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["role"], "user");
    }

    #[test]
    fn classification_reads_text_after_a_thinking_block() {
        let response = parse_response(serde_json::json!({
            "content": [
                { "type": "thinking", "thinking": "", "signature": "sig" },
                { "type": "text", "text": "{\"intent\": \"question\", \"confidence\": 0.8}" }
            ],
            "stop_reason": "end_turn",
        }));
        let classification = classification_from_response(&response).unwrap();
        assert_eq!(classification.intent, INTENT_QUESTION);
        assert_eq!(classification.confidence, 0.8);
    }

    #[test]
    fn refusal_is_unavailable_not_an_empty_classification() {
        let response = parse_response(serde_json::json!({
            "content": [],
            "stop_reason": "refusal",
        }));
        let err = classification_from_response(&response).unwrap_err();
        assert_eq!(err, "model stopped with stop_reason=refusal");
        assert!(is_unavailable_error(&err));
    }

    #[test]
    fn max_tokens_stop_is_unavailable_not_an_empty_classification() {
        let response = parse_response(serde_json::json!({
            "content": [{ "type": "thinking", "thinking": "" }],
            "stop_reason": "max_tokens",
        }));
        let err = classification_from_response(&response).unwrap_err();
        assert_eq!(err, "model stopped with stop_reason=max_tokens");
    }
}
