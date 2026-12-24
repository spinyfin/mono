use std::collections::HashMap;

use serde::{Deserialize, Serialize};

mod type_imports;
use type_imports::*;

mod topics;
pub use topics::*;
mod serde_defaults;

mod envelope;
pub use envelope::{FrontendEventEnvelope, FrontendRequestEnvelope, TaskListQuery, UnpopulatePreservedTask};

mod requests;
pub use requests::FrontendRequest;

mod coordinator_chat;
pub use coordinator_chat::{
    CoordinatorChatAttachmentRejection, CoordinatorChatAttachmentRejectionReason, CoordinatorChatFetchOutcome,
    CoordinatorChatHistoryPage, CoordinatorChatMessageQueue, CoordinatorChatOperation, CoordinatorChatOutcome,
    CoordinatorChatReturnedDraft, CoordinatorChatSendAttachment, CoordinatorChatTopicUpdate,
    CoordinatorChatWithdrawalStatus,
};
#[cfg(test)]
mod coordinator_chat_tests;

mod coordinator_recreate;
pub use coordinator_recreate::CoordinatorRecreateReason;

mod events;
pub use events::{FrontendEvent, FrontendEventWorkerVisitor};

mod invalidation;
pub use invalidation::{InvalidationClass, MAX_RUNTIME_PATCH_ITEMS, WorkRuntimePatchItem};

// Snapshot / pool-summary DTOs: split out to keep this file under the size limit.
mod snapshot_wire;
pub use snapshot_wire::{
    CoordinatorConfigStatus, CoordinatorsConfigSnapshot, FeatureFlagSnapshot, IntSettingSnapshot,
    OffsiteBackupSettings, OperatorDecisionNotification, ResearchWorkspaceOperation, ResearchWorkspaceOutcome,
    SettingSnapshot, StringSettingSnapshot, TrunkQueueCheckDto, WorkerPoolClaimEntry, WorkerPoolEntry,
    WorkspacePoolEntry,
};

mod topic_event_payload;
pub use topic_event_payload::{PaneCaptureState, TopicEventPayload};

#[cfg(test)]
mod tests;
