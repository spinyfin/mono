//! Replays of recorded hook payloads for the call types whose outcome arrives
//! somewhere other than a prompt `PostToolUse`. See `testdata/README.md`.

use super::*;

const SEARCH_WEB: &str = include_str!("testdata/tool_outcomes_1.6.1/search_web.jsonl");
const SCHEDULE: &str = include_str!("testdata/tool_outcomes_1.6.1/schedule.jsonl");
const BACKGROUND_COMMAND: &str = include_str!("testdata/tool_outcomes_1.6.1/background_command.jsonl");
const DAEMON_COMMAND: &str = include_str!("testdata/tool_outcomes_1.6.1/daemon_command.jsonl");
const DENIED_CALLS: &str = include_str!("testdata/tool_outcomes_1.6.1/denied_calls.jsonl");
const DAEMON_EXITS: &str = include_str!("testdata/tool_outcomes_1.6.1/daemon_exits.jsonl");
const DAEMON_STOP_FILE: &str = include_str!("testdata/tool_outcomes_1.6.1/daemon_stop_file.jsonl");
const DAEMON_KILL_REFUSED: &str = include_str!("testdata/tool_outcomes_1.6.1/daemon_kill_refused.jsonl");

fn recorded(capture: &str) -> Vec<Value> {
    capture
        .lines()
        .map(|line| serde_json::from_str(line).expect("recorded hook payload"))
        .collect()
}

/// The unobserved-call messages the session emits while replaying `events`.
fn unobserved(session: &mut AgyProgressSession, events: &[Value]) -> Vec<String> {
    events
        .iter()
        .flat_map(|raw| session.normalize_progress_events(raw).unwrap())
        .filter_map(|event| match event {
            WorkerEvent::Notification { message, .. } => message
                .strip_prefix(crate::codex::UNOBSERVED_COMMAND_MARKER)
                .map(|call| call.trim().to_owned()),
            _ => None,
        })
        .collect()
}

#[test]
fn completed_search_schedule_and_background_calls_are_all_observed() {
    for capture in [SEARCH_WEB, SCHEDULE, BACKGROUND_COMMAND] {
        let events = recorded(capture);
        assert!(events.iter().any(|raw| raw["hookEventName"] == "PostToolUse"));
        assert_eq!(unobserved(&mut stateless(), &events), Vec::<String>::new());
    }
}

#[test]
fn daemon_command_still_running_at_the_idle_stop_is_named() {
    let events = recorded(DAEMON_COMMAND);
    let idle = events
        .iter()
        .position(|raw| raw["hookEventName"] == "Stop" && raw["fullyIdle"] == true)
        .unwrap();

    let calls = unobserved(&mut stateless(), &events[..=idle]);

    let [call] = calls.as_slice() else {
        panic!("expected one unobserved call, got {calls:?}");
    };
    assert!(
        call.starts_with(crate::agy::RUNNING_COMMAND_TAG),
        "started daemon command must carry RUNNING_COMMAND_TAG: {call}"
    );
    assert!(
        call.contains("tool=run_command, command=sleep 100; echo NEVER"),
        "{call}"
    );
    assert!(!crate::agy::unobserved_call_cannot_change_files(call));
}

