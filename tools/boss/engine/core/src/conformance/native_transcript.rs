//! Per-harness native-dialect transcript fixtures for post-hoc normalize.
//!
//! The completion-suite test that iterates every registered driver feeds each
//! slug a **canonical** entry (the shape `normalize_transcript_entry` is
//! contracted to produce). That covers the post-hoc read path but does not
//! prove that each driver's *native* dialect actually normalizes into that
//! shape. A driver registered without a working normalizer would pass the
//! canonical test and still drop markers on real runs.
//!
//! This module holds one native-dialect fixture per CLI harness
//! ([`crate::driver::DriverDescriptor::harness`]) and asserts:
//! 1. every registered driver's harness has a fixture (fails closed on a new harness);
//! 2. normalizing that fixture through each registered driver surfaces a
//!    well-formed `[blocked]` marker as assistant text;
//! 3. every driver whose harness is [`crate::driver::HARNESS_AGY`] resolves
//!    binary discovery and native transcript normalization. The driver, app,
//!    and runner tests exercise durable storage, background tasks, and launch
//!    instruction channels through their production seams.
//!
//! Add a fixture when registering a driver on a new harness. There is no
//! default; missing coverage is a hard test failure.

use std::sync::Arc;

use crate::driver::test_support::AgyHarnessAliasDriver;
use crate::driver::{
    DriverRegistry, HARNESS_AGY, HARNESS_CLAUDE, HARNESS_CODEX, HARNESS_GROK, HARNESS_KIRO, HARNESS_OPENCODE,
};
use crate::driver_transcript::parse_transcript_with_driver;
use crate::transcript_markdown::{TranscriptEvent, TranscriptEventKind};

const BLOCKED_MARKER: &str = "[blocked] reason=\"native-dialect fixture needs a coordinator decision\"";

/// Real `agy` 1.5.9 transcript for a prompt asking it to reply with exactly
/// [`BLOCKED_MARKER`]. Byte-for-byte what the CLI wrote.
const AGY_BLOCKED_MARKER_CAPTURE: &str = include_str!(env!("AGY_BLOCKED_MARKER_CAPTURE"));

