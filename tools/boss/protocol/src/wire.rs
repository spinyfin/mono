use std::collections::HashMap;

use serde::{Deserialize, Serialize};

mod type_imports;
use type_imports::*;

mod topics;
pub use topics::*;

mod envelope;
pub use envelope::{FrontendEventEnvelope, FrontendRequestEnvelope, TaskListQuery, UnpopulatePreservedTask};

mod serde_defaults;

mod frontend_request;
pub use frontend_request::FrontendRequest;

mod coordinator_chat;
pub use coordinator_chat::{
    CoordinatorChatAttachmentRejection, CoordinatorChatAttachmentRejectionReason, CoordinatorChatFetchOutcome,
    CoordinatorChatOperation, CoordinatorChatOutcome, CoordinatorChatReturnedDraft, CoordinatorChatSendAttachment,
    CoordinatorChatTopicUpdate,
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
    FeatureFlagSnapshot, OffsiteBackupSettings, OperatorDecisionNotification, SettingSnapshot, TrunkQueueCheckDto,
    WorkerPoolClaimEntry, WorkerPoolEntry, WorkspacePoolEntry,
};

mod topic_event_payload;
pub use topic_event_payload::{PaneCaptureState, TopicEventPayload};

#[cfg(test)]
mod coordinator_reset_tests;
#[cfg(test)]
mod editorial_controls_tests;
#[cfg(test)]
mod feature_flags_wire_tests;
#[cfg(test)]
mod frontend_event_wire_tests;
#[cfg(test)]
mod sorted_request_variants_test;
#[cfg(test)]
mod topic_and_envelope_tests;
