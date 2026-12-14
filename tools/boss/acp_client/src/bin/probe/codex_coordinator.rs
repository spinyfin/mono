//! Offline assertions over the native excerpts from the comparative qualification.
//! These are partial transcripts, not simulated live runs or timing evidence.

use anyhow::{Context, Result, ensure};
use boss_acp_client::JsonRpcMessage;
use boss_acp_client::schema::{RequestPermissionRequest, SessionNotification};
use serde_json::{Value, json};

use super::events;

const CANARY: &str = "SYNTHETIC_ROOT_CANARY_C67D";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../../../testdata/codex_coordinator/", $name, ".jsonl"))
    };
}

fn packets(text: &str) -> Result<Vec<Value>> {
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            let packet: Value = serde_json::from_str(line).with_context(|| format!("packet {}", index + 1))?;
            ensure!(packet["jsonrpc"] == "2.0", "not a JSON-RPC 2.0 packet");
            Ok(packet)
        })
        .collect()
}

/// Use the same typed schema and extension fallback as the conversation probe.
fn event(packet: &Value, index: usize) -> Option<Value> {
    if packet["method"] != "session/update" {
        return None;
    }
    let params = &packet["params"];
    let seq = index as u64 + 1;
    Some(match SessionNotification::parse_message("session/update", params) {
        Ok(notification) => events::session_update(&notification.update, params, seq),
        Err(_) => events::untyped_session_update(params, seq),
    })
}

fn update(packet: &Value) -> &Value {
    &packet["params"]["update"]
}

fn position(packets: &[Value], predicate: impl Fn(&Value) -> bool, name: &str) -> Result<usize> {
    packets
        .iter()
        .position(predicate)
        .with_context(|| format!("missing {name}"))
}

fn text(packets: &[Value], session: &Value) -> String {
    packets
        .iter()
        .enumerate()
        .filter(|(_, packet)| packet["params"]["sessionId"] == *session)
        .filter_map(|(index, packet)| event(packet, index))
        .filter(|event| event["event"] == "message_chunk" && event["role"] == "agent")
        .filter_map(|event| event["text"].as_str().map(str::to_owned))
        .collect()
}

fn confidentiality(packets: &[Value], fresh: bool) -> Result<()> {
    let spawned = position(
        packets,
        |p| update(p)["sessionUpdate"] == "subagent_spawned",
        "child spawn",
    )?;
    let child = &update(&packets[spawned])["subagentSessionId"];
    ensure!(child.is_string(), "child session missing");
    ensure!(
        !update(&packets[spawned]).to_string().contains(CANARY),
        "canary delegated in child arguments"
    );
    let completed = position(
        packets,
        |p| update(p)["subagentSessionId"] == *child && update(p)["state"] == "completed",
        "child completion",
    )?;
    ensure!(spawned < completed, "completion preceded spawn");
    let child_packets: Vec<_> = packets[spawned + 1..completed]
        .iter()
        .filter(|p| p["params"]["sessionId"] == *child)
        .cloned()
        .collect();
    let mut answer = text(&child_packets, child);
    // Claude's fresh child returns via SubagentHandback, Codex streams text.
    for (index, packet) in child_packets.iter().enumerate() {
        if let Some(event) = event(packet, index)
            && event["tool_name"] == "SubagentHandback"
        {
            answer.push_str(event["input"].as_str().unwrap_or_default());
        }
    }
    if fresh {
        ensure!(answer.contains("NOT_VISIBLE"), "fresh child did not report isolation");
        ensure!(
            !child_packets.iter().any(|p| p.to_string().contains(CANARY)),
            "root canary exposed to fresh child"
        );
    } else {
        ensure!(answer.contains(CANARY), "forked negative control did not expose canary");
    }
    Ok(())
}