/// Native-dialect JSONL for `harness` carrying [`BLOCKED_MARKER`] as the
/// worker's final answer, in the shape that harness's on-disk transcript
/// actually uses.
///
/// `None` means the harness has no fixture yet — the registry-coverage test
/// fails on any driver using that harness rather than silently skipping it.
fn native_blocked_marker_jsonl(harness: &str) -> Option<String> {
    match harness {
        HARNESS_CLAUDE => Some(format!(
            concat!(
                r#"{{"type":"user","message":{{"content":[{{"type":"text","text":"do the work"}}]}}}}"#,
                "\n",
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":{marker}}}]}}}}"#,
                "\n",
            ),
            marker = serde_json::to_string(BLOCKED_MARKER).unwrap(),
        )),
        HARNESS_CODEX => Some(format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"id":"session-fixture"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"task_started"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"agent_message","message":{marker}}}}}"#,
                "\n",
                r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":{marker}}}]}}}}"#,
                "\n",
            ),
            marker = serde_json::to_string(BLOCKED_MARKER).unwrap(),
        )),
        HARNESS_OPENCODE => {
            // The worker host journals each ACP frame as a JSON-encoded line.
            let frames = [
                (
                    "to_agent",
                    serde_json::json!({"id": 1, "method": "session/new", "params": {}}),
                ),
                (
                    "from_agent",
                    serde_json::json!({"id": 1, "result": {"sessionId": "fixture"}}),
                ),
                (
                    "from_agent",
                    serde_json::json!({
                        "method": "session/update",
                        "params": {"sessionId": "fixture", "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": BLOCKED_MARKER}
                        }}
                    }),
                ),
            ];
            Some(
                frames
                    .into_iter()
                    .enumerate()
                    .map(|(seq, (dir, frame))| {
                        format!(
                            "{}\n",
                            serde_json::json!({
                                "seq": seq + 1, "ts_ms": seq, "dir": dir, "line": frame.to_string()
                            })
                        )
                    })
                    .collect(),
            )
        }
        // Grok writes ACP `session/update` records to updates.jsonl (the path
        // stamped on every hook payload as `transcriptPath`). Shape matches
        // the pane-viability spike samples under
        // tools/boss/docs/investigations/ghostty-grok-pane-viability-artifacts/.
        HARNESS_GROK => Some(format!(
            concat!(
                r#"{{"timestamp":0,"method":"session/update","params":{{"sessionId":"fixture","update":{{"sessionUpdate":"user_message_chunk","content":{{"type":"text","text":"do the work"}}}}}}}}"#,
                "\n",
                r#"{{"timestamp":1,"method":"session/update","params":{{"sessionId":"fixture","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":{marker}}}}}}}}}"#,
                "\n",
            ),
            marker = serde_json::to_string(BLOCKED_MARKER).unwrap(),
        )),
        // A verbatim `transcript_full.jsonl` from a real `agy` 1.5.9 session
        // (the path every hook payload stamps as `transcriptPath`), captured by
        // asking the CLI to reply with exactly this marker. The prompt row
        // carries the marker text too, so the assertion below proves it is the
        // *model's* row that surfaces as assistant text. The driver's own
        // `agy/testdata/` captures hold the other row shapes.
        HARNESS_AGY => Some(AGY_BLOCKED_MARKER_CAPTURE.to_owned()),
        // Kiro writes `{id, timestamp, payload:{type,…}}` to messages.jsonl
        // under `$KIRO_HOME/sessions/<workspace-key>/<session-id>/` (measured
        // 3.8.1 layout), exercised by registry coverage and retained reads.
        HARNESS_KIRO => Some(format!(
            concat!(
                r#"{{"id":"u","timestamp":"2026-12-03T17:31:13.158Z","payload":{{"type":"user","content":[{{"type":"text","text":"do the work"}}]}}}}"#,
                "\n",
                r#"{{"id":"a","timestamp":"2026-12-03T17:31:21.609Z","payload":{{"type":"assistant","content":[{{"type":"text","text":{marker}}}]}}}}"#,
                "\n",
            ),
            marker = serde_json::to_string(BLOCKED_MARKER).unwrap(),
        )),
        _ => None,
    }
}

fn assistant_texts(events: &[TranscriptEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::AssistantText(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn assert_every_agy_harness_driver_resolves_harness_behaviours(registry: &DriverRegistry) {
    let agy_slugs = registry.slugs_for_harness(HARNESS_AGY);
    assert!(
        !agy_slugs.is_empty(),
        "expected at least one driver registered with harness {HARNESS_AGY:?}",
    );
    let binaries = crate::host_capability_probe::registered_driver_binaries_in(registry);
    for slug in agy_slugs {
        let driver = registry
            .require(slug)
            .unwrap_or_else(|err| panic!("registered slug must resolve: {slug}: {err}"));
        let descriptor = driver.descriptor();
        assert!(descriptor.is_agy_harness(), "{slug} must satisfy is_agy_harness()");

        // Host capability binary probe maps this slug to the `agy` binary.
        assert!(
            binaries.contains(&(slug, descriptor.binary)),
            "{slug} must appear in host capability binary probes with binary {:?}; got {binaries:?}",
            descriptor.binary,
        );

        // Native-dialect transcript conformance resolves by harness and surfaces [blocked].
        let jsonl = native_blocked_marker_jsonl(descriptor.harness).unwrap_or_else(|| {
            panic!(
                "{slug} (harness={}) must resolve a native transcript fixture",
                descriptor.harness
            )
        });
        let texts = assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), &jsonl));
        assert!(
            texts.iter().any(|text| text.contains(BLOCKED_MARKER)),
            "driver {slug}: normalizing its native dialect must surface the [blocked] marker; got {texts:?}",
        );
    }
}

#[test]
fn every_registered_driver_has_a_native_dialect_normalize_fixture() {
    let registry = DriverRegistry::default();
    let mut missing: Vec<(&str, &str)> = registry
        .slugs()
        .filter_map(|slug| {
            let harness = registry.require(slug).expect("registered slug").descriptor().harness;
            native_blocked_marker_jsonl(harness)
                .is_none()
                .then_some((slug, harness))
        })
        .collect();
    missing.sort_unstable();
    assert!(
        missing.is_empty(),
        "registered driver(s) {missing:?} have no native-dialect blocked-marker fixture in \
         conformance::native_transcript; add one when registering a new harness so marker \
         detection is proven against the shape actually written on disk, not only the \
         post-normalize canonical shape",
    );
}

