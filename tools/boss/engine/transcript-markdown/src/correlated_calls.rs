//! Pair canonical call records by identity, not by arrival order, without
//! materialising a whole-transcript `Vec<Value>`.
use crate::{TranscriptEvent, TranscriptEventKind};
use serde_json::Value;
use std::collections::HashMap;

/// Parse an iterator of normalized [`Value`]s into [`TranscriptEvent`]s while
/// deduplicating and pairing correlated ACP call records by call id.
///
/// Each input [`Value`] is parsed and dropped immediately. Transcripts whose
/// records carry no call ids (Claude, Codex, etc.) never allocate the pairing
/// maps and return directly in a single pass.
pub(super) fn parse_paired(
    values: impl IntoIterator<Item = Value>,
    parse_one: impl Fn(&Value, &mut u64) -> Vec<TranscriptEvent>,
) -> Vec<TranscriptEvent> {
    let mut events = Vec::<TranscriptEvent>::new();
    let mut positions = HashMap::<String, usize>::new();
    let mut index_ids = HashMap::<usize, String>::new();
    let mut results = HashMap::<String, TranscriptEvent>::new();
    let mut seq: u64 = 0;

    for value in values {
        let block_type = if value["type"] == "assistant" {
            value["content"]
                .as_array()
                .filter(|blocks| blocks.len() == 1)
                .and_then(|blocks| blocks.first())
                .and_then(|block| {
                    let kind = block["type"].as_str()?;
                    matches!(kind, "tool_use" | "text" | "thinking").then_some((kind, block["id"].as_str()?))
                })
        } else {
            None
        };

        if let Some((kind, id)) = block_type {
            let next_seq = seq;
            let mut parsed = parse_one(&value, &mut seq);
            if let Some(mut event) = parsed.pop() {
                if let Some(&position) = positions.get(id) {
                    // An update keeps the block's identity: `seq` orders the
                    // conversation and keys rows, so consume no new number.
                    event.seq = events[position].seq;
                    seq = next_seq;
                    events[position] = event;
                } else {
                    let position = events.len();
                    positions.insert(id.to_owned(), position);
                    if kind == "tool_use" {
                        index_ids.insert(position, id.to_owned());
                    }
                    events.push(event);
                }
            }
        } else if value["type"] == "tool_result"
            && let Some(id) = value["tool_use_id"].as_str()
        {
            if let Some(&position) = positions.get(id)
                && value["tool_input"].as_object().is_some_and(|input| !input.is_empty())
                && let TranscriptEventKind::ToolUse { name, input } = &mut events[position].kind
            {
                // Completion carries the merged ACP arguments, including any
                // fields that arrived after the first visible call update.
                *input = value["tool_input"].clone();
                if let Some(tool_name) = value["tool_name"].as_str() {
                    *name = tool_name.to_owned();
                }
            }
            // A completed ACP call can be the first record with arguments
            // (including after a tail window). Preserve that call's identity.
            if !positions.contains_key(id) {
                if let Some(name) = value["tool_name"].as_str() {
                    let position = events.len();
                    let s = seq;
                    seq += 1;
                    positions.insert(id.to_owned(), position);
                    index_ids.insert(position, id.to_owned());
                    events.push(TranscriptEvent {
                        seq: s,
                        kind: TranscriptEventKind::ToolUse {
                            name: name.to_owned(),
                            input: value.get("tool_input").cloned().unwrap_or(Value::Null),
                        },
                        timestamp: value.get("timestamp").and_then(|v| v.as_str()).map(|s| s.to_owned()),
                        model: None,
                    });
                } else {
                    events.extend(parse_one(&value, &mut seq));
                    continue;
                }
            }
            if let Some(event) = parse_one(&value, &mut seq).pop() {
                results.insert(id.to_owned(), event);
            }
        } else {
            events.extend(parse_one(&value, &mut seq));
        }
    }

    if results.is_empty() {
        return events;
    }

    let mut paired = Vec::with_capacity(events.len() + results.len());
    let mut next_seq: u64 = 0;
    for (index, mut event) in events.into_iter().enumerate() {
        event.seq = next_seq;
        next_seq += 1;
        paired.push(event);
        if let Some(mut result) = index_ids.get(&index).and_then(|id| results.remove(id)) {
            result.seq = next_seq;
            next_seq += 1;
            paired.push(result);
        }
    }
    paired
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RenderOpts, events_to_segments, parse_transcript_values, segments_to_markdown};
    use serde_json::json;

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
        let events = parse_transcript_values(entries);
        assert_eq!(events.len(), 2);
        match &events[0].kind {
            TranscriptEventKind::ToolUse { name, input } => {
                assert_eq!(name, "Bash");
                assert_eq!(input["command"], "false");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        match &events[1].kind {
            TranscriptEventKind::ToolResult { output, is_error } => {
                assert_eq!(output, "failure");
                assert!(*is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[1].seq, 1);
    }

    #[test]
    fn pending_call_update_keeps_order_and_seq() {
        let call = |id, command| {
            json!({"type": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}} ]})
        };
        let events = parse_transcript_values([call("a", "first"), call("b", "second"), call("a", "updated")]);
        let calls: Vec<(u64, &str)> = events
            .iter()
            .map(|event| match &event.kind {
                TranscriptEventKind::ToolUse { input, .. } => (event.seq, input["command"].as_str().unwrap()),
                other => panic!("expected ToolUse, got {other:?}"),
            })
            .collect();
        assert_eq!(calls, vec![(0, "updated"), (1, "second")]);
    }

    #[test]
    fn unpaired_records_stream_with_monotonic_seq() {
        let entries = [
            json!({"type": "user", "content": "hello"}),
            json!({"type": "assistant", "content": [{"type": "text", "text": "hi"}]}),
            json!({"type": "tool_result", "tool_use_id": "orphan", "content": "out"}),
        ];
        let events = parse_transcript_values(entries);
        assert_eq!(events.len(), 3);
        let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![0, 1, 2]);
    }
}
