//! A reusable forced-tool-call structured-output helper over the shared
//! [`boss_claude_client`] pipeline.
//!
//! Several engine features need the same thing: force the model to emit a
//! *typed* structured value by defining a single tool whose `input_schema` is
//! the target shape, forcing that tool with `tool_choice`, and deserialising
//! the tool's `input` straight into a Rust type — never parsing free-form
//! prose. The crate provides request shaping, response extraction, and typed
//! error mapping for callers that supply their own schema and prompts.
//!
//! The crate sits below engine `core` and feature crates: it may import
//! [`boss_claude_client`], and those crates may import this one. Nothing here
//! may import from `core` or from a feature crate.
//!
//! ## What it owns vs. what the caller owns
//!
//! This helper owns the *mechanics* of a forced tool call: assembling the
//! `tools` / `tool_choice` blocks, sending via [`boss_claude_client`], pulling
//! the forced tool's `input` out of the response, and mapping the shared
//! [`ClaudeError`](boss_claude_client::ClaudeError) taxonomy into a typed
//! [`StructuredCallOutcome`]. The caller owns its *feature*: the model, token
//! budget, effort, system prompt, user prompt, tool name/description, the JSON
//! schema, the [`CallConfig`] (timeout + retry), and all post-validation of the
//! deserialised value. It stays a pure transform — no DB, no config, no writes.

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use boss_claude_client::{self as claude_client, CallConfig, ClaudeError, Message, MessagesRequest, MessagesResponse};
use boss_engine_utils::string_clip::clip_to_bytes;

/// Everything one forced-tool-call needs, minus transport config (that is the
/// [`CallConfig`]). Uses `#[derive(bon::Builder)]` per the repo's giant-struct
/// convention so an additive field never forces every construction site to
/// change; callers may also use a struct literal since every field is public.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct StructuredCall {
    /// Concrete model id (e.g. `claude-haiku-4-5-20251001`). The Messages API
    /// needs a concrete id, not a `--model` alias.
    pub model: String,
    /// Output token ceiling for the reply.
    pub max_tokens: u32,
    /// `output_config.effort` (`"high"`, …). `None` omits the block.
    pub effort: Option<String>,
    /// System prompt. `None` omits it.
    pub system: Option<String>,
    /// The single user-turn prompt carrying the rendered input.
    pub user_prompt: String,
    /// Name of the forced tool; must match the name used to extract the reply.
    pub tool_name: String,
    /// One-line tool description shown to the model alongside the schema.
    pub tool_description: String,
    /// JSON Schema for the tool's `input` — the structured-output contract.
    pub input_schema: Value,
}

/// Distinguishable outcomes for one structured call, separating unavailable
/// credentials, transient API/transport failures, and invalid response contracts.
#[derive(Debug, Clone)]
pub enum StructuredCallOutcome<T> {
    /// The forced tool call deserialised cleanly into `T`.
    Success(T),
    /// No API key was supplied; no network call was made.
    NoApiKey,
    /// Anthropic returned a non-2xx response. `status` is the numeric code;
    /// `snippet` is the first ~200 chars of the body.
    ApiError { status: u16, snippet: String },
    /// The HTTP client failed before/while getting a response (timeout, TLS,
    /// DNS, connection reset).
    Transport(String),
    /// A response could not be decoded, the model did not call the tool, or the tool
    /// `input` did not deserialise into `T`. A validation failure, not a
    /// transport error.
    InvalidOutput(String),
}

impl<T> StructuredCallOutcome<T> {
    /// Short stable tag for logs / audit rows.
    pub fn tag(&self) -> &'static str {
        match self {
            StructuredCallOutcome::Success(_) => "success",
            StructuredCallOutcome::NoApiKey => "no_api_key",
            StructuredCallOutcome::ApiError { .. } => "api_error",
            StructuredCallOutcome::Transport(_) => "transport_error",
            StructuredCallOutcome::InvalidOutput(_) => "invalid_output",
        }
    }

    /// Human-readable detail for logs. `Success` carries no `T`-specific detail
    /// (that would need a `Display` bound); the caller logs the value itself.
    pub fn detail(&self) -> String {
        match self {
            StructuredCallOutcome::Success(_) => "structured output received".to_owned(),
            StructuredCallOutcome::NoApiKey => "ANTHROPIC_API_KEY not configured on the engine".to_owned(),
            StructuredCallOutcome::ApiError { status, snippet } => {
                format!("anthropic returned {status}: {snippet}")
            }
            StructuredCallOutcome::Transport(err) => err.clone(),
            StructuredCallOutcome::InvalidOutput(err) => err.clone(),
        }
    }

    /// Whether retrying the same call could plausibly succeed. Mirrors
    /// [`ClaudeError::is_retryable`]: HTTP 429, any 5xx, and transport failures
    /// are transient. A missing key, a 4xx, or an off-schema tool payload will
    /// not change on retry of this request.
    pub fn is_transient(&self) -> bool {
        match self {
            StructuredCallOutcome::ApiError { status, .. } => *status == 429 || (500..=599).contains(status),
            StructuredCallOutcome::Transport(_) => true,
            StructuredCallOutcome::Success(_)
            | StructuredCallOutcome::NoApiKey
            | StructuredCallOutcome::InvalidOutput(_) => false,
        }
    }
}

