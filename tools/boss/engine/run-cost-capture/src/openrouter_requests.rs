//! Reads the OpenRouter worker plugin's per-response log and sums it by serving
//! provider.
//!
//! The plugin writes one JSON line per HTTP response to
//! `openrouter-requests.jsonl` in the execution's durable transcript directory,
//! beside the ACP journal. The file is only appended to for the life of the
//! execution, so summing it again and replacing what is stored is idempotent.
//! Its lines carry counts, a provider name and an error class, never request or
//! response content.

use std::collections::BTreeMap;
use std::path::Path;

use boss_engine_storage_values::provider_requests::ProviderRequestRecord;
use serde_json::Value;

use crate::run_cost::nonnegative_i64;

const FILENAME: &str = "openrouter-requests.jsonl";

/// Largest log this reads. A line is a few hundred bytes, so this is far past
/// any real run; a larger file is left unrecorded rather than summed in part.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// The sums of the log beside `journal`, or `None` when there is no log or it
/// cannot be read. An unreadable log is warned about and never fails the
/// capture of the run's tokens.
pub(crate) async fn read_beside(journal: &Path, containment_root: Option<&Path>) -> Option<Vec<ProviderRequestRecord>> {
    let path = journal.with_file_name(FILENAME);
    if !tokio::fs::try_exists(&path).await.unwrap_or(true) {
        return None;
    }
    let bytes = match boss_transcript_tail::raw::read_tail(&path, containment_root, MAX_BYTES + 1).await {
        Ok(bytes) if bytes.len() <= MAX_BYTES => bytes,
        Ok(_) => {
            tracing::warn!(path = %path.display(), "OpenRouter request log is too large to record");
            return None;
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not read the OpenRouter request log");
            return None;
        }
    };
    let (records, skipped) = aggregate(&String::from_utf8_lossy(&bytes));
    if skipped > 0 {
        tracing::warn!(path = %path.display(), skipped, "skipped unreadable OpenRouter request lines");
    }
    Some(records)
}

/// Sum the log's lines by serving provider, in provider order. The second value
/// counts the lines that are not a JSON object, such as a half-written last one.
fn aggregate(contents: &str) -> (Vec<ProviderRequestRecord>, usize) {
    let mut by_provider = BTreeMap::<String, ProviderRequestRecord>::new();
    let mut skipped = 0;
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(Value::Object(response)) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            continue;
        };
        let provider = response
            .get("serving_provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let total = by_provider
            .entry(provider.to_owned())
            .or_insert_with(|| ProviderRequestRecord::builder().serving_provider(provider).build());

        let count = |key: &str| response.get(key).and_then(nonnegative_i64);
        let error_class = response.get("error_class").and_then(Value::as_str);
        // A rate limit can arrive as an error event inside an HTTP 200 stream,
        // so the status alone does not say whether a generation completed.
        let failed = response
            .get("status")
            .and_then(Value::as_i64)
            .is_none_or(|status| status >= 400)
            || response.get("in_stream_error").and_then(Value::as_bool) == Some(true)
            || error_class.is_some();
        let cost = count("reported_cost_nanos");

        let add = |sum: &mut i64, value: i64| *sum = sum.saturating_add(value);
        add(&mut total.requests, 1);
        add(&mut total.throttled, i64::from(error_class == Some("rate_limited")));
        add(&mut total.failed, i64::from(failed));
        add(&mut total.uncosted, i64::from(!failed && cost.is_none()));
        add(&mut total.prompt_tokens, count("prompt_tokens").unwrap_or(0));
        add(&mut total.cached_tokens, count("cached_tokens").unwrap_or(0));
        add(&mut total.cache_write_tokens, count("cache_write_tokens").unwrap_or(0));
        add(&mut total.completion_tokens, count("completion_tokens").unwrap_or(0));
        add(&mut total.reported_cost_nanos, cost.unwrap_or(0));
    }
    (by_provider.into_values().collect(), skipped)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A line as the plugin writes it for a completed generation.
    fn success(provider: &str, cost: Option<i64>) -> Value {
        json!({
            "ts_ms": 1, "call_id": "call", "attempt": 0, "status": 200,
            "error_class": null, "in_stream_error": false,
            "serving_provider": provider, "generation_id": "gen",
            "reported_cost_nanos": cost, "prompt_tokens": 100, "cached_tokens": 60,
            "cache_write_tokens": 5, "completion_tokens": 20, "reasoning_tokens": 10,
            "backoff_ms": null,
        })
    }

    /// A line for a response that carried no usage.
    fn refusal(status: i64, error_class: &str, in_stream: bool, provider: Option<&str>) -> Value {
        json!({
            "ts_ms": 1, "call_id": "call", "attempt": 0, "status": status,
            "error_class": error_class, "in_stream_error": in_stream,
            "serving_provider": provider, "generation_id": null,
            "reported_cost_nanos": null, "prompt_tokens": null, "cached_tokens": null,
            "cache_write_tokens": null, "completion_tokens": null, "reasoning_tokens": null,
            "backoff_ms": 1,
        })
    }

    fn log(lines: &[Value]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    #[test]
    fn responses_are_summed_by_serving_provider() {
        let contents = log(&[
            refusal(429, "rate_limited", false, None),
            success("Morph", Some(100)),
            success("Morph", None),
            refusal(200, "rate_limited", true, Some("Morph")),
            refusal(502, "provider_error", false, None),
            success("Other", Some(7)),
        ]);

        let (records, skipped) = aggregate(&contents);

        assert_eq!(skipped, 0);
        assert_eq!(
            records,
            vec![
                ProviderRequestRecord::builder()
                    .requests(2)
                    .throttled(1)
                    .failed(2)
                    .build(),
                ProviderRequestRecord::builder()
                    .serving_provider("Morph")
                    .requests(3)
                    .throttled(1)
                    .failed(1)
                    .uncosted(1)
                    .prompt_tokens(200)
                    .cached_tokens(120)
                    .cache_write_tokens(10)
                    .completion_tokens(40)
                    .reported_cost_nanos(100)
                    .build(),
                ProviderRequestRecord::builder()
                    .serving_provider("Other")
                    .requests(1)
                    .prompt_tokens(100)
                    .cached_tokens(60)
                    .cache_write_tokens(5)
                    .completion_tokens(20)
                    .reported_cost_nanos(7)
                    .build(),
            ]
        );
    }

    #[test]
    fn a_half_written_line_is_skipped_and_counted() {
        let mut contents = log(&[success("Morph", Some(100))]);
        contents.push_str("\n{\"status\":200,\"serv");

        let (records, skipped) = aggregate(&contents);

        assert_eq!(skipped, 1);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].requests, 1);
    }

    #[tokio::test]
    async fn the_log_is_read_from_beside_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("acp-journal.jsonl");
        assert_eq!(read_beside(&journal, Some(dir.path())).await, None);

        std::fs::write(dir.path().join(FILENAME), log(&[success("Morph", Some(100))])).unwrap();

        let records = read_beside(&journal, Some(dir.path())).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].serving_provider, "Morph");
        assert_eq!(records[0].reported_cost_nanos, 100);
    }
}
