//! Coordinator chat clear points, guidance cache, handoff storage, history, threads, tmux driver, and usage.

pub(crate) mod coordinator_chat_clear;
pub(crate) mod coordinator_guidance_cache;
pub(crate) mod coordinator_handoff_store;
pub(crate) mod coordinator_history;
pub(crate) mod coordinator_history_import_markers;
pub(crate) mod coordinator_history_retention;
pub(crate) mod coordinator_threads;
pub(crate) mod coordinator_tmux;
pub mod coordinator_usage;
pub(crate) mod shared_facts;
pub(crate) mod working_notes;

pub use coordinator_guidance_cache::{
    COORDINATOR_GUIDANCE_CACHE_NAMESPACE, CachedGuidance, REPO_BOSS_GUIDANCE_CACHE_NAMESPACE,
};
pub use coordinator_handoff_store::{
    HANDOFF_METADATA_KEY, HandoffWriteOutcome, LAST_V2_MIRROR_WRITE_ID_KEY, MAIN_WORKING_NOTES_KEY, SuccessorHandoff,
    V1_ARCHIVE_METADATA_KEY, V1_CARRYOVER_METADATA_KEY, V1_CARRYOVER_STATE_KEY, instance_handoff_metadata_key,
    private_reset_notes_metadata_key,
};
pub use coordinator_history::{
    COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, COORDINATOR_HISTORY_SOURCE_CLAUDE_TRANSCRIPT,
    COORDINATOR_HISTORY_SOURCE_CODEX_TRANSCRIPT, CoordinatorHistoryCursor, CoordinatorHistoryItemInput,
    CoordinatorHistoryPersistStats, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput,
    DEFAULT_COORDINATOR_HISTORY_LIMIT, MAX_COORDINATOR_HISTORY_LIMIT, PRODUCT_SOURCE_EXPLICIT,
    PRODUCT_SOURCE_SELECTED_PRODUCT, PRODUCT_SOURCE_UNSCOPED, PRODUCT_SOURCE_WORK_ITEM,
};
pub use coordinator_history_retention::CoordinatorHistoryPurge;
pub use coordinator_threads::reconciliation::{
    CoordinatorThreadAgentEvidence, CoordinatorThreadNotice, CoordinatorThreadRpc,
};
pub use coordinator_threads::requests::{coordinator_owner_discussing, coordinator_reply_asks};
pub use coordinator_threads::{
    CoordinatorThreadEvidence, CoordinatorThreadFinish, CoordinatorThreadLifecycleFacts, CoordinatorThreadMerge,
    CoordinatorThreadTurn, CoordinatorTurnExcerpt,
};
pub use coordinator_tmux::{
    CoordinatorDriver, CoordinatorSpawnTarget, CoordinatorTmuxRecord, DeliveredHandoff, MAIN_COORDINATOR_INSTANCE_ID,
};
pub use coordinator_usage::{
    COORDINATOR_EXECUTION_ID_PREFIX, COORDINATOR_UNREADABLE_SPAWN_PREFIX, CoordinatorSessionSnapshot,
    CoordinatorUsageSlice, coordinator_slice_id,
};
pub use shared_facts::{
    AddSharedFactInput, BG_COORDINATOR_CONSUMER_ID, RemoveSharedFactInput, RetireLegacyOutcome,
    SHARED_FACTS_NEXT_SEQ_KEY, SharedFactRemoveOutcome, SharedFactWriteOutcome, StructuredHandoffCursorAdvance,
    UpdateSharedFactInput, V1ReconcileOutcome,
};
pub use working_notes::{
    DEVICE_WORKING_NOTES_RETENTION_SECS, MAX_WORKING_NOTES_BYTES, OrphanedWorkingNotes, RevokedNotesOutcome,
    validate_working_notes_body,
};