/// Assemble the typed [`MessagesRequest`] for a forced tool call. Public so
/// callers and tests can inspect the exact request the model will see.
pub fn build_request(spec: &StructuredCall) -> MessagesRequest {
    MessagesRequest::builder()
        .model(spec.model.as_str())
        .max_tokens(spec.max_tokens)
        .maybe_system(spec.system.clone())
        .messages(vec![Message::user(spec.user_prompt.clone())])
        // A single forced tool call IS the structured-output mechanism: the
        // model must call `tool_name`, whose `input` is the target type.
        .tools(json!([{
            "name": spec.tool_name,
            "description": spec.tool_description,
            "input_schema": spec.input_schema,
        }]))
        .tool_choice(json!({ "type": "tool", "name": spec.tool_name }))
        .maybe_output_config(spec.effort.as_ref().map(|e| json!({ "effort": e })))
        .build()
}

/// Run one structured call and deserialise the forced tool's output into `T`.
///
/// `api_key` is passed in (not read from config) so this stays a pure transform
/// — a `None` key short-circuits to [`StructuredCallOutcome::NoApiKey`] without
/// a network call. The shared [`boss_claude_client`] pipeline owns retry/backoff
/// per `config`.
pub async fn structured_call<T: DeserializeOwned>(
    api_key: Option<&str>,
    spec: &StructuredCall,
    config: &CallConfig,
) -> StructuredCallOutcome<T> {
    structured_call_impl(api_key, spec, config, false).await
}

/// Retain rejected model output for a separate diagnostic detail view.
/// Callers must not display `InvalidOutput` as a compact user-facing summary.
pub async fn structured_call_with_diagnostics<T: DeserializeOwned>(
    api_key: Option<&str>,
    spec: &StructuredCall,
    config: &CallConfig,
) -> StructuredCallOutcome<T> {
    structured_call_impl(api_key, spec, config, true).await
}

async fn structured_call_impl<T: DeserializeOwned>(
    api_key: Option<&str>,
    spec: &StructuredCall,
    config: &CallConfig,
    retain_output: bool,
) -> StructuredCallOutcome<T> {
    let Some(api_key) = api_key else {
        return StructuredCallOutcome::NoApiKey;
    };
    let request = build_request(spec);
    match claude_client::send_messages(api_key, &request, config).await {
        Ok(response) => {
            let outcome = output_from_response(&response, &spec.tool_name);
            if retain_output {
                with_raw_output(outcome, &response)
            } else {
                outcome
            }
        }
        Err(err) => outcome_from_error(err),
    }
}

/// Pull the forced tool call's `input` out of the response and deserialise it
/// into `T`. A missing tool call or a schema mismatch is
/// [`StructuredCallOutcome::InvalidOutput`].
fn output_from_response<T: DeserializeOwned>(response: &MessagesResponse, tool_name: &str) -> StructuredCallOutcome<T> {
    let Some(input) = response.tool_use_input(tool_name) else {
        return StructuredCallOutcome::InvalidOutput(format!("model did not call the {tool_name} tool"));
    };
    match serde_json::from_value::<T>(input.clone()) {
        Ok(value) => StructuredCallOutcome::Success(value),
        Err(err) => {
            StructuredCallOutcome::InvalidOutput(format!("tool input did not match the expected schema: {err}"))
        }
    }
}

fn with_raw_output<T>(outcome: StructuredCallOutcome<T>, response: &MessagesResponse) -> StructuredCallOutcome<T> {
    match outcome {
        StructuredCallOutcome::InvalidOutput(error) => {
            let raw: Vec<Value> = response
                .content
                .iter()
                .map(|block| {
                    json!({
                        "type": block.block_type, "text": block.text, "name": block.name, "input": block.input,
                    })
                })
                .collect();
            StructuredCallOutcome::InvalidOutput(format!("{error}\nUnvalidated model output: {}", json!(raw)))
        }
        other => other,
    }
}

