//! A small Agent Client Protocol (ACP) v1 client.
//!
//! ACP's one defined transport is newline-delimited JSON-RPC over a byte
//! stream. This crate owns the three things a client needs on top of the
//! typed messages:
//!
//! - [`framing`]: splitting the byte stream into lines.
//! - [`journal`]: the record every line is written to, in both directions.
//! - [`connection`]: a connection that allocates request ids, correlates
//!   responses, and can be told to expect the response to a request that an
//!   earlier connection on the same stream published.
//!
//! The message types are not defined here. They come from the official
//! `agent-client-protocol` crate, re-exported as [`schema`], and requests are
//! sent through that crate's own `JsonRpcRequest` trait so a request type
//! fixes its method name and its response type.
//!
//! The crate knows nothing about Boss, the coordinator, or which agent is on
//! the other end of the stream.

pub mod connection;
pub mod framing;
pub mod journal;

/// Version-neutral schema items, such as `ProtocolVersion`.
pub use agent_client_protocol::schema as common_schema;
/// The protocol v1 message types from the official crate.
pub use agent_client_protocol::v1::schema;
/// The traits that tie a typed message to its method name and response type.
pub use agent_client_protocol::{JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, UntypedMessage};

/// Compares two ACP JSON-RPC request ids by canonical JSON representation so
/// numeric `1` never equals string `"1"`.
pub fn request_ids_equal(a: &schema::RequestId, b: &schema::RequestId) -> bool {
    match (serde_json::to_string(a), serde_json::to_string(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => a == b,
    }
}

/// Extracts the trimmed, non-empty `currentValue` of the ACP `model`
/// `configOptions` entry, if present.
pub fn extract_model_from_config_options(options: Option<&serde_json::Value>) -> Option<String> {
    let options = options?.as_array()?;
    for option in options {
        if option.get("id").and_then(serde_json::Value::as_str) == Some("model")
            && let Some(value) = option.get("currentValue").and_then(serde_json::Value::as_str)
        {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::schema::RequestId;
    use super::{extract_model_from_config_options, request_ids_equal};
    use serde_json::json;

    #[test]
    fn request_ids_equal_distinguishes_number_and_string() {
        assert!(request_ids_equal(&RequestId::Number(1), &RequestId::Number(1)));
        assert!(request_ids_equal(
            &RequestId::Str("1".into()),
            &RequestId::Str("1".into())
        ));
        assert!(!request_ids_equal(&RequestId::Number(1), &RequestId::Str("1".into())));
    }

    #[test]
    fn extract_model_from_config_options_trims_and_skips_empty() {
        let options = json!([
            {"id": "mode", "currentValue": "code"},
            {"id": "model", "currentValue": "  amazon/ergo-1.0  "}
        ]);
        assert_eq!(
            extract_model_from_config_options(Some(&options)).as_deref(),
            Some("amazon/ergo-1.0")
        );
        let empty = json!([{"id": "model", "currentValue": "   "}]);
        assert_eq!(extract_model_from_config_options(Some(&empty)), None);
        assert_eq!(extract_model_from_config_options(None), None);
    }
}
