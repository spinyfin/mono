//! Structured Kiro retry evidence scoped to the currently open native turn.
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const CREDIT_RATE_REASON: &str = "CREDIT_CONSUMPTION_RATE_EXCEEDED";

/// Structured retry-loop evidence from the current open native turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryEvidence {
    pub evidence: String,
    pub identity: String,
    pub latest_failure_at: String,
}

/// True when the transcript tail still has an open native turn.
pub fn open_turn(lines: &[Value]) -> bool {
    lines
        .iter()
        .rev()
        .find(|line| line["turnId"].is_string())
        .is_some_and(|boundary| boundary["subtype"] != "turn_end")
}

/// Read a bounded tail of the latest process log under the private run home.
pub fn for_run(run: &str, lines: &[Value]) -> Option<RetryEvidence> {
    if !open_turn(lines) {
        return None;
    }
    let home = super::kiro_home_for_run(run).ok()?;
    from_home(&home, lines)
}

fn from_home(home: &Path, lines: &[Value]) -> Option<RetryEvidence> {
    let path = super::home::latest_kiro_log(home).ok().flatten()?;
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(512 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(512 * 1024).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > 0 { text.split_once('\n')?.1 } else { &text };
    from_log(text, lines)
}

fn event(row: &Value) -> Option<(&str, Value)> {
    if let Some(name) = row["event"].as_str() {
        return Some((name, row.clone()));
    }
    // KAS serializes an event name followed by a JSON object in message.
    let (name, fields) = row["message"].as_str()?.split_once(' ')?;
    Some((name, serde_json::from_str(fields).ok()?))
}

fn credit_rate_http_error(fields: &Value) -> bool {
    // A bare 429 is ordinary throttling, not evidence of a provider-wide credit hold.
    fields["reason"].as_str() == Some(CREDIT_RATE_REASON)
}

fn from_log(text: &str, lines: &[Value]) -> Option<RetryEvidence> {
    if !open_turn(lines) {
        return None;
    }
    let turn = lines.iter().rev().find_map(|line| line["turnId"].as_str())?;
    let since = lines.iter().rev().find_map(|line| {
        (line["isApiErrorMessage"] != true
            && (line["type"] == "assistant" || line["type"] == "tool_result" || line["subtype"] == "turn_start"))
            .then(|| line["timestamp"].as_str())
            .flatten()
    });
    let mut failures = 0;
    let mut hint = None;
    let mut latest_failure_at = String::new();
    let mut reason = None;
    let mut status = None;
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if row["turnId"].as_str() != Some(turn) {
            continue;
        }
        if let Some(since) = since {
            let parse = |text: &str| chrono::DateTime::parse_from_rfc3339(text).ok();
            let after_progress = row["timestamp"]
                .as_str()
                .and_then(parse)
                .zip(parse(since))
                .is_some_and(|(time, progress)| time >= progress);
            if !after_progress {
                continue;
            }
        }
        let Some((name, fields)) = event(&row) else { continue };
        match name {
            "q.create_response.http_error" if credit_rate_http_error(&fields) => {
                failures += 1;
                hint = fields["retryAfterHintMs"].as_u64().or(hint);
                if let Some(code) = fields["statusCode"].as_u64() {
                    status = Some(code);
                }
                if let Some(text) = fields["reason"].as_str() {
                    reason = Some(text.to_owned());
                }
                if let Some(at) = row["timestamp"].as_str() {
                    latest_failure_at = at.to_owned();
                }
            }
            "q-client-retry.retry-after-hint.applied" if failures > 0 => {
                hint = fields["retryAfterHintMs"]
                    .as_u64()
                    .or_else(|| fields["rawHintMs"].as_u64())
                    .or(hint);
            }
            _ => {}
        }
    }
    if failures < 2 {
        return None;
    }
    let mut evidence = match (reason.as_deref(), status) {
        (Some(reason), Some(status)) => format!("{reason} (repeated structured Kiro HTTP {status} retries)"),
        (Some(reason), None) => format!("{reason} (repeated structured Kiro HTTP 429 retries)"),
        (None, Some(status)) => format!("HTTP {status} (repeated structured Kiro retries)"),
        (None, None) => "HTTP 429 (repeated structured Kiro retries)".to_owned(),
    };
    if let Some(ms) = hint {
        evidence.push_str(&format!(" retryAfterHintMs: {ms}"));
    }
    Some(RetryEvidence {
        evidence,
        identity: format!("kiro-retry-turn:{turn}:{}", since.unwrap_or_default()),
        latest_failure_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn private_home_with_log(text: &str) -> tempfile::TempDir {
        let home = tempfile::TempDir::new().unwrap();
        let logs = home.path().join("logs/20261211T000000-1");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("kiro.log"), text).unwrap();
        home
    }

    fn current_turn() -> Vec<Value> {
        vec![json!({"subtype":"turn_start", "turnId":"current", "timestamp":"2026-12-11T09:00:00Z"})]
    }

    fn credit_failure(timestamp: &str) -> String {
        json!({
            "turnId": "current",
            "timestamp": timestamp,
            "event": "q.create_response.http_error",
            "reason": "CREDIT_CONSUMPTION_RATE_EXCEEDED",
            "statusCode": 429,
            "retryAfterHintMs": 300000
        })
        .to_string()
    }

    #[test]
    fn from_home_ignores_failures_outside_the_retained_tail() {
        let first = credit_failure("2026-12-11T09:01:00Z");
        let second = credit_failure("2026-12-11T09:02:00Z");
        // These failures belong to the open turn, but a newer large log row
        // pushes them entirely outside the retained 512 KiB.
        let padding = json!({"message": "x".repeat(512 * 1024)});
        let home = private_home_with_log(&format!("{first}\n{second}\n{padding}\n"));

        assert_eq!(from_home(home.path(), &current_turn()), None);
    }

    #[test]
    fn from_home_preserves_retries_after_a_partial_tail_boundary_line() {
        // The tail begins inside this large row; complete failure rows after
        // its newline must still contribute evidence.
        let padding = json!({"message": "x".repeat(512 * 1024)});
        let first = credit_failure("2026-12-11T09:14:52Z");
        let second = credit_failure("2026-12-11T09:14:53Z");
        let home = private_home_with_log(&format!("{padding}\n{first}\n{second}\n"));

        assert_eq!(
            from_home(home.path(), &current_turn()),
            Some(RetryEvidence {
                evidence: "CREDIT_CONSUMPTION_RATE_EXCEEDED (repeated structured Kiro HTTP 429 retries) retryAfterHintMs: 300000".to_owned(),
                identity: "kiro-retry-turn:current:2026-12-11T09:00:00Z".to_owned(),
                latest_failure_at: "2026-12-11T09:14:53Z".to_owned(),
            })
        );
    }

    #[test]
    fn from_home_has_no_evidence_for_absent_or_empty_logs() {
        let missing = tempfile::TempDir::new().unwrap();
        assert_eq!(from_home(missing.path(), &current_turn()), None);

        let empty = private_home_with_log("");
        assert_eq!(from_home(empty.path(), &current_turn()), None);
    }

    #[test]
    fn repeated_structured_retries_require_the_current_open_turn() {
        let lines = vec![json!({"subtype":"turn_start", "turnId":"current", "timestamp":"2026-12-11T09:00:00Z"})];
        let error = json!({"turnId":"current", "timestamp":"2026-12-11T09:14:52Z", "message":r#"q.create_response.http_error {"statusCode":429,"reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED","attempt":2}"#}).to_string();
        let hint = json!({"turnId":"current", "timestamp":"2026-12-11T09:14:57Z", "message":r#"q-client-retry.retry-after-hint.applied {"rawHintMs":3600000}"#});
        assert!(from_log(&error, &lines).is_none());
        let log = format!("{error}\n{error}\n{hint}\n{{partial");
        let found = from_log(&log, &lines).unwrap();
        assert!(found.evidence.contains("HTTP 429"));
        assert!(found.evidence.contains("retryAfterHintMs: 3600000"));
        assert!(found.evidence.contains(CREDIT_RATE_REASON));
        for log in [
            log.replace("current", "old"),
            log.replace(CREDIT_RATE_REASON, "THROTTLING"),
            log.replace(CREDIT_RATE_REASON, ""),
        ] {
            assert!(from_log(&log, &lines).is_none());
        }
        let structured = [
            json!({"turnId":"current", "timestamp":"2026-12-11T09:14:52Z", "event":"q.create_response.http_error", "reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED", "statusCode":429, "retryAfterHintMs":300000}),
            json!({"turnId":"current", "timestamp":"2026-12-11T09:14:53Z", "event":"q.create_response.http_error", "reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED", "statusCode":429, "retryAfterHintMs":300000}),
        ].map(|row| row.to_string()).join("\n");
        let found = from_log(&structured, &lines).unwrap();
        assert!(found.evidence.contains(CREDIT_RATE_REASON));
        assert!(found.evidence.contains("HTTP 429"));
        assert!(found.evidence.contains("retryAfterHintMs: 300000"));
        assert_eq!(found.latest_failure_at, "2026-12-11T09:14:53Z");
        let other_reason = json!({"turnId":"current", "timestamp":"2026-12-11T09:14:52Z", "message":r#"q.create_response.http_error {"statusCode":429,"reason":"THROTTLING"}"#}).to_string();
        assert!(from_log(&format!("{other_reason}\n{other_reason}\n"), &lines).is_none());
        let quoted = log.replace("q.create_response.http_error", "quoted.q.create_response.http_error");
        assert!(from_log(&quoted, &lines).is_none());
        let mut closed = lines.clone();
        closed.push(json!({"subtype":"turn_end", "turnId":"current"}));
        assert!(from_log(&log, &closed).is_none());
        let tail_without_start =
            vec![json!({"type":"assistant", "turnId":"current", "timestamp":"2026-12-11T09:00:00Z"})];
        assert!(from_log(&log, &tail_without_start).is_some());
        assert!(open_turn(&lines));
        let mut progressed = lines;
        progressed.push(json!({"type":"assistant", "timestamp":"2026-12-11T09:15:00Z"}));
        assert!(from_log(&log, &progressed).is_none());
    }

    #[test]
    fn latest_kiro_log_picks_the_lexicographic_maximum() {
        let root = tempfile::TempDir::new().unwrap();
        let logs = root.path().join("logs");
        std::fs::create_dir_all(logs.join("20261211T000000-1")).unwrap();
        std::fs::create_dir_all(logs.join("20261211T000001-1")).unwrap();
        std::fs::write(logs.join("20261211T000000-1/kiro.log"), "old").unwrap();
        std::fs::write(logs.join("20261211T000001-1/kiro.log"), "new").unwrap();
        let latest = super::super::home::latest_kiro_log(root.path()).unwrap().unwrap();
        assert_eq!(latest, logs.join("20261211T000001-1/kiro.log"));
        assert!(
            super::super::home::latest_kiro_log(&root.path().join("missing"))
                .unwrap()
                .is_none()
        );
    }
}