/// Map a shared [`ClaudeError`] while preserving its retry classification.
fn outcome_from_error<T>(err: ClaudeError) -> StructuredCallOutcome<T> {
    match err {
        ClaudeError::Api { status, body } => StructuredCallOutcome::ApiError {
            status,
            snippet: clip_to_bytes(&body, ERROR_SNIPPET_MAX_BYTES),
        },
        ClaudeError::Transport(msg) => StructuredCallOutcome::Transport(msg),
        ClaudeError::Decode(msg) => StructuredCallOutcome::InvalidOutput(msg),
    }
}

/// Byte budget for the API error body snippet stored in the outcome.
const ERROR_SNIPPET_MAX_BYTES: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::time::Duration;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
    struct Emitted {
        n: i64,
        label: String,
    }

    fn sample_spec() -> StructuredCall {
        StructuredCall {
            model: "claude-haiku-4-5-20251001".to_owned(),
            max_tokens: 256,
            effort: Some("high".to_owned()),
            system: Some("be precise".to_owned()),
            user_prompt: "emit something".to_owned(),
            tool_name: "emit".to_owned(),
            tool_description: "emit a value".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["n", "label"],
                "additionalProperties": false,
                "properties": {
                    "n": { "type": "integer" },
                    "label": { "type": "string" }
                }
            }),
        }
    }

    #[test]
    fn build_request_forces_the_named_tool() {
        let request = build_request(&sample_spec());
        let body = serde_json::to_value(&request).expect("serialises");
        assert_eq!(body["model"], "claude-haiku-4-5-20251001");
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["system"], "be precise");
        // Structured output is enforced via a forced tool call.
        assert_eq!(body["tool_choice"]["type"], "tool");
        assert_eq!(body["tool_choice"]["name"], "emit");
        assert_eq!(body["tools"][0]["name"], "emit");
        assert_eq!(body["tools"][0]["input_schema"]["required"][0], "n");
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn build_request_omits_optional_blocks_when_unset() {
        let mut spec = sample_spec();
        spec.effort = None;
        spec.system = None;
        let body = serde_json::to_value(build_request(&spec)).expect("serialises");
        assert!(body.get("output_config").is_none());
        assert!(body.get("system").is_none());
        // Tools are always present — that is the whole point.
        assert!(body["tools"].is_array());
    }

    #[test]
    fn output_from_response_extracts_and_deserialises() {
        let response: MessagesResponse = serde_json::from_value(json!({
            "content": [
                { "type": "text", "text": "" },
                { "type": "tool_use", "name": "emit", "input": { "n": 7, "label": "ok" } }
            ]
        }))
        .unwrap();
        match output_from_response::<Emitted>(&response, "emit") {
            StructuredCallOutcome::Success(v) => {
                assert_eq!(
                    v,
                    Emitted {
                        n: 7,
                        label: "ok".into()
                    }
                );
            }
            other => panic!("expected Success, got {other:?}"),
        }
    }

    #[test]
    fn output_from_response_rejects_missing_tool_call() {
        let response: MessagesResponse =
            serde_json::from_value(json!({ "content": [{ "type": "text", "text": "hi" }] })).unwrap();
        assert!(matches!(
            output_from_response::<Emitted>(&response, "emit"),
            StructuredCallOutcome::InvalidOutput(_),
        ));
    }

    #[test]
    fn output_from_response_rejects_off_schema_input() {
        // Missing the required `label` field → deserialisation fails.
        let response: MessagesResponse = serde_json::from_value(json!({
            "content": [{ "type": "tool_use", "name": "emit", "input": { "n": 7 } }]
        }))
        .unwrap();
        assert!(matches!(
            output_from_response::<Emitted>(&response, "emit"),
            StructuredCallOutcome::InvalidOutput(_),
        ));
    }

    #[test]
    fn diagnostic_output_preserves_prose_and_partial_tool_input() {
        for content in [
            json!([{ "type": "text", "text": "The AFTER patch changed behavior." }]),
            json!([{ "type": "tool_use", "name": "emit", "input": { "n": 7 } }]),
        ] {
            let response: MessagesResponse = serde_json::from_value(json!({"content": content})).unwrap();
            let result = with_raw_output(output_from_response::<Emitted>(&response, "emit"), &response);
            let StructuredCallOutcome::InvalidOutput(detail) = result else {
                panic!("invalid reply")
            };
            assert!(detail.contains("Unvalidated model output"));
            assert!(detail.contains("The AFTER patch changed behavior.") || detail.contains("\"n\":7"));
        }
    }

    #[tokio::test]
    async fn no_api_key_short_circuits_without_network() {
        let outcome: StructuredCallOutcome<Emitted> =
            structured_call(None, &sample_spec(), &CallConfig::new(Duration::from_secs(1))).await;
        assert!(matches!(outcome, StructuredCallOutcome::NoApiKey));
        assert_eq!(outcome.tag(), "no_api_key");
    }

    #[tokio::test]
    async fn end_to_end_success_against_mock_anthropic() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .and(header("anthropic-version", claude_client::ANTHROPIC_API_VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": [{ "type": "tool_use", "name": "emit", "input": { "n": 42, "label": "answer" } }]
            })))
            .mount(&server)
            .await;

        let config = CallConfig::new(Duration::from_secs(5)).with_endpoint(format!("{}/v1/messages", server.uri()));
        let outcome: StructuredCallOutcome<Emitted> = structured_call(Some("test-key"), &sample_spec(), &config).await;
        match outcome {
            StructuredCallOutcome::Success(v) => assert_eq!(v.n, 42),
            other => panic!("expected Success, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn maps_api_error_to_typed_outcome() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .mount(&server)
            .await;

        let config = CallConfig::new(Duration::from_secs(5)).with_endpoint(format!("{}/v1/messages", server.uri()));
        let outcome: StructuredCallOutcome<Emitted> = structured_call(Some("k"), &sample_spec(), &config).await;
        match outcome {
            StructuredCallOutcome::ApiError { status, .. } => assert_eq!(status, 401),
            other => panic!("expected ApiError, got {other:?}"),
        }
        assert_eq!(outcome.tag(), "api_error");
    }

    #[test]
    fn api_error_snippet_is_clipped_on_char_boundary() {
        let short = outcome_from_error::<()>(ClaudeError::Api {
            status: 500,
            body: "boom".into(),
        });
        assert!(matches!(short, StructuredCallOutcome::ApiError { snippet, .. } if snippet == "boom"));

        // '世' is 3 bytes, so the byte budget lands mid-codepoint and the
        // snippet must back off to the previous boundary before the ellipsis.
        let long = outcome_from_error::<()>(ClaudeError::Api {
            status: 500,
            body: "世".repeat(100),
        });
        let StructuredCallOutcome::ApiError { snippet, .. } = long else {
            panic!("expected ApiError");
        };
        let kept = ERROR_SNIPPET_MAX_BYTES / 3;
        assert_eq!(snippet, format!("{}…", "世".repeat(kept)));
    }

    #[test]
    fn error_mapping_preserves_variant_and_retryability() {
        let decode = outcome_from_error::<()>(ClaudeError::Decode("invalid JSON".into()));
        assert!(matches!(decode, StructuredCallOutcome::InvalidOutput(_)));
        assert!(!decode.is_transient());
        let transport = outcome_from_error::<()>(ClaudeError::Transport("timeout".into()));
        assert!(matches!(transport, StructuredCallOutcome::Transport(_)));
        assert!(transport.is_transient());
        for status in [429, 529] {
            let api = outcome_from_error::<()>(ClaudeError::Api {
                status,
                body: "retry".into(),
            });
            assert!(matches!(api, StructuredCallOutcome::ApiError { status: actual, .. } if actual == status));
            assert!(api.is_transient());
        }
    }

    #[test]
    fn outcome_classifies_transient_and_deterministic_failures() {
        let success = StructuredCallOutcome::Success(Emitted {
            n: 1,
            label: "ok".into(),
        });
        assert!(!success.is_transient());
        assert!(!StructuredCallOutcome::<Emitted>::NoApiKey.is_transient());
        assert!(!StructuredCallOutcome::<Emitted>::InvalidOutput("no tool".into()).is_transient());
        assert!(
            !StructuredCallOutcome::<Emitted>::ApiError {
                status: 401,
                snippet: "bad key".into(),
            }
            .is_transient()
        );
        assert!(
            StructuredCallOutcome::<Emitted>::ApiError {
                status: 429,
                snippet: "slow down".into(),
            }
            .is_transient()
        );
        assert!(
            StructuredCallOutcome::<Emitted>::ApiError {
                status: 529,
                snippet: "overloaded".into(),
            }
            .is_transient()
        );
        assert!(StructuredCallOutcome::<Emitted>::Transport("timeout".into()).is_transient());
    }
}
