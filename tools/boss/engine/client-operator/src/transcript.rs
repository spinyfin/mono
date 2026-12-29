//! Engine-side transcript parsing, driver normalization, and rendering for
//! `RunsService.GetExecutionTranscript`.

use boss_engine_driver::{DriverRegistry, normalized_transcript_values};
use boss_protocol_client::DEFAULT_PAGE_BYTES;
use boss_protocol_client_operator::v1 as proto;
use boss_transcript_markdown::{RenderOpts, TranscriptEvent, TranscriptEventKind};
use prost::Message as _;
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
                    let events = boss_transcript_markdown::parse_transcript_values(normalized_transcript_values(
                        Some(driver.as_ref()),
                        joined,
                    ));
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

fn effective_chunk_budget(max_response_bytes: u64) -> usize {
    if max_response_bytes == 0 {
        DEFAULT_PAGE_BYTES
    } else {
        usize::try_from(max_response_bytes)
            .unwrap_or(DEFAULT_PAGE_BYTES)
            .min(DEFAULT_PAGE_BYTES)
    }
}

fn chunk_utf8_string(text: &str, start_byte: usize, budget_bytes: usize) -> Result<(String, Option<u64>), Box<Status>> {
    if start_byte >= text.len() {
        return Ok((String::new(), None));
    }
    if !text.is_char_boundary(start_byte) {
        return Err(Box::new(Status::invalid_argument(
            "chunk_offset is not on a UTF-8 character boundary",
        )));
    }
    let mut end = start_byte.saturating_add(budget_bytes).min(text.len());
    while end > start_byte && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == start_byte {
        // Ensure forward progress even when `budget_bytes` is smaller than one UTF-8 character.
        end = text[start_byte..]
            .chars()
            .next()
            .map_or(text.len(), |ch| start_byte + ch.len_utf8());
    }
    let next = (end < text.len()).then_some(end as u64);
    Ok((text[start_byte..end].to_owned(), next))
}

/// Build the `GetExecutionTranscriptResponse` from raw tail lines returned by
/// `handle_tail_run_transcript`, bounded to a unary chunk under `MAX_FRAME_BYTES`.
#[allow(clippy::too_many_arguments)]
pub fn build_transcript_response(
    run_id: String,
    transcript_path: String,
    tail: Vec<String>,
    truncated: bool,
    driver: Option<&str>,
    format: proto::TranscriptFormat,
    no_tools: bool,
    chunk_offset: u64,
    max_response_bytes: u64,
) -> Result<proto::GetExecutionTranscriptResponse, Box<Status>> {
    let line_count = tail.len() as u64;
    let offset =
        usize::try_from(chunk_offset).map_err(|_| Box::new(Status::invalid_argument("chunk_offset out of range")))?;
    let budget = effective_chunk_budget(max_response_bytes);
    if format == proto::TranscriptFormat::Jsonl {
        let mut lines = Vec::new();
        let mut used = 0usize;
        let total = tail.len();
        let mut next_chunk_offset = None;
        for line in tail.into_iter().skip(offset) {
            let size = line.len().saturating_add(16);
            if !lines.is_empty() && used.saturating_add(size) > budget {
                next_chunk_offset = Some((offset + lines.len()) as u64);
                break;
            }
            used = used.saturating_add(size);
            lines.push(line);
        }
        if next_chunk_offset.is_none() && offset < total && offset + lines.len() < total {
            next_chunk_offset = Some((offset + lines.len()) as u64);
        }
        return Ok(proto::GetExecutionTranscriptResponse {
            run_id,
            transcript_path,
            lines,
            truncated,
            line_count,
            events: Vec::new(),
            rendered: None,
            next_chunk_offset,
        });
    }
    let joined = tail.join("\n");
    let events = parse_transcript_tail_events(&joined, driver, &transcript_path)
        .map_err(|err| Box::new(Status::failed_precondition(err)))?;
    let render_opts = RenderOpts {
        hide_tools: no_tools,
        ..Default::default()
    };
    let (rendered, proto_events, next_chunk_offset) = match format {
        proto::TranscriptFormat::Text => {
            let text = boss_transcript_markdown::render_text(&events, &render_opts);
            let (chunk, next) = chunk_utf8_string(&text, offset, budget)?;
            (Some(chunk), Vec::new(), next)
        }
        proto::TranscriptFormat::Markdown => {
            let segments = boss_transcript_markdown::events_to_segments(&events, &render_opts);
            let text = boss_transcript_markdown::segments_to_markdown(&segments);
            let (chunk, next) = chunk_utf8_string(&text, offset, budget)?;
            (Some(chunk), Vec::new(), next)
        }
        proto::TranscriptFormat::Unspecified => {
            let total = events.len();
            let mut page = Vec::new();
            let mut used = 0usize;
            let mut next = None;
            for event in events.iter().skip(offset) {
                let proto_event = transcript_event_to_proto(event);
                let size = proto_event.encoded_len().saturating_add(16);
                if !page.is_empty() && used.saturating_add(size) > budget {
                    next = Some((offset + page.len()) as u64);
                    break;
                }
                used = used.saturating_add(size);
                page.push(proto_event);
            }
            if next.is_none() && offset < total && offset + page.len() < total {
                next = Some((offset + page.len()) as u64);
            }
            (None, page, next)
        }
        proto::TranscriptFormat::Jsonl => unreachable!(),
    };
    Ok(proto::GetExecutionTranscriptResponse {
        run_id,
        transcript_path,
        lines: Vec::new(),
        truncated,
        line_count,
        events: proto_events,
        rendered,
        next_chunk_offset,
    })
}