#[test]
fn daemon_command_resolution_emits_resolved_marker() {
    let events = recorded(DAEMON_COMMAND);
    let mut session = stateless();
    let notifications: Vec<String> = events
        .iter()
        .flat_map(|raw| session.normalize_progress_events(raw).unwrap())
        .filter_map(|event| match event {
            WorkerEvent::Notification { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(notifications.len(), 2, "{notifications:?}");
    assert!(notifications[0].contains(crate::agy::RUNNING_COMMAND_TAG));
    assert!(notifications[1].starts_with(crate::agy::COMMAND_RESOLVED_MARKER));
    assert!(
        notifications[1].contains("tool=run_command, command=sleep 100; echo NEVER"),
        "{notifications:?}"
    );
}

#[test]
fn denied_search_and_schedule_calls_are_unobserved_but_cannot_change_files() {
    // A denied call gets no `PostToolUse`. Boss's adapter reports the denial as
    // `PostToolUseFailure`, which is not completion evidence.
    let events: Vec<Value> = recorded(DENIED_CALLS)
        .into_iter()
        .flat_map(|raw| {
            let failure = (raw["hookEventName"] == "PreToolUse").then(|| {
                let mut failure = raw.clone();
                failure["hookEventName"] = json!("PostToolUseFailure");
                failure["error"] = json!("Boss guard denied execution");
                failure
            });
            std::iter::once(raw).chain(failure)
        })
        .collect();

    let calls = unobserved(&mut stateless(), &events);

    assert_eq!(calls.len(), 2, "{calls:?}");
    for tool in ["tool=search_web", "tool=schedule"] {
        assert!(calls.iter().any(|call| call.ends_with(tool)), "{calls:?}");
    }
    assert!(
        calls
            .iter()
            .all(|call| crate::agy::unobserved_call_cannot_change_files(call))
    );
}

#[test]
fn only_known_file_safe_tools_cannot_change_files() {
    let mut session = stateless();
    session.normalize_progress_events(&session_start(PARENT)).unwrap();
    for name in ["write_file", "invoke_subagent", "call_mcp_tool", "brand_new_tool"] {
        let mut pre = pre_tool_use(PARENT, "unused");
        pre["toolCall"]["name"] = json!(name);
        pre["toolCall"]["id"] = json!(name);
        session.normalize_progress_events(&pre).unwrap();
    }
    let calls = unobserved(&mut session, &[stop(PARENT, true)]);
    assert_eq!(calls.len(), 4, "{calls:?}");
    for call in &calls {
        assert!(!crate::agy::unobserved_call_cannot_change_files(call), "{call}");
    }
    assert!(!crate::agy::unobserved_call_cannot_change_files(
        "agy refused/unobserved tool: conversation=c, missing toolCall.id; completion cannot be correlated"
    ));
    assert!(
        !crate::agy::unobserved_call_cannot_change_files(
            "agy refused/unobserved tool: conversation=c, call=1, tool=run_command, command=echo foo, tool=search_web"
        ),
        "command text containing ', tool=search_web' must not be parsed as the tool name"
    );
}

#[test]
fn unobserved_command_line_is_redacted_and_bounded() {
    let mut session = stateless();
    session.normalize_progress_events(&session_start(PARENT)).unwrap();
    let command = format!("echo token=ghp_{}\n{}", "a".repeat(36), "x".repeat(400));
    session
        .normalize_progress_events(&pre_tool_use(PARENT, &command))
        .unwrap();
    let calls = unobserved(&mut session, &[stop(PARENT, true)]);
    let quoted = calls[0].split_once(", command=").unwrap().1;
    assert!(!quoted.contains("aaaaaaaaaa"), "{quoted}");
    assert!(!quoted.contains('\n'));
    assert!(quoted.ends_with("..."), "{quoted}");
    assert_eq!(quoted.chars().count(), 203);
}

#[test]
fn a_daemon_that_exits_by_itself_is_observed_before_the_idle_stop() {
    for capture in [DAEMON_EXITS, DAEMON_STOP_FILE] {
        assert_eq!(unobserved(&mut stateless(), &recorded(capture)), Vec::<String>::new());
    }
}

#[test]
fn a_daemon_a_later_command_tried_to_kill_is_still_running() {
    let calls = unobserved(&mut stateless(), &recorded(DAEMON_KILL_REFUSED));
    let [call] = calls.as_slice() else {
        panic!("expected one unobserved call, got {calls:?}");
    };
    assert!(call.starts_with(crate::agy::RUNNING_COMMAND_TAG), "{call}");
    assert!(call.contains("while [ ! -f stop ]"), "{call}");
}

#[test]
fn a_denial_reported_after_the_idle_stop_releases_the_command() {
    let events = recorded(DAEMON_COMMAND);
    let idle = events
        .iter()
        .position(|raw| raw["hookEventName"] == "Stop" && raw["fullyIdle"] == true)
        .unwrap();
    let mut session = stateless();
    assert_eq!(unobserved(&mut session, &events[..=idle]).len(), 1);
    let mut failure = events
        .iter()
        .find(|raw| raw["hookEventName"] == "PreToolUse")
        .unwrap()
        .clone();
    failure["hookEventName"] = json!("PostToolUseFailure");
    failure["error"] = json!("Boss guard denied execution");

    let released = session.normalize_progress_events(&failure).unwrap();

    assert!(
        matches!(released.first(), Some(WorkerEvent::Notification { message, .. })
            if message.starts_with(crate::agy::COMMAND_RESOLVED_MARKER)),
        "{released:?}"
    );
}
