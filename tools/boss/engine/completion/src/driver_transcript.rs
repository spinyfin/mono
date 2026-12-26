//! Driver-aware transcript reads and existing-run driver resolution.
//!
//! Resolution includes guard-only drivers for interrupt, pane monitoring,
//! delivery, teardown and recovery of recorded launches; dispatch still uses
//! the dispatch-only registry lookup.
//!
//! Every post-hoc read of a finished worker's transcript — the Stop-boundary
//! marker scans (`[blocked]`, `[effort-escalation]`, `[deferred-scope]`),
//! the triage-decision fallback, the PR-URL prose
//! fallback — parses `work_runs.transcript_path` into
//! [`crate::transcript_markdown`] events. That file is written by the agent,
//! in the agent's own dialect: Claude Code writes its `message`-enveloped
//! JSONL; Codex writes a `session_meta`/`event_msg`/`response_item` rollout;
//! a future driver writes something else again.
//!
//! Parsing that file *directly* therefore only ever worked for Claude. On a
//! Codex run every rollout record has a top-level `type` the Claude parser
//! does not recognise, so the parse yielded zero assistant turns, the reader
//! reported "no assistant text", and the marker scans returned without
//! looking at anything — the sanctioned `[blocked]` marker a worker had
//! correctly emitted produced no attention item at all, and the work item was
//! redispatched as if nothing had been said (field incident: a Codex worker
//! reported an unwritable `.jj` lock file in the exact documented format and
//! the only attention items on the row were churn-guard parks).
//!
//! The driver abstraction already owns the fix:
//! [`AgentDriver::normalize_transcript_entry`] (and the stateful
//! [`AgentDriver::transcript_session`] for dialects that split a tool call
//! across records) reshapes one native entry into the canonical entry shape.
//! That capability was wired into the live-status tail only. This module is
//! the same wiring for the post-hoc read side, so marker handling is
//! driver-agnostic by construction: a driver is asked to normalize its own
//! transcript, and nothing here knows what a rollout, a hook payload, or any
//! other backend-specific record looks like.

use std::sync::Arc;

use serde_json::Value;

use crate::driver::{AgentDriver, DriverRegistry};
use crate::transcript_markdown::TranscriptEvent;
use crate::work::{WorkDb, WorkExecution};
use boss_protocol::ExecutionKind;

/// Guide launch configuration is persisted before the pane starts, unlike
/// the execution launch stamp, which is written after spawn returns.
pub fn guide_launch_config(work_db: &WorkDb, execution: &WorkExecution) -> Option<(String, String)> {
    if execution.kind != ExecutionKind::PrReviewGuide {
        return None;
    }
    match work_db.pr_review_guide_attempt_for_execution(&execution.id) {
        Ok(Some(attempt)) => Some((attempt.driver?, attempt.model?)),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(execution_id = %execution.id, %error, "could not read guide launch configuration");
            None
        }
    }
}

/// The [`AgentDriver`] governing `execution_id`, resolved through the same
/// precedence used at spawn time: a review-pool run always resolves to
/// [`boss_execution_contracts::pool_dispatch_policy_for_worker_id`]'s fixed driver,
/// ahead of and overriding the reviewed row's own
/// `tasks.driver` → `products.default_driver` → engine-default chain
/// ([`WorkDb::get_execution_driver_slug`]) — exactly the precedence
/// `SpawnResolutionInput::pool_policy_driver` applies at spawn. Automation
/// triage and other automation-pool work resolve the driver stamped at
/// insert (traffic allocation) or spawn. The resolved slug is looked up in
/// the same [`DriverRegistry`] every other call site uses.
///
/// Without the review-pool override, a `pr_review` execution would resolve
/// the *reviewed row's* driver instead of the driver the run actually used
/// — parsing a Claude reviewer's transcript with a non-Claude producer,
/// which silently discards a valid prose-recovered result.
///
/// `None` (with a WARN) when the execution has no resolvable slug or the slug
/// is not registered in this binary. Callers fall back to an un-normalized
/// parse rather than failing the read outright: the fallback is exactly the
/// historical behaviour, and dropping a whole Stop-boundary read on a slug
/// lookup would lose markers that a raw parse can still recover.
pub fn driver_for_execution(work_db: &WorkDb, execution_id: &str) -> Option<Arc<dyn AgentDriver>> {
    let slug = resolve_execution_driver_slug(work_db, execution_id)?;
    require_driver_slug(DriverRegistry::shared(), work_db, execution_id, &slug)
}

