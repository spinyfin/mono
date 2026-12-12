//! Structured Kiro retry evidence scoped to the currently open native turn.
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Read a bounded tail of the latest process log under the private run home.
pub fn for_run(run: &str, lines: &[Value]) -> Option<(String, String)> {
    let home = super::kiro_home_for_run(run).ok()?;
    from_home(&home, lines)
}

fn from_home(home: &Path, lines: &[Value]) -> Option<(String, String)> {
    let path = std::fs::read_dir(home.join("logs"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("kiro.log"))
        .filter(|path| path.is_file())
        .max()?;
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

fn from_log(text: &str, lines: &[Value]) -> Option<(String, String)> {
    let boundary = lines.iter().rev().find(|line| line["turnId"].is_string())?;
    if boundary["subtype"] == "turn_end" {
        return None;
    }
    let turn = boundary["turnId"].as_str()?;
    let since = lines.iter().rev().find_map(|line| {
        (line["isApiErrorMessage"] != true
            && (line["type"] == "assistant" || line["type"] == "tool_result" || line["subtype"] == "turn_start"))
            .then(|| line["timestamp"].as_str())
            .flatten()
    });
    let mut failures = 0;
    let mut hint = None;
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
            "q.create_response.http_error"
                if fields["statusCode"] == 429 || fields["reason"] == "CREDIT_CONSUMPTION_RATE_EXCEEDED" =>
            {
                failures += 1;
                hint = fields["retryAfterHintMs"].as_u64();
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
    let mut evidence = "CREDIT_CONSUMPTION_RATE_EXCEEDED (repeated structured Kiro HTTP 429 retries)".to_owned();
    if let Some(ms) = hint {
        evidence.push_str(&format!(" retryAfterHintMs: {ms}"));
    }
    Some((
        evidence,
        format!("kiro-retry-turn:{turn}:{}", since.unwrap_or_default()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_structured_retries_require_the_current_open_turn() {
        let lines = vec![json!({"subtype":"turn_start", "turnId":"current", "timestamp":"2026-12-11T09:00:00Z"})];
        let error = json!({"turnId":"current", "timestamp":"2026-12-11T09:14:52Z", "message":r#"q.create_response.http_error {"statusCode":429,"attempt":2}"#}).to_string();
        let hint = json!({"turnId":"current", "timestamp":"2026-12-11T09:14:57Z", "message":r#"q-client-retry.retry-after-hint.applied {"rawHintMs":3600000}"#});
        assert!(from_log(&error, &lines).is_none());
        let log = format!("{error}\n{error}\n{hint}\n{{partial");
        assert!(from_log(&log, &lines).unwrap().0.contains("retryAfterHintMs: 3600000"));
        for log in [
            log.replace("current", "old"),
            log.replace("429", "503"),
            log.replace("statusCode", "quotedStatusCode"),
        ] {
            assert!(from_log(&log, &lines).is_none());
        }
        let structured = [
            json!({"turnId":"current", "timestamp":"2026-12-11T09:14:52Z", "event":"q.create_response.http_error", "reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED", "retryAfterHintMs":300000}),
            json!({"turnId":"current", "timestamp":"2026-12-11T09:14:53Z", "event":"q.create_response.http_error", "reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED", "retryAfterHintMs":300000}),
        ].map(|row| row.to_string()).join("\n");
        assert!(
            from_log(&structured, &lines)
                .unwrap()
                .0
                .contains("retryAfterHintMs: 300000")
        );
        let quoted = log.replace("q.create_response.http_error", "quoted.q.create_response.http_error");
        assert!(from_log(&quoted, &lines).is_none());
        let mut closed = lines.clone();
        closed.push(json!({"subtype":"turn_end", "turnId":"current"}));
        assert!(from_log(&log, &closed).is_none());
        let tail_without_start =
            vec![json!({"type":"assistant", "turnId":"current", "timestamp":"2026-12-11T09:00:00Z"})];
        assert!(from_log(&log, &tail_without_start).is_some());
        let mut progressed = lines;
        progressed.push(json!({"type":"assistant", "timestamp":"2026-12-11T09:15:00Z"}));
        assert!(from_log(&log, &progressed).is_none());
    }
}
