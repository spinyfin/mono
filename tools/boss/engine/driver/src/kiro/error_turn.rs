//! Structured display errors on the latest failed parent turn.

use serde_json::Value;

pub const NETWORK_EVIDENCE_MARKER: &str = "[kiro-network ";

/// Return the failed boundary and its last display error. A later turn or
/// model progress supersedes the error; an empty user placeholder does not.
pub(super) fn display_error(lines: &[Value]) -> Option<(&Value, &Value)> {
    let end = lines
        .iter()
        .rposition(|line| matches!(line["subtype"].as_str(), Some("turn_start" | "turn_end")))?;
    let boundary = &lines[end];
    if boundary["subtype"] != "turn_end" || boundary["stopReason"] != "error" {
        return None;
    }
    let start = lines[..end]
        .iter()
        .rposition(|line| line["subtype"] == "turn_start")
        .map_or(0, |index| index + 1);
    let display = lines[start..=end].iter().rposition(|line| {
        line["subtype"] == "session_metadata" && (line["key"] == "displayError" || line["message"] == "displayError")
    })? + start;
    if lines[display..].iter().any(|line| {
        line["isApiErrorMessage"] != true && matches!(line["type"].as_str(), Some("assistant" | "tool_result"))
    }) {
        return None;
    }
    Some((boundary, &lines[display]))
}

/// Evidence and stable identity for a transient network failure. Classify
/// structured fields only; provider prose is retained solely as evidence.
pub fn network_failure(lines: &[Value]) -> Option<(String, String)> {
    let (boundary, row) = display_error(lines)?;
    let value = &row["value"];
    let error_type = value["errorType"].as_str().unwrap_or_default();
    if !matches!(
        error_type,
        "ClientNetworkError" | "ServerConnectionResetError" | "EADDRNOTAVAIL"
    ) {
        return None;
    }
    let turn = boundary["turnId"].as_str().filter(|turn| !turn.is_empty())?;
    let record = row["id"]
        .as_str()
        .or_else(|| row["timestamp"].as_str())
        .unwrap_or_default();
    let message = value["message"].as_str().unwrap_or("Kiro network request failed");
    Some((
        format!("{message} {NETWORK_EVIDENCE_MARKER}errorType={error_type}]"),
        format!("kiro-network-turn:{turn}:{record}"),
    ))
}