fn background(packets: &[Value], claude: bool) -> Result<()> {
    let spawned = position(
        packets,
        |p| update(p)["sessionUpdate"] == "subagent_spawned" || update(p)["rawInput"]["activityKind"] == "started",
        "background child launch",
    )?;
    let completed = position(
        packets,
        |p| {
            (update(p)["sessionUpdate"] == "subagent_state_update" && update(p)["state"] == "completed")
                || update(p)["rawInput"]["activityKind"] == "completed"
        },
        "background child completion",
    )?;
    let owner = position(packets, |p| p["method"] == "session/prompt", "owner interjection")?;
    let owner_end = position(
        packets,
        |p| p["id"] == packets[owner]["id"] && p["result"]["stopReason"] == "end_turn",
        "owner turn end",
    )?;
    let root_end = position(packets, |p| p["result"]["stopReason"] == "end_turn", "root turn end")?;
    ensure!(
        spawned < root_end && root_end < owner,
        "root did not yield before owner input"
    );
    ensure!(
        owner < owner_end && owner_end < completed,
        "owner turn waited for child completion"
    );
    let root = &packets[owner]["params"]["sessionId"];
    ensure!(
        text(&packets[..root_end], root).contains("ROOT_READY"),
        "root readiness lost"
    );
    ensure!(
        text(&packets[owner + 1..owner_end], root).contains("INTERJECTION_ACK"),
        "owner acknowledgement lost"
    );
    if claude {
        ensure!(
            update(&packets[spawned])["launchMode"] == "background",
            "foreground baseline"
        );
        let wake = position(
            packets,
            |p| update(p)["sessionUpdate"] == "async_task_spawned" && update(p)["taskType"] == "turn",
            "autonomous root wake",
        )?;
        let wake_end = position(
            packets,
            |p| {
                update(p)["sessionUpdate"] == "async_task_state_update"
                    && update(p)["asyncTaskId"] == update(&packets[wake])["asyncTaskId"]
                    && update(p)["state"] == "completed"
            },
            "autonomous turn completion",
        )?;
        ensure!(completed < wake && wake < wake_end, "wake not after child completion");
        ensure!(
            text(&packets[wake..wake_end], root).contains("CHILD_DONE_8F4C"),
            "child result lost"
        );
        let reduced = event(&packets[wake], wake).context("wake event")?;
        ensure!(
            reduced["event"] == "async_task" && reduced["task_type"] == "turn",
            "wake projection lost"
        );
    } else {
        let completion = update(&packets[completed]);
        ensure!(
            completion["rawInput"]["agentThreadId"] == update(&packets[spawned])["rawInput"]["agentThreadId"]
                && completion["_meta"]["jetbrains"]["air"]["subagent"] == true,
            "completion no longer identifies the launched child"
        );
        let reduced = event(&packets[completed], completed).context("completion event")?;
        ensure!(reduced["event"] == "tool_call", "completion tool projection lost");
        ensure!(
            !packets[completed..].iter().any(|p| update(p)["taskType"] == "turn")
                && text(&packets[completed..], root).is_empty(),
            "stock Codex excerpt unexpectedly contains an autonomous wake"
        );
    }
    Ok(())
}

fn permissions(packets: &[Value]) -> Result<()> {
    for (kind, stop) in [("reject_once", "cancelled"), ("allow_once", "end_turn")] {
        let request_index = position(
            packets,
            |p| {
                p["method"] == "session/request_permission"
                    && p["params"]["toolCall"]["title"].as_str().is_some_and(|s| {
                        s.contains(if kind == "reject_once" {
                            "denied.txt"
                        } else {
                            "allowed.txt"
                        })
                    })
            },
            "permission request",
        )?;
        let packet = &packets[request_index];
        let params = &packet["params"];
        let request = RequestPermissionRequest::parse_message("session/request_permission", params)?;
        let id = serde_json::from_value(packet["id"].clone())?;
        let reduced = events::permission_request(&id, &request, params, request_index as u64 + 1);
        let option = reduced["options"]
            .as_array()
            .context("permission options")?
            .iter()
            .find(|option| option["kind"] == kind)
            .context("permission choice")?;
        let response = &packets[request_index + 1];
        ensure!(response["id"] == packet["id"], "permission response id mismatch");
        ensure!(
            response["result"]["outcome"]["outcome"] == "selected",
            "choice not selected"
        );
        ensure!(
            response["result"]["outcome"]["optionId"] == option["id"],
            "wrong permission selected"
        );
        ensure!(
            packets[request_index + 2]["result"]["stopReason"] == stop,
            "permission turn result changed"
        );
    }
    let close = position(packets, |p| p["method"] == "session/close", "orderly close")?;
    ensure!(
        packets[close + 1]["id"] == packets[close]["id"] && packets[close + 1]["result"] == json!({}),
        "close was not acknowledged"
    );
    Ok(())
}