/// The driver frozen onto `execution_id` at spawn
/// ([`WorkDb::launched_driver_slug`]: `work_executions.driver` with a
/// non-empty `model`). An allocated-but-unlaunched row is not a spawn.
///
/// Re-adoption and tmux session adoption must use this rather than
/// [`driver_for_execution`]: the latter re-derives from the current worker
/// id and pool policy, which can paint a Codex spawn as Claude Code after
/// an engine restart. When the launch tuple was never written (a crash
/// between pane start and the stamp), first uses the batch member's requested
/// driver or a review-guide attempt
/// configuration persisted before spawn, then falls through to
/// [`driver_for_execution`]. If live resolution also has no driver, uses
/// the engine default for this unstamped legacy case only.
///
/// A stamp that is present but unregistered (renamed, removed, or
/// corrupted) is distinct from the unset-column case: this returns
/// `None` rather than re-deriving from live policy, which would
/// silently relabel the run as a different driver.
pub fn driver_for_spawned_execution(work_db: &WorkDb, execution_id: &str) -> Option<Arc<dyn AgentDriver>> {
    driver_for_spawned_execution_in(DriverRegistry::shared(), work_db, execution_id)
}

fn driver_for_spawned_execution_in(
    registry: &DriverRegistry,
    work_db: &WorkDb,
    execution_id: &str,
) -> Option<Arc<dyn AgentDriver>> {
    match work_db.launched_driver_slug(execution_id) {
        Ok(Some(slug)) if !slug.trim().is_empty() => {
            match require_driver_for_state(registry, work_db, execution_id, &slug) {
                Ok(driver) => return Some(driver),
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        driver = %slug,
                        %err,
                        "driver transcript: launched driver slug is present but unregistered; \
                         not re-deriving from live worker-id or pool policy",
                    );
                    return None;
                }
            }
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                execution_id,
                error = %format!("{err:#}"),
                "driver transcript: launched-driver lookup failed; falling back to live resolution",
            );
        }
    }
    // Batch member policy is durable before launch and overrides the physical
    // review slot's pool policy, including the crash-before-launch-stamp window.
    match work_db.review_batch_member_for_execution(execution_id) {
        Ok(Some(member)) => return require_driver_slug(registry, work_db, execution_id, &member.requested_driver),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(execution_id, %error, "could not read batch launch driver");
            return None;
        }
    }
    if let Ok(execution) = work_db.get_execution(execution_id)
        && let Some((slug, _)) = guide_launch_config(work_db, &execution)
    {
        return require_driver_slug(registry, work_db, execution_id, &slug);
    }
    let slug = resolve_execution_driver_slug(work_db, execution_id)
        .unwrap_or_else(|| crate::effort::ENGINE_DEFAULT_DRIVER.to_owned());
    require_driver_slug(registry, work_db, execution_id, &slug)
}

/// Driver slug for `TailRunTranscript`.
///
/// `run_id` may be a `run_*` id or an `exec_*` id. Uses
/// [`driver_for_spawned_execution`] so launch identity, review-batch requested
/// driver, review-guide attempt, live policy, and the engine default stay in
/// one place. An unregistered nonblank launch stamp yields `None`.
pub fn driver_slug_for_transcript_run(work_db: &WorkDb, run_id: &str) -> Option<String> {
    let execution_id = work_db
        .get_run(run_id)
        .map(|run| run.execution_id)
        .unwrap_or_else(|_| run_id.to_owned());
    driver_for_spawned_execution(work_db, &execution_id).map(|driver| driver.descriptor().name.to_owned())
}

fn require_driver_for_state(
    registry: &DriverRegistry,
    work_db: &WorkDb,
    execution_id: &str,
    slug: &str,
) -> anyhow::Result<Arc<dyn AgentDriver>> {
    let runtime_state = work_db.get_driver_runtime_state(execution_id)?;
    Ok(registry.require_for_runtime_state(slug, runtime_state.as_ref())?)
}

fn require_driver_slug(
    registry: &DriverRegistry,
    work_db: &WorkDb,
    execution_id: &str,
    slug: &str,
) -> Option<Arc<dyn AgentDriver>> {
    match require_driver_for_state(registry, work_db, execution_id, slug) {
        Ok(driver) => Some(driver),
        Err(err) => {
            tracing::warn!(
                execution_id,
                driver = %slug,
                %err,
                "driver transcript: unknown driver slug; reading the transcript without \
                 driver normalization",
            );
            None
        }
    }
}

/// The `ClaudeDriver` fail-safe every Stop-boundary fallback site falls back
/// to when its own driver resolution came up empty.
static CLAUDE_FALLBACK: crate::driver::ClaudeDriver = crate::driver::ClaudeDriver;

