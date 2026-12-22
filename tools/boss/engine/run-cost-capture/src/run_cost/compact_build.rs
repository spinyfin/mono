//! Actual command receipts from tool results; prompt assignment is never usage.
use std::collections::BTreeSet;

use boss_protocol::CompactBuildUsage;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub(super) struct Receipts(BTreeSet<(String, String)>);

impl Receipts {
    pub(super) fn observe(&mut self, value: &Value) {
        match value {
            Value::String(text) => {
                if !text.contains("BOSS_COMPACT_BUILD_V1 ") {
                    return;
                }
                for line in text.lines() {
                    if let Some(raw) = line.strip_prefix("BOSS_COMPACT_BUILD_V1 ") {
                        if let Ok(receipt) = serde_json::from_str::<Value>(raw) {
                            self.record(&receipt);
                        }
                    } else if line.starts_with('{') || line.starts_with('[') {
                        // Code-mode tools may serialize the shell result as JSON.
                        for nested in serde_json::Deserializer::from_str(line).into_iter::<Value>().flatten() {
                            self.observe(&nested);
                        }
                    }
                }
            }
            Value::Array(values) => values.iter().for_each(|value| self.observe(value)),
            Value::Object(object) => object.values().for_each(|value| self.observe(value)),
            _ => {}
        }
    }

    fn record(&mut self, value: &Value) {
        let Some(event) = value.get("event").and_then(Value::as_str) else {
            return;
        };
        let field = match event {
            "started" | "summary" | "fallback" => "id",
            "read" => "read_id",
            _ => return,
        };
        if let Some(id) = value.get(field).and_then(Value::as_str)
            && id.len() == 32
            && id.bytes().all(|c| c.is_ascii_hexdigit())
        {
            self.0.insert((event.to_owned(), id.to_owned()));
        }
    }

    pub(super) fn merge(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub(super) fn summary(&self) -> CompactBuildUsage {
        let mut summary = CompactBuildUsage::default();
        for (event, _) in &self.0 {
            match event.as_str() {
                "started" => summary.invocations += 1,
                "summary" => summary.summaries += 1,
                "fallback" => summary.fallbacks += 1,
                "read" => summary.log_reads += 1,
                _ => {}
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_receipts_in_nested_tool_results_and_deduplicates_log_reads() {
        let marker = "BOSS_COMPACT_BUILD_V1 ";
        let started = format!("{marker}{}", json!({"id": "a".repeat(32), "event": "started"}));
        let summary = format!(
            "{marker}{}",
            json!({"id": "a".repeat(32), "event": "summary", "status": 0})
        );
        let read = format!(
            "{marker}{}",
            json!({"id": "a".repeat(32), "read_id": "b".repeat(32), "event": "read"})
        );
        let output = json!({"output": format!("{started}\n{summary}\n{read}")}).to_string();
        let mut receipts = Receipts::default();
        receipts.observe(&json!(output));
        receipts.observe(&json!([{"text": read}]));
        let clone = receipts.clone();
        receipts.merge(&clone);
        assert_eq!(
            receipts.summary(),
            CompactBuildUsage {
                invocations: 1,
                summaries: 1,
                fallbacks: 0,
                log_reads: 1,
            }
        );
        receipts.observe(&json!("BOSS_COMPACT_BUILD_V1 not JSON"));
        assert_eq!(receipts.summary().invocations, 1);
    }
}
