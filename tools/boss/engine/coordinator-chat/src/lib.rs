//! Conversation reducer, turn queue, intent log, replay snapshot, credential
//! redaction, and the live service for the native coordinator chat backend.
//!
//! This crate reduces the frozen wire journal (`boss_agent_host::journal::WireRecord`)
//! joined with the engine's append-only intent log ([`intent::IntentLog`]) into
//! Boss's own chat vocabulary (`boss_protocol::types::CoordinatorChat*`):
//! connection state, ordered chat items, an in-progress streaming snapshot,
//! incremental offset-carrying deltas, and the single-flight [`queue::TurnQueue`].
//! A versioned [`snapshot::ReducerSnapshot`] caches reducer state across engine
//! restarts and falls back transparently to full replay on any cache fault.
//! Every text-bearing field — including streamed text with a held-back tail —
//! is scrubbed of the coordinator generation's write credential before it
//! leaves the reducer.
//!
//! [`service::ChatService`] runs all of that live against an agent host's
//! socket: it verifies the host, drives the queue, writes the intent log
//! before acknowledging a send, publishes items and streaming deltas, serves
//! fetches, and reconnects with replay. [`retention`] creates and prunes the
//! per-generation directories the files live in.

mod accepted_sends;
pub mod conversation;
pub mod history_import;
mod history_inventory;
mod images;
pub use images::{
    ImageSource, MAX_ATTACHMENTS, MAX_BYTES, MAX_TOTAL_BYTES, StoreUploadError, is_safe_image_id, opaque_image_id,
    read_stored, store_sources, store_upload_for_device, upload_image_id, uploaded_image_belongs_to_device,
};
pub mod intent;
pub mod queue;
pub mod redact;
pub mod reducer;
pub mod retention;
pub mod service;
pub mod snapshot;
pub mod turns;

#[cfg(test)]
mod intent_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod redact_tests;
#[cfg(test)]
mod reducer_bound_text_tests;
#[cfg(test)]
mod reducer_operator_seq_tests;
#[cfg(test)]
mod reducer_tests;
#[cfg(test)]
mod retention_tests;
#[cfg(test)]
mod turns_tests;

pub use boss_agent_host::journal::{Direction, WireRecord, read_records};
pub use conversation::{
    AUTHORIZATION_MARKER_PREFIX, CONVERSATION_REDACTION_RULES_VERSION, ConversationError, ConversationQuery,
    ConversationRedactor, DEFAULT_CONVERSATION_LIMIT, DEFAULT_CONVERSATION_MAX_BYTES, DEFAULT_CONVERSATION_WINDOW_SECS,
    DefaultConversationRedactor, GenerationItems, MAX_CONVERSATION_LIMIT, MAX_CONVERSATION_MAX_BYTES,
    MAX_SINGLE_ENTRY_BYTES, RESET_REQUEST_MARKER_PREFIX, RedactionError, build_conversation_page,
    load_archived_generations_since,
};
pub use history_import::{
    ExtractedTurnReferences, HistoryImportError, ImportedHistoryItem, ImportedHistorySession, ImportedHistoryTurn,
    MAX_TURN_EXCERPT_CHARS, SOURCE_KIND_CHAT_GENERATION, SOURCE_KIND_CLAUDE_TRANSCRIPT, SOURCE_KIND_CODEX_TRANSCRIPT,
    build_archived_turns_from_items, claude_projects_dir, deterministic_session_id, encode_claude_project_dir_name,
    extract_text_references, extract_turn_references, import_chat_generation, import_claude_transcript,
    import_codex_transcript, parse_iso8601_to_epoch_ms, redact_item_for_history,
};
pub use history_inventory::{
    GenerationSource, HISTORY_IMPORT_VERSION, HistoryInventory, SourceMarker, TranscriptSource,
};
pub use intent::{
    IntentLog, IntentRecord, IntentRecordKind, REPLAY_READ_BUFFER_BYTES, WithdrawReason, read_intent_file,
    read_intent_file_if_exists, read_intent_records,
};
pub use queue::{InFlightPrompt, PromptContent, PromptImageRef, PromptOrigin, QueuedPrompt, StopOutcome, TurnQueue};
pub use redact::{CredentialRedactor, REDACTED_PLACEHOLDER, StreamingRedactor};
pub use reducer::{
    ConversationReducer, DEFAULT_TOOL_TEXT_LIMIT, ReduceDelta, is_login_required_error, replay_reader, replay_records,
    replay_with_intent_log,
};
pub use retention::{
    DEFAULT_MAX_AGE, DEFAULT_MAX_TOTAL_BYTES, Generation, GenerationStore, PruneReason, PruneReport, PrunedGeneration,
    RetentionPolicy,
};
pub use service::{
    AgentLifecycleEntry, CancelOutcome, ChatActivitySnapshot, ChatBackend, ChatError, ChatPush, ChatService,
    ChatWatcher, CodexLaunchModeGate, ConnectionStatus, DELTA_PUBLISH_INTERVAL, EnginePromptDelivery,
    EnginePromptTurnEnd, EnginePromptWaitReason, EngineWithdrawal, HandoffDeltaSource, HostEndpoint,
    IDLE_REAP_SUBAGENT_WAIT_MS, PendingHandoffDelta, PendingStructuredDelta, ServiceConfig, ServiceTuning,
    StalePromptFilter, TakeoverDrainHook, WriteHook,
};
pub use snapshot::{
    DEFAULT_SNAPSHOT_INTERVAL_RECORDS, RecoveryResult, ReducerSnapshot, SNAPSHOT_SCHEMA_VERSION, SnapshotCursor,
    SnapshotLoad, SnapshotLoadStatus, SnapshotProjection, UnsentDispatchPolicy, load_snapshot, load_snapshot_bytes,
    read_wire_file_if_exists, recover_from_files, recover_from_slices, recover_from_snapshot_and_tail, save_snapshot,
};
pub use turns::{
    ActiveThreadFilter, AttributionSnapshot, BackgroundLaunch, RootExecution, SIBLING_HANDOFF_DELTA_FOOTER,
    SIBLING_HANDOFF_DELTA_PREFIX, STRUCTURED_DELTA_BEGIN_MARKER, STRUCTURED_DELTA_END_MARKER,
    STRUCTURED_HANDOFF_DELTA_PREFIX, SubagentSnapshot, ThreadBindings, ThreadFilterGate, TurnKind, TurnSpan,
    strip_wire_header,
};