/// Defaults an already-resolved `Option<&dyn AgentDriver>` — the shape every
/// Stop-boundary fallback site holds after calling [`driver_for_spawned_execution`] or
/// the `read_final_triage_message_with_driver` helper those sites share — to
/// [`crate::driver::ClaudeDriver`]. The single documented home for the
/// `driver.as_deref().unwrap_or(&ClaudeDriver)` idiom, instead of that idiom
/// being spelled out at each call site.
pub fn driver_or_default(driver: Option<&dyn AgentDriver>) -> &dyn AgentDriver {
    driver.unwrap_or(&CLAUDE_FALLBACK)
}

/// The driver slug that actually governed `execution_id`'s run, as resolved by
/// `WorkDb::get_execution_driver_slug`: a review-batch member's persisted
/// `requested_driver` first (so a Codex or Antigravity leaf on a `review-N`
/// slot is not relabelled Claude), then the pool's fixed driver for a
/// review-pool worker, else the reviewed row's own `tasks.driver` →
/// `products.default_driver` → engine-default chain. Automation-pool slots
/// have no pin.
pub fn resolve_execution_driver_slug(work_db: &WorkDb, execution_id: &str) -> Option<String> {
    match work_db.get_execution_driver_slug(execution_id) {
        Ok(Some(slug)) => Some(slug),
        Ok(None) => {
            tracing::debug!(
                execution_id,
                "driver transcript: no driver slug resolves for this execution; \
                 reading the transcript without driver normalization",
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                execution_id,
                error = %format!("{err:#}"),
                "driver transcript: driver slug lookup failed; reading the transcript \
                 without driver normalization",
            );
            None
        }
    }
}

/// Parse raw transcript JSONL `content` written by `driver`, normalizing each
/// entry through that driver first.
///
/// `driver` is `None` only when the run's driver could not be resolved (see
/// [`driver_for_spawned_execution`]); the entries are then parsed as written, which is
/// what this call site did for every driver before normalization existed here.
/// For the Claude driver the normalization is the identity, so its events are
/// byte-for-byte what they always were.
pub fn parse_transcript_with_driver(driver: Option<&dyn AgentDriver>, content: &str) -> Vec<TranscriptEvent> {
    crate::transcript_markdown::parse_transcript_values(normalized_transcript_values(driver, content))
}

/// Stream the JSONL lines of `content` through `driver`'s transcript
/// normalizer, yielding one canonical-shape [`Value`] per parseable line.
///
/// This is the reshape half of [`parse_transcript_with_driver`], exposed on
/// its own for the readers that need the canonical *records* rather than
/// [`TranscriptEvent`]s — the probe-reply extractor has to group text blocks
/// by the message they came from, which the flattened event stream no longer
/// distinguishes from two adjacent messages.
///
/// A stateful session is used where the driver has one (Codex correlates a
/// tool call with its output across two records), the stateless entry point
/// otherwise — the same two-tier selection `live_status_loop::normalize_lines`
/// makes for the live tail. `driver` is `None` only when the run's driver
/// could not be resolved; the entries are then yielded as written, which is
/// what every call site did before normalization existed here.
///
/// Streams rather than materialising a whole-transcript `Vec<Value>`: a
/// multi-turn Codex rollout can be large, and the only consumer of the
/// intermediate form is whatever parse step follows.
pub fn normalized_transcript_values<'a>(
    driver: Option<&'a dyn AgentDriver>,
    content: &'a str,
) -> impl Iterator<Item = Value> + 'a {
    let mut session = driver.and_then(|driver| driver.transcript_session());
    content.lines().filter_map(move |line| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let raw = serde_json::from_str::<Value>(trimmed).ok()?;
        Some(match (session.as_mut(), driver) {
            (Some(session), _) => session.normalize_transcript_entry(raw),
            (None, Some(driver)) => driver.normalize_transcript_entry(raw),
            (None, None) => raw,
        })
    })
}