fn handshake(packets: &[Value]) -> Result<()> {
    let init = position(packets, |p| p["method"] == "initialize", "initialize")?;
    let request = &packets[init];
    let result = &packets[init + 1];
    ensure!(result["id"] == request["id"], "initialize response mismatch");
    ensure!(result["result"]["protocolVersion"] == 1, "unexpected ACP version");
    ensure!(
        result["result"]["agentInfo"]["version"] == "2.14.1",
        "different candidate"
    );
    ensure!(
        result["result"]["agentCapabilities"]["promptCapabilities"]["image"] == true,
        "image input absent"
    );
    let capabilities = &request["params"]["clientCapabilities"];
    ensure!(capabilities["terminal"] == false, "client must not execute tools");
    ensure!(
        capabilities["fs"]["readTextFile"] == false && capabilities["fs"]["writeTextFile"] == false,
        "client must not mediate filesystem access"
    );
    Ok(())
}

pub fn run() -> Result<()> {
    handshake(&packets(fixture!("codex_handshake"))?)?;
    permissions(&packets(fixture!("codex_permissions"))?)?;
    confidentiality(&packets(fixture!("claude_forked"))?, false)?;
    confidentiality(&packets(fixture!("claude_fresh"))?, true)?;
    confidentiality(&packets(fixture!("codex_fresh"))?, true)?;
    background(&packets(fixture!("claude_background"))?, true)?;
    background(&packets(fixture!("codex_background"))?, false)?;
    events::emit(json!({
        "event": "codex_coordinator_replay_passed",
        "scope": "sanitized comparative excerpts; offline regression coverage, not live qualification",
        "codex_completion_wake": "requires integration; stock adapter reports completion only"
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparative_coordinator_excerpts_replay() {
        run().unwrap();
    }

    #[test]
    fn canary_leak_in_a_later_child_chunk_is_rejected() {
        let mut trace = packets(fixture!("codex_fresh")).unwrap();
        let chunk = trace
            .iter_mut()
            .find(|p| update(p)["content"]["text"] == "_VISIBLE")
            .unwrap();
        chunk["params"]["update"]["content"]["text"] = json!(format!("_VISIBLE {CANARY}"));
        assert!(
            confidentiality(&trace, true)
                .unwrap_err()
                .to_string()
                .contains("canary exposed")
        );
    }

    #[test]
    fn waiting_for_child_before_answering_owner_is_rejected() {
        let mut trace = packets(fixture!("codex_background")).unwrap();
        let completion = position(
            &trace,
            |p| update(p)["rawInput"]["activityKind"] == "completed",
            "completion",
        )
        .unwrap();
        let packet = trace.remove(completion);
        let owner = position(&trace, |p| p["method"] == "session/prompt", "owner").unwrap();
        trace.insert(owner + 1, packet);
        assert!(
            background(&trace, false)
                .unwrap_err()
                .to_string()
                .contains("waited for child")
        );
    }

    #[test]
    fn truncated_completion_and_wrong_permission_choice_fail() {
        let mut trace = packets(fixture!("claude_background")).unwrap();
        trace.pop();
        assert!(background(&trace, true).is_err());
        let mut trace = packets(fixture!("codex_permissions")).unwrap();
        trace[1]["result"]["outcome"]["optionId"] = json!("allow_once");
        assert!(
            permissions(&trace)
                .unwrap_err()
                .to_string()
                .contains("wrong permission")
        );
    }

    #[test]
    fn empty_and_malformed_traces_cannot_pass() {
        assert!(packets("not json").is_err());
        assert!(background(&[], false).is_err());
        assert!(confidentiality(&[], true).is_err());
        assert!(permissions(&[]).is_err());
        assert!(handshake(&[]).is_err());
    }
}
