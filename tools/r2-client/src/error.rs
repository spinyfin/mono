//! Diagnosable R2 request failures that never carry credentials.
//!
//! An S3 error body can echo request material: `SignatureDoesNotMatch`
//! includes `<StringToSign>`, `<CanonicalRequest>`, `<AWSAccessKeyId>` and
//! `<SignatureProvided>`. Only the `<Code>` and `<Message>` elements are kept,
//! and those are length-capped and scrubbed of the access key, the secret key
//! and any long hex run (the shape of a signature or signing key) as defence in
//! depth. Request headers are never read back.

use std::fmt;

use crate::list;

/// Messages beyond this length are cut; R2's are one sentence.
const MAX_MESSAGE: usize = 300;
/// Error bodies beyond this length are not parsed.
pub(crate) const MAX_ERROR_BODY: usize = 64 * 1024;
/// Hex runs this long or longer are treated as secret-derived.
const MIN_REDACTED_HEX: usize = 32;
const REDACTED: &str = "[redacted]";

/// A non-success response to a signed R2 request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    /// The request and its target, e.g. `conditional PUT If-None-Match: * on boss/x`.
    pub operation: String,
    pub status: u16,
    /// The S3 `<Code>`, when the response carried an error body.
    pub code: Option<String>,
    /// The S3 `<Message>`, scrubbed and capped.
    pub message: Option<String>,
}

impl RequestError {
    /// Builds the error from a response body, keeping only `<Code>` and
    /// `<Message>` and removing every occurrence of `secrets`.
    pub(crate) fn from_body(operation: String, status: u16, body: &[u8], secrets: &[&str]) -> Self {
        let xml = std::str::from_utf8(body).ok().filter(|xml| !xml.contains("<!"));
        let element = |name| {
            xml.and_then(|xml| list::field(xml, name).ok())
                .map(|value| scrub(&value, secrets))
                .filter(|value| !value.is_empty())
        };
        let code = element("Code")
            .filter(|code| code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'));
        Self {
            operation,
            status,
            code,
            message: element("Message"),
        }
    }

    /// Whether R2 refused the upload because a declared digest did not match
    /// the body, as opposed to refusing the request for any other reason.
    pub fn is_checksum_mismatch(&self) -> bool {
        self.status == 400
            && matches!(
                self.code.as_deref(),
                Some("BadDigest" | "InvalidDigest" | "XAmzContentChecksumMismatch")
            )
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "R2 {} failed: HTTP {}", self.operation, self.status)?;
        match (&self.code, &self.message) {
            (Some(code), Some(message)) => write!(f, " {code}: {message}"),
            (Some(code), None) => write!(f, " {code}"),
            (None, Some(message)) => write!(f, ": {message}"),
            (None, None) => write!(f, " (no S3 error code in the response)"),
        }
    }
}

impl std::error::Error for RequestError {}

fn scrub(value: &str, secrets: &[&str]) -> String {
    let mut value: String = value.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        value = value.replace(secret, REDACTED);
    }
    let mut scrubbed = String::with_capacity(value.len());
    let mut hex = String::new();
    for c in value.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_hexdigit() {
            hex.push(c);
            continue;
        }
        scrubbed.push_str(if hex.len() >= MIN_REDACTED_HEX { REDACTED } else { &hex });
        hex.clear();
        scrubbed.push(c);
    }
    scrubbed.pop();
    match scrubbed.char_indices().nth(MAX_MESSAGE) {
        Some((cut, _)) => format!("{}…", &scrubbed[..cut]),
        None => scrubbed.trim().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCESS: &str = "AKIDEXAMPLE0123";
    const SECRET: &str = "s3cr3t/Key+value";

    #[test]
    fn keeps_only_code_and_message_and_scrubs_secrets() {
        let signature = "f".repeat(64);
        let body = format!(
            "<?xml version=\"1.0\"?><Error><Code>SignatureDoesNotMatch</Code><Message>Bad signature for {ACCESS} with {SECRET} &amp; {signature}\n</Message><AWSAccessKeyId>{ACCESS}</AWSAccessKeyId><StringToSign>AWS4-HMAC-SHA256 secret-scope</StringToSign><CanonicalRequest>PUT /bucket/key authorization</CanonicalRequest><SignatureProvided>{signature}</SignatureProvided></Error>"
        );
        let error = RequestError::from_body("PUT boss/x".into(), 403, body.as_bytes(), &[ACCESS, SECRET]);
        let text = error.to_string();
        assert_eq!(
            text,
            "R2 PUT boss/x failed: HTTP 403 SignatureDoesNotMatch: Bad signature for [redacted] with [redacted] & [redacted]"
        );
        for leaked in [
            ACCESS,
            SECRET,
            signature.as_str(),
            "StringToSign",
            "secret-scope",
            "CanonicalRequest",
        ] {
            assert!(!text.contains(leaked), "{leaked} leaked into {text}");
        }
    }

    #[test]
    fn names_operation_and_status_when_there_is_no_error_body() {
        let error = RequestError::from_body("HEAD boss/x".into(), 400, b"", &[]);
        assert_eq!(error.code, None);
        assert_eq!(
            error.to_string(),
            "R2 HEAD boss/x failed: HTTP 400 (no S3 error code in the response)"
        );
        let doctype = RequestError::from_body("GET k".into(), 500, b"<!DOCTYPE x><Code>X</Code>", &[]);
        assert_eq!(doctype.code, None);
        let odd_code = RequestError::from_body("GET k".into(), 500, b"<Code>a b</Code>", &[]);
        assert_eq!(odd_code.code, None);
    }

    #[test]
    fn caps_long_messages() {
        let body = format!(
            "<Error><Code>InvalidRequest</Code><Message>{}</Message></Error>",
            "word ".repeat(200)
        );
        let message = RequestError::from_body("PUT k".into(), 400, body.as_bytes(), &[])
            .message
            .unwrap();
        assert_eq!(message.chars().count(), MAX_MESSAGE + 1);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn only_digest_codes_count_as_checksum_mismatches() {
        let error = |status, code: &str| RequestError {
            operation: "PUT k".into(),
            status,
            code: Some(code.into()),
            message: None,
        };
        assert!(error(400, "BadDigest").is_checksum_mismatch());
        assert!(!error(400, "InvalidRequest").is_checksum_mismatch());
        assert!(!error(403, "BadDigest").is_checksum_mismatch());
        assert!(!RequestError::from_body("PUT k".into(), 400, b"", &[]).is_checksum_mismatch());
    }
}