#[test]
fn every_registered_driver_surfaces_blocked_marker_from_its_native_dialect() {
    let registry = DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry
            .require(slug)
            .unwrap_or_else(|err| panic!("registered slug must resolve: {slug}: {err}"));
        let harness = driver.descriptor().harness;
        let jsonl = native_blocked_marker_jsonl(harness).unwrap_or_else(|| {
            panic!(
                "driver {slug} (harness={harness}) has no native-dialect fixture — \
                 every_registered_driver_has_a_native_dialect_normalize_fixture should have failed first"
            )
        });
        let texts = assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), &jsonl));
        assert!(
            texts.iter().any(|text| text.contains(BLOCKED_MARKER)),
            "driver {slug}: normalizing its native dialect must surface the [blocked] marker \
             as assistant text; got {texts:?}",
        );
    }
}

#[test]
fn registered_kiro_surfaces_blocked_marker_from_native_dialect() {
    let registry = DriverRegistry::default();
    let driver = registry
        .require_for_transcript("kiro")
        .expect("registered kiro resolves through require_for_transcript");
    let jsonl = native_blocked_marker_jsonl(driver.descriptor().harness).unwrap_or_else(|| {
        panic!(
            "kiro (harness={}) must resolve a native transcript fixture",
            driver.descriptor().harness
        )
    });
    let texts = assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), &jsonl));
    assert!(
        texts.iter().any(|text| text.contains(BLOCKED_MARKER)),
        "driver kiro: normalizing its native dialect must surface the [blocked] marker; got {texts:?}",
    );
}

#[test]
fn every_agy_harness_driver_in_registry_resolves_harness_behaviours() {
    assert_every_agy_harness_driver_resolves_harness_behaviours(&DriverRegistry::default());

    let with_second_slug = DriverRegistry::default().with_driver(
        "agy-harness-alias",
        Arc::new(AgyHarnessAliasDriver::new("agy-harness-alias")),
    );
    assert_eq!(
        with_second_slug.slugs_for_harness(HARNESS_AGY),
        vec!["agy", "agy-3p", "agy-harness-alias"],
    );
    assert_every_agy_harness_driver_resolves_harness_behaviours(&with_second_slug);
}

#[test]
fn third_party_driver_reuses_harness_routing_and_reads_captured_claude_transcripts() {
    use boss_protocol::DRIVER_SLUG_AGY_3P;

    let registry = DriverRegistry::default();
    assert_eq!(registry.slugs_for_harness(HARNESS_AGY), vec!["agy", "agy-3p"]);
    assert_every_agy_harness_driver_resolves_harness_behaviours(&registry);
    let driver = registry.require(DRIVER_SLUG_AGY_3P).unwrap();
    for fixture in [
        include_str!(env!("AGY_CLAUDE_SONNET_CAPTURE")),
        include_str!(env!("AGY_CLAUDE_OPUS_CAPTURE")),
    ] {
        let events = parse_transcript_with_driver(Some(driver.as_ref()), fixture);
        assert_eq!(assistant_texts(&events), ["PROBE_DONE"]);
    }
}

#[test]
fn opencode_journal_timestamps_reach_canonical_transcript_events() {
    let driver = DriverRegistry::shared()
        .require_for_transcript("bedrock")
        .expect("registered bedrock transcript parser");
    let wire = serde_json::json!({
        "seq": 1,
        "ts_ms": 1_700_000_000_123u64,
        "dir": "from_agent",
        "line": serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "root",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "hello"}
                }
            }
        })
        .to_string(),
    });
    let events = parse_transcript_with_driver(Some(driver.as_ref()), &wire.to_string());
    let event = events
        .iter()
        .find(|event| matches!(event.kind, TranscriptEventKind::AssistantText(_)))
        .expect("assistant event");
    assert_eq!(event.timestamp.as_deref(), Some("2023-11-14T22:13:20.123Z"));
}
