//! Engine-side transcript parsing, driver normalization, and rendering for
//! `RunsService.GetExecutionTranscript`.

use boss_engine_driver::{AgentDriver, DriverRegistry};
use boss_protocol_client_operator::v1 as proto;
use boss_transcript_markdown::{RenderOpts, TranscriptEvent, TranscriptEventKind};
use serde_json::Value;
use tonic::Status;

/// Parse a transcript tail (`joined` JSONL lines) into normalized events.
///
/// Tries the raw Claude Code / Codex rollout schema first. When that fails
/// (for example Grok ACP `session/update` or Kiro `messages.jsonl`), falls
/// back to reshaping through the run's driver via [`DriverRegistry`] before
/// parsing again. Unknown or missing drivers, or drivers that normalize
/// non-empty content to no events, surface the original schema error.
pub fn parse_transcript_tail_events(
    joined: &str,
    driver_slug: Option<&str>,
    transcript_path: &str,
) -> Result<Vec<TranscriptEvent>, String> {
    match boss_transcript_markdown::parse_transcript_checked(joined) {
        Ok(events) => Ok(events),
        Err(err) => {
            let normalizer = driver_slug.and_then(|slug| DriverRegistry::default().require_for_transcript(slug).ok());
            match normalizer {
                Some(driver) => {
                    let events = parse_with_driver(driver.as_ref(), joined);
                    let has_content = joined.lines().any(|line| !line.trim().is_empty());
                    if events.is_empty() && has_content {
                        Err(format!("rendering transcript {transcript_path}: {err}"))
                    } else {
                        Ok(events)
                    }
                }
                None => Err(format!("rendering transcript {transcript_path}: {err}")),
            }
        }
    }
}

fn parse_with_driver(driver: &dyn AgentDriver, content: &str) -> Vec<TranscriptEvent> {
    let mut session = driver.transcript_session();
    let values = content.lines().filter_map(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let raw = serde_json::from_str::<Value>(trimmed).ok()?;
        Some(match session.as_mut() {
            Some(session) => session.normalize_transcript_entry(raw),
            None => driver.normalize_transcript_entry(raw),
        })
    });
    boss_transcript_markdown::parse_transcript_values(values)
}

/// Convert a parsed [`TranscriptEvent`] into its `boss.client.v1` protobuf form.
pub fn transcript_event_to_proto(event: &TranscriptEvent) -> proto::TranscriptEvent {
    let kind = match &event.kind {
        TranscriptEventKind::UserText(text) => proto::transcript_event::Kind::UserText(text.clone()),
        TranscriptEventKind::AssistantText(text) => proto::transcript_event::Kind::AssistantText(text.clone()),
        TranscriptEventKind::Thinking(text) => proto::transcript_event::Kind::Thinking(text.clone()),
        TranscriptEventKind::ToolUse { name, input } => {
            proto::transcript_event::Kind::ToolUse(proto::TranscriptToolUse {
                name: name.clone(),
                input_json: serde_json::to_string(input).expect("transcript tool input JSON serializes"),
            })
        }
        TranscriptEventKind::ToolResult { output, is_error } => {
            proto::transcript_event::Kind::ToolResult(proto::TranscriptToolResult {
                output: output.clone(),
                is_error: *is_error,
            })
        }
        TranscriptEventKind::System { subtype, body } => {
            proto::transcript_event::Kind::System(proto::TranscriptSystemEvent {
                subtype: subtype.clone(),
                body: body.clone(),
            })
        }
    };
    proto::TranscriptEvent {
        seq: event.seq,
        timestamp: event.timestamp.clone(),
        model: event.model.clone(),
        kind: Some(kind),
    }
}

/// Build the `GetExecutionTranscriptResponse` from raw tail lines returned by
/// `handle_tail_run_transcript`.
pub fn build_transcript_response(
    run_id: String,
    transcript_path: String,
    tail: Vec<String>,
    truncated: bool,
    driver: Option<&str>,
    format: proto::TranscriptFormat,
    no_tools: bool,
) -> Result<proto::GetExecutionTranscriptResponse, Box<Status>> {
    let line_count = tail.len() as u64;
    if format == proto::TranscriptFormat::Jsonl {
        return Ok(proto::GetExecutionTranscriptResponse {
            run_id,
            transcript_path,
            lines: tail,
            truncated,
            line_count,
            events: Vec::new(),
            rendered: None,
        });
    }
    let joined = tail.join("\n");
    let events = parse_transcript_tail_events(&joined, driver, &transcript_path)
        .map_err(|err| Box::new(Status::failed_precondition(err)))?;
    let render_opts = RenderOpts {
        hide_tools: no_tools,
        ..Default::default()
    };
    let rendered = match format {
        proto::TranscriptFormat::Text => Some(boss_transcript_markdown::render_text(&events, &render_opts)),
        proto::TranscriptFormat::Markdown => {
            let segments = boss_transcript_markdown::events_to_segments(&events, &render_opts);
            Some(boss_transcript_markdown::segments_to_markdown(&segments))
        }
        proto::TranscriptFormat::Unspecified => None,
        proto::TranscriptFormat::Jsonl => unreachable!(),
    };
    Ok(proto::GetExecutionTranscriptResponse {
        run_id,
        transcript_path,
        lines: Vec::new(),
        truncated,
        line_count,
        events: events.iter().map(transcript_event_to_proto).collect(),
        rendered,
    })
}
