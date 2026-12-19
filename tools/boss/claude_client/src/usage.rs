//! What the provider reported a response cost, and the hook a caller uses to
//! keep it.
//!
//! The transport observes every successful (2xx) response before the caller
//! sees it, so usage is captured even when the reply is later rejected: a
//! malformed structured output was still billed. Attach an observer with
//! [`CallConfig::with_observer`](crate::CallConfig::with_observer).

use serde_json::Value;

/// Token usage of one provider response. A field the provider did not report
/// is `None`, never zero and never an estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ReportedUsage {
    /// The provider's response id.
    pub response_id: Option<String>,
    /// The model the provider says served the response.
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
}

impl ReportedUsage {
    /// Read the usage out of a Messages API response body.
    pub fn from_response(body: &Value) -> Self {
        let text = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let tokens = |pointer: &str| {
            body.pointer(pointer)
                .and_then(Value::as_i64)
                .filter(|tokens| *tokens >= 0)
        };
        Self {
            response_id: text("id"),
            model: text("model"),
            input_tokens: tokens("/usage/input_tokens"),
            output_tokens: tokens("/usage/output_tokens"),
            cache_read_tokens: tokens("/usage/cache_read_input_tokens"),
            cache_creation_tokens: tokens("/usage/cache_creation_input_tokens"),
            cache_creation_5m_tokens: tokens("/usage/cache_creation/ephemeral_5m_input_tokens"),
            cache_creation_1h_tokens: tokens("/usage/cache_creation/ephemeral_1h_input_tokens"),
        }
    }
}

/// Told about every successful response of the calls it is attached to.
///
/// An observer must not fail or block the call: it reports its own problems.
pub trait UsageObserver: std::fmt::Debug + Send + Sync {
    fn observe(&self, usage: &ReportedUsage);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::json;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::{CallConfig, ClaudeError, RetryPolicy, send_messages_raw};

    #[derive(Debug, Default)]
    struct Seen(Mutex<Vec<ReportedUsage>>);

    impl UsageObserver for Seen {
        fn observe(&self, usage: &ReportedUsage) {
            self.0.lock().unwrap().push(usage.clone());
        }
    }

    async fn observed(template: ResponseTemplate) -> (Result<(), ClaudeError>, Vec<ReportedUsage>) {
        let server = MockServer::start().await;
        Mock::given(method("POST")).respond_with(template).mount(&server).await;
        let seen = Arc::new(Seen::default());
        let config = CallConfig::new(Duration::from_secs(5))
            .with_endpoint(server.uri())
            .with_retry(RetryPolicy::new(1, Duration::ZERO, Duration::ZERO))
            .with_observer(seen.clone());
        let result = send_messages_raw("key", &json!({}), &config).await.map(|_| ());
        let usage = seen.0.lock().unwrap().clone();
        (result, usage)
    }

    #[tokio::test]
    async fn every_token_class_the_provider_reports_is_observed() {
        let (result, usage) = observed(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "model": "claude-test",
            "content": [],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 20,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 40,
                "cache_creation": {"ephemeral_5m_input_tokens": 15, "ephemeral_1h_input_tokens": 25},
            },
        })))
        .await;
        result.unwrap();
        assert_eq!(
            usage,
            [ReportedUsage {
                response_id: Some("msg_1".into()),
                model: Some("claude-test".into()),
                input_tokens: Some(10),
                output_tokens: Some(20),
                cache_read_tokens: Some(30),
                cache_creation_tokens: Some(40),
                cache_creation_5m_tokens: Some(15),
                cache_creation_1h_tokens: Some(25),
            }]
        );
    }

    #[tokio::test]
    async fn a_billed_response_the_caller_cannot_decode_is_still_observed() {
        let (result, usage) = observed(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_2",
            "content": "not a block list",
            "usage": {"input_tokens": 7},
        })))
        .await;
        assert!(matches!(result, Err(ClaudeError::Decode(_))));
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].input_tokens, Some(7));
        assert_eq!(usage[0].output_tokens, None);
    }

    #[tokio::test]
    async fn a_refused_request_reports_no_usage() {
        let (result, usage) = observed(ResponseTemplate::new(400)).await;
        assert!(result.is_err());
        assert!(usage.is_empty());
    }
}