/// Resolve `execution_id`'s recorded launch driver and parse `content` through it — the
/// one-call form every post-hoc transcript read should use.
pub fn parse_execution_transcript(work_db: &WorkDb, execution_id: &str, content: &str) -> Vec<TranscriptEvent> {
    let driver = driver_for_spawned_execution(work_db, execution_id);
    parse_transcript_with_driver(driver.as_deref(), content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
    use crate::transcript_markdown::TranscriptEventKind;
    use crate::work::{CreateExecutionInput, ReviewBatchCreateInput, ReviewBatchMemberCreateInput, WorkItemPatch};
    use boss_protocol::{
        ExecutionKind, ExecutionStatus, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase,
        ReviewClassification, ReviewLanguageBucket, ReviewProfile,
    };

    #[test]
    fn recorded_harness_survives_switch_and_rollback_for_live_and_retained_runs() {
        use crate::driver::test_support::{StubDriver, stub_descriptor};
        use crate::driver::{CapabilitySet, DriverRuntimeState};

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Bedrock harness history");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "bedrock", "test-model", None)
            .unwrap();
        let codex: Arc<dyn AgentDriver> = Arc::new(
            StubDriver::new(
                crate::driver::DriverDescriptor {
                    name: "bedrock",
                    harness: "codex",
                    ..stub_descriptor()
                },
                CapabilitySet::new([]),
            )
            .with_hooks_in_worker_settings(true),
        );
        let acp: Arc<dyn AgentDriver> = Arc::new(
            StubDriver::new(
                crate::driver::DriverDescriptor {
                    name: "bedrock",
                    harness: "test-acp",
                    ..stub_descriptor()
                },
                CapabilitySet::new([]),
            )
            .with_hooks_in_worker_settings(true),
        );
        let registry = DriverRegistry::default()
            .with_driver("bedrock", codex.clone())
            .with_alternate_harness("bedrock", acp.clone());
        db.set_driver_runtime_state(
            &execution.id,
            Some(&DriverRuntimeState::new(
                serde_json::json!({"codex_home": "/retained/codex"}),
            )),
        )
        .unwrap();
        let registry = registry.with_driver("bedrock", acp.clone());
        assert!(Arc::ptr_eq(
            &driver_for_spawned_execution_in(&registry, &db, &execution.id).unwrap(),
            &codex,
        ));

        let historical = create_ready_chore_execution(&db, &chore.id);
        let (_, run) = db
            .start_execution_run(&historical.id, "worker-2", "mono", "lease-2", "ws-2", "/tmp/ws-2")
            .unwrap();
        db.record_execution_launch_config(&historical.id, "bedrock", "test-model", None)
            .unwrap();
        db.set_driver_runtime_state(
            &historical.id,
            Some(&DriverRuntimeState::new(serde_json::json!({"harness": "test-acp"}))),
        )
        .unwrap();
        db.finish_execution_run(
            crate::work::FinishExecutionRunInput::builder()
                .execution_id(&historical.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Completed)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        let registry = registry.with_driver("bedrock", codex.clone());
        assert!(Arc::ptr_eq(
            &driver_for_spawned_execution_in(&registry, &db, &historical.id).unwrap(),
            &acp,
        ));
        db.set_driver_runtime_state(
            &historical.id,
            Some(&DriverRuntimeState::new(serde_json::json!({"harness": "unknown"}))),
        )
        .unwrap();
        assert!(driver_for_spawned_execution_in(&registry, &db, &historical.id).is_none());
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

    /// The Codex rollout dialect: the marker rides on an `event_msg` /
    /// `agent_message` record and again on the `response_item` message the
    /// model actually emitted. Neither is readable by the Claude parser.
    fn codex_rollout_with(marker: &str) -> String {
        format!(
            concat!(
                r#"{{"timestamp":"2026-07-27T00:00:00Z","type":"session_meta","payload":{{"id":"s1"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"task_started"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"agent_message","message":{marker}}}}}"#,
                "\n",
                r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":{marker}}}]}}}}"#,
                "\n",
            ),
            marker = serde_json::to_string(marker).unwrap(),
        )
    }

    #[test]
    fn claude_transcript_parses_unchanged_through_its_driver() {
        let jsonl = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"all done"}]}}"#,
            "\n",
        );
        let driver = DriverRegistry::default().require("claude").unwrap();
        assert_eq!(
            assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), jsonl)),
            vec!["all done".to_owned()],
        );
    }

    #[test]
    fn codex_rollout_yields_no_assistant_text_without_driver_normalization() {
        // Pin the path this module actually uses after normalize: raw rollout
        // records fed to the Claude-family values parser (no driver reshape)
        // yield zero assistant turns. Schema-aware `parse_transcript` can
        // recover Codex on its own after the shared Codex rollout path landed,
        // but Stop-boundary reads go through `parse_transcript_with_driver` →
        // `parse_transcript_values`, which still needs the driver's normalizer
        // for non-Claude dialects.
        let jsonl = codex_rollout_with("[blocked] reason=\"cannot write the jj lock file\"");
        let raw_values = jsonl.lines().filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed).ok()
        });
        assert!(
            assistant_texts(&crate::transcript_markdown::parse_transcript_values(raw_values)).is_empty(),
            "Claude-family values parse of raw Codex rollout records must find no assistant text",
        );
    }

    #[test]
    fn codex_lifecycle_fillers_are_not_assistant_text_after_normalize() {
        // session_meta + task_started alone used to produce AssistantText
        // ("turn started") and short-circuit the flush-race retry. Lifecycle
        // fillers must land as system events so all_text stays empty until
        // real agent_message prose arrives.
        let partial = concat!(
            r#"{"type":"session_meta","payload":{"id":"s1"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
        );
        let driver = DriverRegistry::default().require("codex").unwrap();
        let events = parse_transcript_with_driver(Some(driver.as_ref()), partial);
        assert!(
            assistant_texts(&events).is_empty(),
            "lifecycle-only partial rollout must yield no assistant text; got {events:?}",
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                TranscriptEventKind::System { subtype: Some(s), .. } if s == "task_started"
            )),
            "task_started must surface as a system event; got {events:?}",
        );
    }

    #[test]
    fn codex_rollout_marker_survives_a_driver_aware_parse() {
        let marker = "[blocked] reason=\"cannot write the jj lock file\"";
        let jsonl = codex_rollout_with(marker);
        let driver = DriverRegistry::default().require("codex").unwrap();
        let texts = assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), &jsonl));
        assert!(
            texts.iter().any(|text| text.contains(marker)),
            "the [blocked] marker must survive a driver-aware parse; got {texts:?}",
        );
    }

    #[test]
    fn codex_driver_normalization_matches_canonical_conversation_turns() {
        // A complete Codex turn carries user and assistant prose in multiple
        // rollout representations. The driver path feeds the app and marker
        // scans, so its conversation records must agree with the schema-aware
        // parser rather than re-emitting the agent/task-complete echoes.
        let jsonl = concat!(
            r#"{"timestamp":"2026-08-04T02:15:10.606Z","type":"session_meta","payload":{"id":"s1"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:10.606Z","type":"event_msg","payload":{"type":"user_message","message":"probe"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:10.606Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"injected context and probe"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:12.000Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call-1","name":"exec","input":"{\"cmd\":\"echo tool\"}"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:13.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call-1","output":[{"type":"input_text","text":"tool\n"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:19.965Z","type":"event_msg","payload":{"type":"agent_message","message":"answer"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:19.965Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-08-04T02:15:20.012Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","last_agent_message":"answer"}}"#,
            "\n",
        );
        let driver = DriverRegistry::default().require("codex").unwrap();
        let normalized = parse_transcript_with_driver(Some(driver.as_ref()), jsonl);
        let canonical = crate::transcript_markdown::parse_transcript_checked(jsonl).unwrap();
        // Reasoning records are intentionally excluded: the schema-aware
        // parser retains them as Thinking, while the driver path drops them
        // because they are not worker conversation or marker-scannable prose.
        let conversation_turn_kinds = |events: &[TranscriptEvent]| {
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event.kind,
                        TranscriptEventKind::UserText(_)
                            | TranscriptEventKind::AssistantText(_)
                            | TranscriptEventKind::ToolUse { .. }
                            | TranscriptEventKind::ToolResult { .. }
                    )
                })
                .map(|event| format!("{:?}", event.kind))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            conversation_turn_kinds(&normalized),
            conversation_turn_kinds(&canonical)
        );
        assert_eq!(assistant_texts(&normalized), vec!["answer"]);
        assert!(normalized.iter().any(|event| matches!(
            &event.kind,
            TranscriptEventKind::ToolResult { output, is_error: false } if output == "tool\n"
        )));
        assert!(normalized.iter().any(|event| {
            matches!(&event.kind, TranscriptEventKind::UserText(text) if text == "probe")
                && event.timestamp.as_deref() == Some("2026-08-04T02:15:10.606Z")
        }));
        assert!(normalized.iter().any(|event| {
            matches!(&event.kind, TranscriptEventKind::AssistantText(text) if text == "answer")
                && event.timestamp.as_deref() == Some("2026-08-04T02:15:19.965Z")
        }));
    }

    #[test]
    fn execution_driver_resolves_from_the_task_row() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);

        let driver = driver_for_execution(&db, &execution.id).expect("codex driver must resolve");
        assert_eq!(driver.descriptor().name, "codex");

        let marker = "[blocked] reason=\"needs a decision\"";
        let events = parse_execution_transcript(&db, &execution.id, &codex_rollout_with(marker));
        assert!(
            assistant_texts(&events).iter().any(|text| text.contains(marker)),
            "parse_execution_transcript must normalize through the execution's own driver",
        );
    }

    /// A launch-config stamp is authoritative for re-adoption even when the
    /// worker id would otherwise force the review-pool driver.
    #[test]
    fn spawned_driver_keeps_the_launch_stamp_over_a_review_pool_worker_id() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "codex", "gpt-5.5-codex", None)
            .unwrap();

        let live = driver_for_execution(&db, &execution.id).expect("live resolution");
        assert_eq!(live.descriptor().name, "claude");
        let spawned = driver_for_spawned_execution(&db, &execution.id).expect("spawned driver");
        assert_eq!(
            spawned.descriptor().name,
            "codex",
            "re-adoption must keep the driver recorded at spawn",
        );
    }

    /// A launch stamp that no longer resolves in the registry must not
    /// fall through to live worker-id / pool-policy re-derivation — that
    /// is indistinguishable from the unset-column case and would relabel
    /// a Codex spawn as Claude.
    #[test]
    fn spawned_driver_does_not_rederive_when_the_launch_slug_is_unregistered() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "not-a-registered-driver", "gpt-5.5-codex", None)
            .unwrap();

        let live = driver_for_execution(&db, &execution.id).expect("live resolution");
        assert_eq!(live.descriptor().name, "claude");
        assert!(
            driver_for_spawned_execution(&db, &execution.id).is_none(),
            "an unresolvable launch stamp must not fall back to the live Claude driver",
        );
    }

    /// A review-batch member's persisted driver beats the review pool's
    /// Claude override, so an Antigravity (or Codex) leaf on a `review-N`
    /// slot keeps its real transcript dialect.
    #[test]
    fn review_batch_member_requested_driver_wins_over_review_pool_override() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        db.create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(chore.id.clone())
                .base_sha("base-sha")
                .classification(
                    ReviewClassification::builder()
                        .changed_files(vec!["src/lib.rs".to_owned()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![ReviewLanguageBucket::Rust])
                        .profile(ReviewProfile::Light)
                        .subsystem_buckets(vec!["src".to_owned()])
                        .build(),
                )
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            &[ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("medium")
                .requested_driver("agy")
                .resolved_model("gemini-4-neon")
                .role(ReviewBatchMemberRole::AgyReviewer)
                .status(ReviewBatchMemberStatus::Pending)
                .execution_id(execution.id.clone())
                .build()],
        )
        .unwrap();
        db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();

        assert_eq!(
            resolve_execution_driver_slug(&db, &execution.id).as_deref(),
            Some("agy"),
            "a batch leaf's requested_driver must beat the review-pool Claude override",
        );
    }

    /// A review-pool worker id (`review-N`) must override a codex-attributed
    /// row's own driver: the reviewer pane is always a Claude pane regardless
    /// of what the row under review carries. Mirrors
    /// `SpawnResolutionInput::pool_policy_driver`'s precedence and pins
    /// the same shape `completion/tests/t04.rs::
    /// pr_review_pass_recovers_claude_shaped_fallback_for_codex_attributed_chore`
    /// exercises end-to-end, but in the module that actually owns the
    /// precedence decision.
    #[test]
    fn pool_override_wins_over_a_codex_attributed_row_for_a_review_pool_worker() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();

        let driver = driver_for_execution(&db, &execution.id).expect("claude driver must resolve");
        assert_eq!(
            driver.descriptor().name,
            "claude",
            "a review-pool worker id must override the row's own codex driver",
        );
    }

    /// The main-pool counterpart of the above: a `worker-N` agent id is not a
    /// pool-dispatch override, so the row's own codex driver must still win.
    #[test]
    fn main_pool_worker_falls_through_to_the_row_driver() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();

        let driver = driver_for_execution(&db, &execution.id).expect("codex driver must resolve");
        assert_eq!(
            driver.descriptor().name,
            "codex",
            "a main-pool worker id must not override the row's own driver",
        );
    }

    #[test]
    fn unstamped_unknown_execution_uses_the_legacy_default_for_adoption() {
        let (_dir, db) = open_db();
        assert_eq!(
            driver_for_spawned_execution(&db, "exec_missing")
                .unwrap()
                .descriptor()
                .name,
            crate::effort::ENGINE_DEFAULT_DRIVER,
        );
    }

    /// Crash-before-launch-stamp: a review-batch member's persisted
    /// `requested_driver` beats the `review-N` pool's Claude default across
    /// both live resolution and `TailRunTranscript`.
    #[test]
    fn unstamped_review_batch_identity_keeps_the_requested_driver() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "review chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        let classification = boss_protocol::ReviewClassification::builder()
            .changed_files(vec!["src/lib.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
            .profile(boss_protocol::ReviewProfile::Light)
            .subsystem_buckets(vec!["src".to_owned()])
            .build();
        db.create_review_batch(
            crate::work::ReviewBatchCreateInput::builder()
                .cycle_root_id(&chore.id)
                .base_sha("base")
                .classification(classification)
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head")
                .build(),
            &[crate::work::ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("medium")
                .requested_driver("codex")
                .resolved_model("gpt-5.5-codex")
                .role(boss_protocol::ReviewBatchMemberRole::CodexReviewer)
                .status(boss_protocol::ReviewBatchMemberStatus::Pending)
                .execution_id(execution.id.clone())
                .build()],
        )
        .unwrap();
        db.refresh_execution_driver_decision(&execution.id).unwrap();
        let (_, run) = db
            .start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        assert_eq!(
            db.get_execution(&execution.id).unwrap().driver.as_deref(),
            Some("codex"),
            "revalidation after the batch bind stamps the member's requested driver"
        );
        assert_eq!(
            db.launched_driver_slug(&execution.id).unwrap(),
            None,
            "batch bind is not a launch: spawn identity stays unset until model is written"
        );

        let live = driver_for_execution(&db, &execution.id).expect("live resolution");
        assert_eq!(live.descriptor().name, "codex");
        assert_eq!(
            driver_for_spawned_execution(&db, &execution.id)
                .expect("unstamped batch identity")
                .descriptor()
                .name,
            "codex",
        );
        assert_eq!(
            driver_slug_for_transcript_run(&db, &execution.id).as_deref(),
            Some("codex"),
        );
        assert_eq!(driver_slug_for_transcript_run(&db, &run.id).as_deref(), Some("codex"));
    }

    #[test]
    fn transcript_run_slug_refuses_an_unregistered_launch_stamp() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "codex chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        let (_, run) = db
            .start_execution_run(&execution.id, "review-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "not-a-registered-driver", "gpt-5.5-codex", None)
            .unwrap();

        assert_eq!(
            driver_for_execution(&db, &execution.id)
                .expect("live resolution")
                .descriptor()
                .name,
            "claude",
        );
        assert!(driver_for_spawned_execution(&db, &execution.id).is_none());
        assert_eq!(driver_slug_for_transcript_run(&db, &execution.id), None);
        assert_eq!(driver_slug_for_transcript_run(&db, &run.id), None);
    }

    #[test]
    fn spawned_driver_resolves_a_registered_kiro_launch_stamp() {
        assert!(DriverRegistry::shared().require("kiro").is_ok());
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "kiro chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "kiro", "claude-sonnet-5.5", None)
            .unwrap();

        let spawned = driver_for_spawned_execution(&db, &execution.id).expect("registered Kiro launch stamp");
        assert_eq!(spawned.descriptor().name, "kiro");
        assert_eq!(
            driver_slug_for_transcript_run(&db, &execution.id).as_deref(),
            Some("kiro"),
        );
    }

    #[test]
    fn retained_parse_uses_kiro_stamp_instead_of_live_codex_policy() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "retained transcript");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.record_execution_launch_config(&execution.id, "kiro", "claude-sonnet-5.5", None)
            .unwrap();
        let live = driver_for_execution(&db, &execution.id).unwrap();
        assert_eq!(live.descriptor().name, "codex");
        assert!(DriverRegistry::shared().require("kiro").is_ok());

        // Kiro's native normalizer must leave these Codex records opaque;
        // parsing with the live driver would incorrectly recover this text.
        let content = codex_rollout_with("live policy must not normalize this");
        assert!(!assistant_texts(&parse_transcript_with_driver(Some(live.as_ref()), &content)).is_empty());
        assert!(assistant_texts(&parse_execution_transcript(&db, &execution.id, &content)).is_empty());
        let canonical = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"retained text"}]}}"#;
        assert_eq!(
            assistant_texts(&parse_execution_transcript(&db, &execution.id, canonical)),
            vec!["retained text".to_owned()],
        );
    }

    #[test]
    fn unknown_execution_falls_back_to_an_unnormalized_parse() {
        let (_dir, db) = open_db();
        assert!(driver_for_execution(&db, "exec_missing").is_none());
        let jsonl = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"still readable"}]}}"#,
            "\n",
        );
        assert_eq!(
            assistant_texts(&parse_execution_transcript(&db, "exec_missing", jsonl)),
            vec!["still readable".to_owned()],
        );
    }

    #[test]
    fn registered_kiro_normalizes_through_the_transcript_lookup() {
        assert!(DriverRegistry::shared().require("kiro").is_ok());
        let driver = DriverRegistry::shared()
            .require_for_transcript("kiro")
            .expect("registered kiro must resolve for retained transcript parsing");
        let jsonl = concat!(
            r#"{"id":"u","timestamp":"2026-12-03T17:31:13.158Z","payload":{"type":"user","content":[{"type":"text","text":"do the work"}]}}"#,
            "\n",
            r#"{"id":"a","timestamp":"2026-12-03T17:31:21.609Z","payload":{"type":"assistant","content":[{"type":"text","text":"[blocked] reason=\"needs a coordinator decision\""}]}}"#,
            "\n",
        );
        let texts = assistant_texts(&parse_transcript_with_driver(Some(driver.as_ref()), jsonl));
        assert!(
            texts
                .iter()
                .any(|text| text.contains("[blocked] reason=\"needs a coordinator decision\"")),
            "kiro native dialect must surface through require_for_transcript; got {texts:?}",
        );
    }

    #[test]
    fn launched_kiro_slug_resolves_for_retained_transcript_reads() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "kiro chore");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "kiro", "claude-sonnet-5.5", None)
            .unwrap();

        let spawned = driver_for_spawned_execution(&db, &execution.id).expect("launched kiro");
        assert_eq!(spawned.descriptor().name, "kiro");
        let jsonl = concat!(
            r#"{"id":"a","timestamp":"2026-12-03T17:31:21.609Z","payload":{"type":"assistant","content":[{"type":"text","text":"retained after teardown"}]}}"#,
            "\n",
        );
        assert_eq!(
            assistant_texts(&parse_transcript_with_driver(Some(spawned.as_ref()), jsonl)),
            vec!["retained after teardown".to_owned()],
        );
    }

    #[test]
    fn opencode_streamed_chunks_join_verbatim_in_transcript_while_streaming_and_around_tools() {
        let driver = DriverRegistry::default()
            .require_for_transcript("bedrock")
            .expect("bedrock transcript driver");

        // Exact recorded journal lines from a split summary, tested mid-stream (no turn end yet).
        let two_lines = concat!(
            r#"{"seq":630,"ts_ms":1798266384081,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"` field.\\n- Targeted Baz\"}}}}"} "#,
            "\n",
            r#"{"seq":631,"ts_ms":1798266384092,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"ses_x\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"msg_2b107658b001j0XjwO7QMxll8W\",\"content\":{\"type\":\"text\",\"text\":\"el tests passed; all required Buildkite\"}}}}"} "#,
            "\n",
        );
        let mid_stream = parse_transcript_with_driver(Some(driver.as_ref()), two_lines);
        assert_eq!(
            assistant_texts(&mid_stream),
            vec!["` field.\n- Targeted Bazel tests passed; all required Buildkite".to_owned()],
            "streaming chunks sharing messageId must collapse into one assistant turn while still streaming"
        );

        // Longer multi-chunk message with space-only chunks, blank separator chunks,
        // an intervening tool call sharing the same messageId, and a second message.
        let make_line = |seq: u64, ts_ms: u64, update: serde_json::Value| {
            serde_json::json!({
                "seq": seq,
                "ts_ms": ts_ms,
                "dir": "from_agent",
                "line": serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": "ses_x", "update": update}
                }).to_string()
            })
            .to_string()
        };
        let chunks = [
            "` field.\n- Targeted Baz",
            "el tests passed; all required Buildkite",
            " ",
            "checks are green.\n- No ",
            "findings\n  indented detail",
        ];
        let mut lines = Vec::new();
        // Blank "\n\n" message before real work must show nothing.
        lines.push(make_line(
            620,
            1798266383000,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg_blank",
                "content": {"type": "text", "text": "\n\n"}
            }),
        ));
        for (idx, chunk) in chunks.iter().enumerate() {
            lines.push(make_line(
                630 + idx as u64,
                1798266384081 + idx as u64 * 10,
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                    "content": {"type": "text", "text": chunk}
                }),
            ));
        }
        lines.push(make_line(
            640,
            1798266384200,
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_1",
                "title": "bash",
                "status": "in_progress",
                "rawInput": {"command": "jj status"}
            }),
        ));
        lines.push(make_line(
            641,
            1798266384250,
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_1",
                "status": "completed",
                "rawOutput": {"output": "The working copy has no changes.", "metadata": {"exit": 0}}
            }),
        ));
        lines.push(make_line(
            642,
            1798266384300,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                "content": {"type": "text", "text": "Workspace is ", }
            }),
        ));
        lines.push(make_line(
            643,
            1798266384310,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg_2b107658b001j0XjwO7QMxll8W",
                "content": {"type": "text", "text": "clean."}
            }),
        ));

        let joined_jsonl = lines.join("\n");
        let events = parse_transcript_with_driver(Some(driver.as_ref()), &joined_jsonl);
        assert_eq!(
            events.len(),
            4,
            "expected message, tool_use, tool_result, message: {events:?}"
        );
        assert_eq!(
            assistant_texts(&events),
            vec![
                "` field.\n- Targeted Bazel tests passed; all required Buildkite checks are green.\n- No findings\n  indented detail".to_owned(),
                "Workspace is clean.".to_owned(),
            ]
        );
        let rendered_text = crate::transcript_markdown::render_text(&events, &Default::default());
        assert_eq!(rendered_text.matches("=== Assistant").count(), 2, "{rendered_text}");
        assert!(
            rendered_text.contains("Targeted Bazel tests passed; all required Buildkite checks are green."),
            "{rendered_text}"
        );
    }
}
