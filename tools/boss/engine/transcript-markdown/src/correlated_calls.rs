//! Pair canonical call records by identity, not by arrival order.
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) fn pair(values: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut entries = Vec::new();
    let mut positions = HashMap::<String, usize>::new();
    let mut results = HashMap::<String, Value>::new();
    for value in values {
        let blocks = value["content"].as_array();
        let call = blocks
            .filter(|blocks| blocks.len() == 1)
            .and_then(|blocks| blocks.first())
            .filter(|block| block["type"] == "tool_use");
        if value["type"] == "assistant"
            && let Some(id) = call.and_then(|block| block["id"].as_str())
        {
            if let Some(position) = positions.get(id) {
                entries[*position] = value;
            } else {
                positions.insert(id.to_owned(), entries.len());
                entries.push(value);
            }
        } else if value["type"] == "tool_result"
            && let Some(id) = value["tool_use_id"].as_str()
        {
            if let Some(position) = positions.get(id)
                && value["tool_input"].as_object().is_some_and(|input| !input.is_empty())
            {
                // Completion carries the merged ACP arguments, including any
                // fields that arrived after the first visible call update.
                entries[*position]["content"][0]["input"] = value["tool_input"].clone();
                if value["tool_name"].is_string() {
                    entries[*position]["content"][0]["name"] = value["tool_name"].clone();
                }
            }
            // A completed ACP call can be the first record with arguments
            // (including after a tail window). Preserve that call's identity.
            if !positions.contains_key(id) {
                if let Some(name) = value["tool_name"].as_str() {
                    positions.insert(id.to_owned(), entries.len());
                    entries.push(json!({"type": "assistant", "timestamp": value["timestamp"],
                        "content": [{"type": "tool_use", "id": id, "name": name, "input": value["tool_input"]}]}));
                } else {
                    entries.push(value);
                    continue;
                }
            }
            results.insert(id.to_owned(), value);
        } else {
            entries.push(value);
        }
    }
    let mut paired = Vec::new();
    for entry in entries {
        let result = entry["content"][0]["id"].as_str().and_then(|id| results.remove(id));
        paired.push(entry);
        if let Some(result) = result {
            paired.push(result);
        }
    }
    paired
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RenderOpts, events_to_segments, parse_transcript_values, segments_to_markdown};

    #[test]
    fn parallel_updates_render_once_with_their_own_results() {
        let call = |id, name, input| {
            json!({"type": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": name, "input": input} ]})
        };
        let result = |id, text| json!({"type": "tool_result", "tool_use_id": id, "content": text});
        let entries = [
            call("a", "Write", Value::Null),
            call("b", "Bash", json!({"command": "pnpm --version"})),
            call(
                "a",
                "Write",
                json!({"file_path": "/workspace/example.txt", "content": "hello"}),
            ),
            result("b", "pnpm-result"),
            result("a", "write-result"),
        ];
        let events = parse_transcript_values(entries);
        let markdown = segments_to_markdown(&events_to_segments(&events, &RenderOpts::default()));
        assert_eq!(markdown.matches("pnpm --version").count(), 1);
        assert!(!markdown.contains("unknown"));
        assert!(markdown.find("example.txt").unwrap() < markdown.find("write-result").unwrap());
        assert!(markdown.find("write-result").unwrap() < markdown.find("pnpm --version").unwrap());
        assert!(markdown.find("pnpm --version").unwrap() < markdown.find("pnpm-result").unwrap());
    }

    #[test]
    fn completion_without_a_start_retains_its_command() {
        let entries = [json!({"type": "tool_result", "tool_use_id": "child:call",
            "tool_name": "Bash", "tool_input": {"command": "false"}, "content": "failure", "is_error": true})];
        let paired = pair(entries);
        assert_eq!(paired[0]["content"][0]["input"]["command"], "false");
        assert_eq!(paired[1]["is_error"], true);
    }
}
