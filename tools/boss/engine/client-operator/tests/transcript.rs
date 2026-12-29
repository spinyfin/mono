//! Unit tests for engine-side transcript parsing, driver normalization, and
//! rendering in `boss_client_operator::transcript`.

use boss_client_operator::transcript::{build_transcript_response, parse_transcript_tail_events};
use boss_protocol_client_operator::v1::{TranscriptFormat, transcript_event};
use boss_transcript_markdown::{TranscriptEvent, TranscriptEventKind};

fn assistant_texts(events: &[TranscriptEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::AssistantText(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn parses_claude_dialect_without_driver() {
    let jsonl = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
    let events = parse_transcript_tail_events(jsonl, None, "/tmp/t.jsonl").expect("claude dialect must parse");
    assert_eq!(assistant_texts(&events), vec!["hi".to_owned()]);
}

#[test]
fn parses_codex_rollout_without_driver() {
    let jsonl = concat!(
        r#"{"type":"session_meta","payload":{"id":"s1"}}"#,
        "\n",
        r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"codex reply"}]}}"#,
    );
    let events = parse_transcript_tail_events(jsonl, None, "/tmp/c.jsonl").expect("codex rollout must parse");
    assert_eq!(assistant_texts(&events), vec!["codex reply".to_owned()]);
}

#[test]
fn falls_back_to_grok_driver_for_acp_records_and_joins_tool_calls() {
    let jsonl = concat!(
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello from grok"}}}}"#,
        "\n",
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"echo hi"}}}}"#,
        "\n",
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"tool_call_update","toolCallId":"call-1","rawOutput":{"exit_code":0,"output":"hi"}}}}"#,
        "\n",
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"hook_execution","event_name":"Stop"}}}"#,
    );
    assert!(boss_transcript_markdown::parse_transcript_checked(jsonl).is_err());
    let events = parse_transcript_tail_events(jsonl, Some("grok"), "/tmp/t.jsonl").expect("grok driver must normalize");
    assert_eq!(assistant_texts(&events), vec!["hello from grok".to_owned()]);
    let tool_uses: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::ToolUse { name, input } => Some((name.as_str(), input)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_uses.len(), 1);
    assert_eq!(tool_uses[0].0, "Bash");
    assert_eq!(tool_uses[0].1, &serde_json::json!({"command": "echo hi"}));
    let system_subtypes: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::System { subtype, .. } => Some(subtype.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(system_subtypes, vec![Some("hook_execution".to_owned())]);

    let resp = build_transcript_response(
        "exec_1".into(),
        "/tmp/t.jsonl".into(),
        jsonl.lines().map(str::to_owned).collect(),
        false,
        Some("grok"),
        TranscriptFormat::Markdown,
        true,
    )
    .unwrap();
    assert_eq!(resp.line_count, 4);
    assert!(resp.lines.is_empty());
    let rendered = resp.rendered.unwrap();
    assert!(rendered.contains("hello from grok"), "{rendered}");
    assert!(
        !rendered.contains("echo hi"),
        "--no-tools must omit tool segment: {rendered}"
    );
    assert!(resp.events.iter().any(|e| matches!(
        &e.kind,
        Some(transcript_event::Kind::ToolUse(tu)) if tu.name == "Bash"
    )));
}

#[test]
fn normalizes_kiro_and_withholds_uncorrelated_tool_output() {
    let jsonl = r#"{"payload":{"type":"tool_result","toolCallId":"secret","success":true,"content":"violet-rose-42"}}"#;
    assert!(boss_transcript_markdown::parse_transcript_checked(jsonl).is_err());
    for format in [TranscriptFormat::Text, TranscriptFormat::Markdown] {
        let resp = build_transcript_response(
            "exec_k".into(),
            "/tmp/messages.jsonl".into(),
            vec![jsonl.to_owned()],
            false,
            Some("kiro"),
            format,
            false,
        )
        .unwrap();
        let rendered = resp.rendered.unwrap();
        assert!(!rendered.contains("violet-rose-42"), "{rendered}");
        assert!(rendered.contains("output withheld"), "{rendered}");
    }
}

#[test]
fn errors_on_unrecognized_content_and_unknown_or_empty_normalization() {
    let unknown_grok = concat!(
        r#"{"method":"session/update","params":{"sessionId":"s1","update":{"#,
        r#""sessionUpdate":"totally_unknown_variant","foo":"bar"}}}"#,
    );
    for (content, driver) in [
        (unknown_grok, Some("grok")),
        (r#"{"totally":"unrecognised"}"#, None),
        (r#"{"totally":"unrecognised"}"#, Some("not-a-real-driver")),
    ] {
        let err = parse_transcript_tail_events(content, driver, "/tmp/t.jsonl").expect_err("must surface schema error");
        assert!(err.to_string().contains("rendering transcript"), "{err}");
    }
}

#[test]
fn jsonl_format_returns_raw_lines_without_parsing() {
    let raw = vec![r#"{"not":"a transcript schema"}"#.to_owned()];
    let resp = build_transcript_response(
        "exec_j".into(),
        "/tmp/raw.jsonl".into(),
        raw.clone(),
        true,
        None,
        TranscriptFormat::Jsonl,
        false,
    )
    .unwrap();
    assert_eq!(resp.lines, raw);
    assert_eq!(resp.line_count, 1);
    assert!(resp.truncated);
    assert!(resp.events.is_empty());
    assert!(resp.rendered.is_none());
}
