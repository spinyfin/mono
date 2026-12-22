//! Wire-contract tests for [`FrontendEvent`] — the JSON contract between
//! the engine and its frontends (macOS app, CLI, `bossctl`).
//!
//! `FrontendEvent` is `#[serde(tag = "type", rename_all = "snake_case")]`,
//! so every variant serializes to an object carrying a `"type"`
//! discriminator plus its named fields. The frontends hand-decode that
//! shape, so a renamed variant or a renamed field is a silent
//! wire-break with no compile-time signal on the Rust side. These tests
//! pin the observable contract — the exact snake_case tag and the
//! serde round-trip — for **every** `FrontendEvent` variant, plus the
//! documented field names for a handful of representative shapes, rather
//! than the enum's internals.
//!
//! Kept table-driven (`tag_cases`) so pinning a newly-added variant's
//! tag + round-trip is a one-line addition. A compile error here when a
//! variant is added (via the exhaustiveness check in
//! `every_variant_is_pinned`) is the signal to add that line.

#[path = "frontend_event_capture_cases.rs"]
mod capture_cases;
#[path = "frontend_event_wire_fixtures.rs"]
mod fixtures;

use super::*;
use fixtures::*;
// Enum discriminants and inputs used only by these tests are not part of
// the `wire` module's import set — bring them in explicitly from the crate root.
use crate::{
    BoardRefusalAction, BoardRefusalCode, COORDINATOR_GUIDANCE_PATH, CoordinatorGuidanceState,
    CoordinatorHandoffAuthorizationDelivery, DesignDocEntry, DesignDocTree, DispatchAdmissionBlocker,
    DispatchPauseSnapshot, LaunchPromptState, ListHostedPanesInput, ProjectDesignDocState, ProposalFieldError,
    WorkItemRevealChoice, WorkerTierDenialReason,
};

/// One representative event paired with the exact `"type"` tag it must
/// serialize under. The label is only for failure messages.
struct TagCase {
    label: &'static str,
    event: FrontendEvent,
    expected_tag: &'static str,
}

/// Every `FrontendEvent` variant paired with the exact `"type"` tag it
/// must serialize under. Ordered to match the declaration order in
/// [`events.rs`](super::events) so a reviewer can diff the two side by
/// side. The compile-time exhaustiveness guard `every_variant_is_pinned`
/// forces a new variant to be represented here.
fn tag_cases() -> Vec<TagCase> {
    [
        tag_cases_1(),
        tag_cases_2(),
        tag_cases_3(),
        tag_cases_4(),
        tag_cases_5(),
        tag_cases_6(),
        tag_cases_7(),
        tag_cases_8(),
        capture_cases::tag_cases(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// The table is split because an unoptimized build gives each case its own
// stack slots: one `vec!` of every case overflows the 2 MiB test thread.
fn tag_cases_1() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "CandidatesList",
            event: FrontendEvent::CandidatesList {
                product_id: "prod_1".into(),
                candidates: vec![candidate_details()],
            },
            expected_tag: "candidates_list",
        },
        TagCase {
            label: "CandidateUpdated",
            event: FrontendEvent::CandidateUpdated {
                candidate: candidate_details(),
            },
            expected_tag: "candidate_updated",
        },
        TagCase {
            label: "GatekeeperEvent",
            event: FrontendEvent::GatekeeperEvent {
                detail: crate::GatekeeperEventDetail {
                    event: crate::GatekeeperEvent::builder()
                        .id("gk_1")
                        .work_item_id("task_1")
                        .product_id("prod_1")
                        .execution_id("exec_1")
                        .created_at("1")
                        .original_payload_json("{}")
                        .state(crate::GatekeeperEventState::Evaluating)
                        .task_description_sha256("hash")
                        .task_snapshot_updated_at("1")
                        .trigger_kind(crate::GatekeeperTriggerKind::DeclaredBlocked)
                        .build(),
                    actions: vec![],
                },
            },
            expected_tag: "gatekeeper_event",
        },
        TagCase {
            label: "GatekeeperDigest",
            event: FrontendEvent::GatekeeperDigest {
                digest: crate::GatekeeperDigest {
                    events: vec![],
                    evaluation_requeues: 0,
                    notes: String::new(),
                    owner_pending_count: 0,
                },
            },
            expected_tag: "gatekeeper_digest",
        },
        TagCase {
            label: "GatekeeperNotesWritten",
            event: FrontendEvent::GatekeeperNotesWritten,
            expected_tag: "gatekeeper_notes_written",
        },
        TagCase {
            label: "GatekeeperPrFilePage",
            event: FrontendEvent::GatekeeperPrFilePage {
                page: crate::GatekeeperPrFilePage::builder()
                    .pr_url("https://github.com/o/r/pull/1")
                    .content("# Design\n")
                    .head_sha("abc123")
                    .page(1)
                    .total_bytes(9)
                    .total_pages(1)
                    .path("docs/design.md")
                    .build(),
            },
            expected_tag: "gatekeeper_pr_file_page",
        },
        TagCase {
            label: "GatekeeperRejected",
            event: FrontendEvent::GatekeeperRejected {
                event_id: None,
                reason: crate::GatekeeperRefusal::Scope,
                message: "out of scope".into(),
            },
            expected_tag: "gatekeeper_rejected",
        },
        TagCase {
            label: "GatekeeperSupersededByOperator",
            event: FrontendEvent::GatekeeperSupersededByOperator {
                event_id: "gk_1".into(),
            },
            expected_tag: "gatekeeper_superseded_by_operator",
        },
        TagCase {
            label: "CiJobLog",
            event: FrontendEvent::CiJobLog {
                log: crate::CiJobLogExcerpt::builder()
                    .pr_url("https://github.com/spinyfin/mono/pull/42")
                    .job_name("buildkite/mono/bazel-build-test")
                    .provider("buildkite")
                    .conclusion("FAILURE")
                    .url("https://buildkite.com/spinyfin/mono/builds/10#job-1")
                    .classification(
                        crate::CiJobFailureClassification::builder()
                            .verdict("infra")
                            .source("live")
                            .matched_signature("disk_full")
                            .signal_label("disk full")
                            .evidence("No space left on device")
                            .build(),
                    )
                    .build(),
            },
            expected_tag: "ci_job_log",
        },
        TagCase {
            label: "CiJobRetried",
            event: FrontendEvent::CiJobRetried {
                receipt: crate::CiJobRetryReceipt::builder()
                    .pr_url("https://github.com/spinyfin/mono/pull/42")
                    .job_name("buildkite/mono/bazel-build-test")
                    .job_id("job-1")
                    .provider_output("https://buildkite.com/spinyfin/mono/builds/10#job-2")
                    .classification_verdict("infra")
                    .evidence("No space left on device")
                    .reason("disk full on CI host")
                    .build(),
            },
            expected_tag: "ci_job_retried",
        },
        TagCase {
            label: "OperatorDecisionSnapshot",
            event: FrontendEvent::OperatorDecisionSnapshot { questions: vec![] },
            expected_tag: "operator_decision_snapshot",
        },
        TagCase {
            label: "OperatorQuestionsList",
            event: FrontendEvent::OperatorQuestionsList { questions: vec![] },
            expected_tag: "operator_questions_list",
        },
        TagCase {
            label: "TaskFieldAuditList",
            event: FrontendEvent::TaskFieldAuditList {
                work_item_id: "task_1".into(),
                rows: vec![],
            },
            expected_tag: "task_field_audit_list",
        },
        TagCase {
            label: "OperatorQuestionError",
            event: FrontendEvent::OperatorQuestionError {
                error: crate::OperatorQuestionError::NotFound,
            },
            expected_tag: "operator_question_error",
        },
        TagCase {
            label: "CriticalPriorityRequests",
            event: FrontendEvent::CriticalPriorityRequests { requests: vec![] },
            expected_tag: "critical_priority_requests",
        },
        TagCase {
            label: "CriticalPriorityRequested",
            event: FrontendEvent::CriticalPriorityRequested { id: "request".into() },
            expected_tag: "critical_priority_requested",
        },
        TagCase {
            label: "CriticalPriorityResolved",
            event: FrontendEvent::CriticalPriorityResolved { id: "request".into() },
            expected_tag: "critical_priority_resolved",
        },
        // --- Connection lifecycle ---
        TagCase {
            label: "Hello",
            event: FrontendEvent::Hello {
                session_id: "sess_1".into(),
            },
            expected_tag: "hello",
        },
        TagCase {
            label: "Subscribed",
            event: FrontendEvent::Subscribed {
                topics: vec!["work.products".into()],
                current_revision: 7,
            },
            expected_tag: "subscribed",
        },
        TagCase {
            label: "Unsubscribed",
            event: FrontendEvent::Unsubscribed {
                topics: vec!["work.products".into()],
            },
            expected_tag: "unsubscribed",
        },
        TagCase {
            label: "TopicEvent",
            event: FrontendEvent::TopicEvent {
                topic: "work.product.prod_1".into(),
                revision: 3,
                origin_session_id: "sess_2".into(),
                origin_request_id: Some("req_9".into()),
                event: TopicEventPayload::WorkInvalidated {
                    reason: "created".into(),
                    product_id: Some("prod_1".into()),
                    item_ids: vec!["task_1".into()],
                    class: InvalidationClass::Structural,
                },
            },
            expected_tag: "topic_event",
        },
        // --- Work-item / product / project lists and CRUD ---
        TagCase {
            label: "ProductsList",
            event: FrontendEvent::ProductsList { products: vec![] },
            expected_tag: "products_list",
        },
        TagCase {
            label: "ProjectsList",
            event: FrontendEvent::ProjectsList {
                product_id: "prod_1".into(),
                projects: vec![],
            },
            expected_tag: "projects_list",
        },
        TagCase {
            label: "TasksList",
            event: FrontendEvent::TasksList {
                product_id: "prod_1".into(),
                project_id: Some("proj_1".into()),
                tasks: vec![],
            },
            expected_tag: "tasks_list",
        },
        TagCase {
            label: "ChoresList",
            event: FrontendEvent::ChoresList {
                product_id: "prod_1".into(),
                chores: vec![],
            },
            expected_tag: "chores_list",
        },
        TagCase {
            label: "RevisionsList",
            event: FrontendEvent::RevisionsList {
                product_id: "prod_1".into(),
                revisions: vec![],
            },
            expected_tag: "revisions_list",
        },
        TagCase {
            label: "WorkRuntimePatch",
            event: FrontendEvent::WorkRuntimePatch {
                product_id: "prod_1".into(),
                items: vec![],
                absent: vec![],
            },
            expected_tag: "work_runtime_patch",
        },
        TagCase {
            label: "BoardPopulationProgress",
            event: FrontendEvent::BoardPopulationProgress {
                product_id: "prod_1".into(),
                phase: crate::BoardPopulationPhase::Stage,
                stage: Some("db.tasks".into()),
                elapsed_ms: 1500,
                items: Some(1949),
                bytes: None,
            },
            expected_tag: "board_population_progress",
        },
        TagCase {
            label: "WorkTreeUpdate",
            event: FrontendEvent::WorkTreeUpdate {
                update: crate::work_tree_delta::WorkTreeUpdate {
                    product_id: "prod_1".into(),
                    sequence: 2,
                    base_sequence: Some(1),
                    changes: serde_json::json!({}),
                },
            },
            expected_tag: "work_tree_update",
        },
        TagCase {
            label: "WorkTree",
            event: FrontendEvent::WorkTree {
                product: product(),
                projects: vec![],
                tasks: vec![],
                chores: vec![],
                task_runtimes: vec![],
                dependencies: vec![],
                ideas: vec![],
                attention_items: vec![],
                attention_groups: vec![],
                attention_members: vec![],
                planner_runs: vec![],
                done_sections: vec![],
                dependency_refs: vec![],
                external_dependency_refs: vec![],
            },
            expected_tag: "work_tree",
        },
        TagCase {
            label: "WorkItemResult",
            event: FrontendEvent::WorkItemResult {
                item: WorkItem::Task(task()),
            },
            expected_tag: "work_item_result",
        },
        TagCase {
            label: "WorkItemsByPrResult",
            event: FrontendEvent::WorkItemsByPrResult {
                pr_number: 42,
                matches: vec![],
            },
            expected_tag: "work_items_by_pr_result",
        },
    ]
}

fn tag_cases_2() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "WorkItemCreated",
            event: FrontendEvent::WorkItemCreated {
                item: WorkItem::Task(task()),
            },
            expected_tag: "work_item_created",
        },
        TagCase {
            label: "WorkItemsCreated",
            event: FrontendEvent::WorkItemsCreated { items: vec![] },
            expected_tag: "work_items_created",
        },
        TagCase {
            label: "WorkItemUpdated",
            event: FrontendEvent::WorkItemUpdated {
                item: WorkItem::Task(task()),
            },
            expected_tag: "work_item_updated",
        },
        TagCase {
            label: "ProjectTasksReordered",
            event: FrontendEvent::ProjectTasksReordered {
                project_id: "proj_1".into(),
                task_ids: vec!["task_1".into()],
            },
            expected_tag: "project_tasks_reordered",
        },
        TagCase {
            label: "ExecutionQueryResult",
            event: FrontendEvent::ExecutionQueryResult {
                result: crate::ExecutionQueryResult::default(),
            },
            expected_tag: "execution_query_result",
        },
        // --- Executions & runs ---
        TagCase {
            label: "ExecutionsList",
            event: FrontendEvent::ExecutionsList {
                work_item_id: Some("task_1".into()),
                executions: vec![],
            },
            expected_tag: "executions_list",
        },
        TagCase {
            label: "TaskRuntimeResult",
            event: FrontendEvent::TaskRuntimeResult {
                runtime: task_runtime(),
            },
            expected_tag: "task_runtime_result",
        },
        TagCase {
            label: "ExecutionResult",
            event: FrontendEvent::ExecutionResult {
                execution: work_execution(),
            },
            expected_tag: "execution_result",
        },
        TagCase {
            label: "ExecutionLaunchPrompt",
            event: FrontendEvent::ExecutionLaunchPrompt {
                execution_id: "exec_1".into(),
                state: LaunchPromptState::NotRecorded,
                launch: None,
                prompt: None,
            },
            expected_tag: "execution_launch_prompt",
        },
        TagCase {
            label: "ExecutionCreated",
            event: FrontendEvent::ExecutionCreated {
                execution: work_execution(),
            },
            expected_tag: "execution_created",
        },
        TagCase {
            label: "ExecutionRequested",
            event: FrontendEvent::ExecutionRequested {
                execution: work_execution(),
            },
            expected_tag: "execution_requested",
        },
        TagCase {
            label: "DispatchAdmissionEvaluated",
            event: FrontendEvent::DispatchAdmissionEvaluated {
                admission: DispatchAdmission::builder()
                    .work_item_id("task_1")
                    .would_dispatch(false)
                    .pause(
                        DispatchPauseSnapshot::builder()
                            .active(true)
                            .origin("operator")
                            .reason("investigating worker failures")
                            .paused_since_epoch_s(1_700_000_000)
                            .scope(DispatchPauseScope::NewWork)
                            .overridable(true)
                            .build(),
                    )
                    .blockers(vec![DispatchAdmissionBlocker {
                        code: "interactive_concurrency_cap".into(),
                        message: "interactive concurrency cap reached (12/12 workers live)".into(),
                    }])
                    .build(),
            },
            expected_tag: "dispatch_admission_evaluated",
        },
        TagCase {
            label: "PrReviewTriggered",
            event: FrontendEvent::PrReviewTriggered {
                execution: work_execution(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                batch_id: None,
                batch_generation: None,
                batch_execution_ids: Vec::new(),
                already_active: false,
            },
            expected_tag: "pr_review_triggered",
        },
        TagCase {
            label: "RunsList",
            event: FrontendEvent::RunsList {
                execution_id: "exec_1".into(),
                runs: vec![],
            },
            expected_tag: "runs_list",
        },
        TagCase {
            label: "RunResult",
            event: FrontendEvent::RunResult { run: work_run() },
            expected_tag: "run_result",
        },
        TagCase {
            label: "RunCreated",
            event: FrontendEvent::RunCreated { run: work_run() },
            expected_tag: "run_created",
        },
        // --- Attention items ---
        TagCase {
            label: "AttentionItemsList",
            event: FrontendEvent::AttentionItemsList {
                execution_id: "exec_1".into(),
                items: vec![],
            },
            expected_tag: "attention_items_list",
        },
        TagCase {
            label: "AttentionItemResult",
            event: FrontendEvent::AttentionItemResult { item: attention_item() },
            expected_tag: "attention_item_result",
        },
        TagCase {
            label: "AttentionItemCreated",
            event: FrontendEvent::AttentionItemCreated { item: attention_item() },
            expected_tag: "attention_item_created",
        },
        TagCase {
            label: "AttentionItemsForWorkItemList",
            event: FrontendEvent::AttentionItemsForWorkItemList {
                work_item_id: "task_1".into(),
                items: vec![],
            },
            expected_tag: "attention_items_for_work_item_list",
        },
        TagCase {
            label: "AttentionItemUpdated",
            event: FrontendEvent::AttentionItemUpdated { item: attention_item() },
            expected_tag: "attention_item_updated",
        },
        TagCase {
            label: "AttentionItemConverted",
            event: FrontendEvent::AttentionItemConverted {
                item: attention_item(),
                task: Box::new(task()),
            },
            expected_tag: "attention_item_converted",
        },
        TagCase {
            label: "DeferredScopeAttentionsList",
            event: FrontendEvent::DeferredScopeAttentionsList {
                product_id: "prod_1".into(),
                items: vec![],
            },
            expected_tag: "deferred_scope_attentions_list",
        },
        // --- Attention groups ---
        TagCase {
            label: "AttentionGroupsList",
            event: FrontendEvent::AttentionGroupsList {
                product_id: "prod_1".into(),
                groups: vec![],
                members: vec![],
            },
            expected_tag: "attention_groups_list",
        },
        TagCase {
            label: "AttentionGroupResult",
            event: FrontendEvent::AttentionGroupResult {
                group: attention_group(),
                members: vec![],
            },
            expected_tag: "attention_group_result",
        },
        TagCase {
            label: "AttentionCreated",
            event: FrontendEvent::AttentionCreated {
                attention: attention(),
                group: attention_group(),
            },
            expected_tag: "attention_created",
        },
        TagCase {
            label: "AttentionGroupUpdated",
            event: FrontendEvent::AttentionGroupUpdated {
                group: attention_group(),
                members: vec![],
            },
            expected_tag: "attention_group_updated",
        },
        TagCase {
            label: "AttentionGroupActioned",
            event: FrontendEvent::AttentionGroupActioned {
                group: attention_group(),
                members: vec![],
            },
            expected_tag: "attention_group_actioned",
        },
        TagCase {
            label: "AttentionMergesList",
            event: FrontendEvent::AttentionMergesList {
                attention_id: "att_1".into(),
                merges: vec![],
            },
            expected_tag: "attention_merges_list",
        },
        TagCase {
            label: "AttentionReport",
            event: FrontendEvent::AttentionReport {
                report: crate::AttentionReport {
                    generated_at_epoch_s: 1_790_000_000,
                    sections: vec![],
                    since_epoch_s: None,
                },
            },
            expected_tag: "attention_report",
        },
        // --- Work-item deletion / errors ---
        TagCase {
            label: "WorkItemDeleted",
            event: FrontendEvent::WorkItemDeleted { id: "task_1".into() },
            expected_tag: "work_item_deleted",
        },
        TagCase {
            label: "WorkItemRestored",
            event: FrontendEvent::WorkItemRestored {
                item: WorkItem::Task(task()),
            },
            expected_tag: "work_item_restored",
        },
    ]
}

fn tag_cases_3() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "DependencyCycleRejected",
            event: FrontendEvent::DependencyCycleRejected {
                error: crate::DependencyCycleError {
                    path: vec![crate::DependencyCycleStep {
                        id: "task_a".into(),
                        name: "Schema".into(),
                        relation: "blocks".into(),
                    }],
                },
            },
            expected_tag: "dependency_cycle_rejected",
        },
        TagCase {
            label: "WorkError",
            event: FrontendEvent::WorkError { message: "boom".into() },
            expected_tag: "work_error",
        },
        TagCase {
            label: "WorkItemRefused",
            event: FrontendEvent::WorkItemRefused {
                id: "task_1".into(),
                code: BoardRefusalCode::BoundPr,
                message: "already has a PR".into(),
                suggested_action: Some(BoardRefusalAction::AddRevision),
            },
            expected_tag: "work_item_refused",
        },
        TagCase {
            label: "WorkItemDuplicateBlocked",
            event: FrontendEvent::WorkItemDuplicateBlocked {
                existing_id: "task_1".into(),
                existing_short_id: 439,
                name: "A task".into(),
                age_secs: 12,
            },
            expected_tag: "work_item_duplicate_blocked",
        },
        TagCase {
            label: "Error",
            event: FrontendEvent::Error { message: "boom".into() },
            expected_tag: "error",
        },
        // --- Session registration & engine config ---
        TagCase {
            label: "AppSessionRegistered",
            event: FrontendEvent::AppSessionRegistered,
            expected_tag: "app_session_registered",
        },
        TagCase {
            label: "EnginePoolConfig",
            event: FrontendEvent::EnginePoolConfig {
                worker_slots: 6,
                automation_slots: 2,
                review_slots: 2,
                coordinator_model: "claude-opus-4-8".into(),
                coordinator_effort: Some("high".into()),
                coordinators: None,
            },
            expected_tag: "engine_pool_config",
        },
        // --- Probes ---
        TagCase {
            label: "ProbeQueued",
            event: FrontendEvent::ProbeQueued {
                run_id: "run_1".into(),
                probe_id: "probe_1".into(),
                urgent: true,
                expected_delivery: Some(ProbeDeliveryExpectation::NextToolBoundary),
            },
            expected_tag: "probe_queued",
        },
        TagCase {
            label: "ProbeRefused",
            event: FrontendEvent::ProbeRefused {
                run_id: "run_1".into(),
                reason: "no live worker pane".into(),
            },
            expected_tag: "probe_refused",
        },
        TagCase {
            label: "ProbeStatusResult",
            event: FrontendEvent::ProbeStatusResult {
                run_id: "run_1".into(),
                probe_id: "probe_1".into(),
                state: ProbeDeliveryState::Buffered,
                urgent: true,
                detail: None,
                submitted: None,
                resumed: None,
            },
            expected_tag: "probe_status_result",
        },
        TagCase {
            label: "ProbeDelivered",
            event: FrontendEvent::ProbeDelivered {
                run_id: "run_1".into(),
                probe_id: "probe_1".into(),
                urgent: false,
                state: ProbeDeliveryState::Consumed,
                interrupt: ProbeInterruptOutcome::Interrupted,
                interrupt_attempts: 1,
                detail: None,
            },
            expected_tag: "probe_delivered",
        },
        TagCase {
            label: "ProbeReplied",
            event: FrontendEvent::ProbeReplied {
                run_id: "run_1".into(),
                probe_id: "probe_1".into(),
                text: "on it".into(),
            },
            expected_tag: "probe_replied",
        },
        TagCase {
            label: "ProbeDeliveryEscalated",
            event: FrontendEvent::ProbeDeliveryEscalated {
                run_id: "run_1".into(),
                probe_id: "probe_1".into(),
                reason: "unconfirmed".into(),
            },
            expected_tag: "probe_delivery_escalated",
        },
        // --- Worker pane control ---
        TagCase {
            label: "RunStopped",
            event: FrontendEvent::RunStopped { run_id: "run_1".into() },
            expected_tag: "run_stopped",
        },
        TagCase {
            label: "RunHeld",
            event: FrontendEvent::RunHeld {
                run_id: "run_1".into(),
                reason: Some("investigating".into()),
            },
            expected_tag: "run_held",
        },
        TagCase {
            label: "RunHoldReleased",
            event: FrontendEvent::RunHoldReleased { run_id: "run_1".into() },
            expected_tag: "run_hold_released",
        },
        TagCase {
            label: "WorkerPaneFocused",
            event: FrontendEvent::WorkerPaneFocused {
                run_id: "run_1".into(),
                slot_id: 3,
            },
            expected_tag: "worker_pane_focused",
        },
        TagCase {
            label: "WorkerInputSent",
            event: FrontendEvent::WorkerInputSent {
                run_id: "run_1".into(),
                slot_id: 3,
                probe_id: Some("probe-1".into()),
            },
            expected_tag: "worker_input_sent",
        },
        TagCase {
            label: "WorkerPaneInterrupted",
            event: FrontendEvent::WorkerPaneInterrupted {
                run_id: "run_1".into(),
                slot_id: 3,
            },
            expected_tag: "worker_pane_interrupted",
        },
        TagCase {
            label: "EngineRequest",
            event: FrontendEvent::EngineRequest {
                request_id: "req_1".into(),
                request: EngineToAppRequest::ListHostedPanes(ListHostedPanesInput {}),
            },
            expected_tag: "engine_request",
        },
        TagCase {
            label: "WorkerLiveStatesDelta",
            event: FrontendEvent::WorkerLiveStatesDelta {
                update: crate::worker_live_delta::WorkerLiveDelta::builder()
                    .sequence(2)
                    .base_sequence(1)
                    .upserts(vec![])
                    .removals(vec!["run-removed".into()])
                    .build(),
            },
            expected_tag: "worker_live_states_delta",
        },
        TagCase {
            label: "WorkerLiveStatesList",
            event: FrontendEvent::WorkerLiveStatesList {
                sequence: 0,
                states: vec![],
                doing_sections: Default::default(),
                queued_dispatch: Default::default(),
            },
            expected_tag: "worker_live_states_list",
        },
        TagCase {
            label: "TmuxWorkerStatusesList",
            event: FrontendEvent::TmuxWorkerStatusesList { statuses: vec![] },
            expected_tag: "tmux_worker_statuses_list",
        },
        TagCase {
            label: "ExecutionCancelled",
            event: FrontendEvent::ExecutionCancelled {
                execution: work_execution(),
            },
            expected_tag: "execution_cancelled",
        },
        TagCase {
            label: "PredecessorCleared",
            event: FrontendEvent::PredecessorCleared {
                message: "preserved predecessor work".into(),
            },
            expected_tag: "predecessor_cleared",
        },
        TagCase {
            label: "RunReaped",
            event: FrontendEvent::RunReaped {
                run_id: "run_1".into(),
                execution: work_execution(),
            },
            expected_tag: "run_reaped",
        },
        TagCase {
            label: "PaneRetired",
            event: FrontendEvent::PaneRetired { slot_id: 3 },
            expected_tag: "pane_retired",
        },
        TagCase {
            label: "HostedPaneStatusList",
            event: FrontendEvent::HostedPaneStatusList { panes: vec![] },
            expected_tag: "hosted_pane_status_list",
        },
        // --- Transcripts ---
        TagCase {
            label: "WorkerConversation",
            event: FrontendEvent::WorkerConversation {
                run_id: "exec_1".into(),
                view: Default::default(),
            },
            expected_tag: "worker_conversation",
        },
        TagCase {
            label: "RunTranscriptTail",
            event: FrontendEvent::RunTranscriptTail {
                run_id: "run_1".into(),
                transcript_path: "/tmp/t.jsonl".into(),
                lines: vec![],
                truncated: false,
                driver: Some("claude".into()),
            },
            expected_tag: "run_transcript_tail",
        },
        TagCase {
            label: "ExecutionTranscriptResult",
            event: FrontendEvent::ExecutionTranscriptResult {
                execution_id: "exec_1".into(),
                run_id: None,
                segments: vec![],
                is_live: true,
                complete: false,
            },
            expected_tag: "execution_transcript_result",
        },
        TagCase {
            label: "ExecutionTranscriptUnavailable",
            event: FrontendEvent::ExecutionTranscriptUnavailable {
                execution_id: "exec_1".into(),
                run_id: None,
                reason: "no transcript".into(),
            },
            expected_tag: "execution_transcript_unavailable",
        },
        // --- Pool summaries ---
        TagCase {
            label: "WorkspacePoolSummaryResult",
            event: FrontendEvent::WorkspacePoolSummaryResult { workspaces: vec![] },
            expected_tag: "workspace_pool_summary_result",
        },
    ]
}

fn tag_cases_4() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "WorkerPoolSummaryResult",
            event: FrontendEvent::WorkerPoolSummaryResult { pools: vec![] },
            expected_tag: "worker_pool_summary_result",
        },
        // --- Dependencies ---
        TagCase {
            label: "DependencyAdded",
            event: FrontendEvent::DependencyAdded { edge: dependency() },
            expected_tag: "dependency_added",
        },
        TagCase {
            label: "DependencyRemoved",
            event: FrontendEvent::DependencyRemoved {
                dependent_id: "task_2".into(),
                prerequisite_id: "task_1".into(),
                relation: "blocks".into(),
                removed: true,
            },
            expected_tag: "dependency_removed",
        },
        TagCase {
            label: "DependencyList",
            event: FrontendEvent::DependencyList {
                view: WorkItemDependencyView {
                    work_item_id: "task_1".into(),
                    dependents: vec![],
                    prerequisites: vec![],
                },
            },
            expected_tag: "dependency_list",
        },
        TagCase {
            label: "DependencyDetail",
            event: FrontendEvent::DependencyDetail {
                detail: WorkItemDependencyDetail {
                    work_item_id: "task_1".into(),
                    dependents: vec![],
                    prerequisites: vec![],
                },
            },
            expected_tag: "dependency_detail",
        },
        // --- Live status ---
        TagCase {
            label: "LiveStatusEnabledSet",
            event: FrontendEvent::LiveStatusEnabledSet {
                slot_id: 3,
                enabled: true,
            },
            expected_tag: "live_status_enabled_set",
        },
        TagCase {
            label: "LiveStatusDisabledSlotsList",
            event: FrontendEvent::LiveStatusDisabledSlotsList { slot_ids: vec![] },
            expected_tag: "live_status_disabled_slots_list",
        },
        TagCase {
            label: "LiveStatusDebugReportEvent",
            event: FrontendEvent::LiveStatusDebugReportEvent {
                report: live_status_debug_report(),
            },
            expected_tag: "live_status_debug_report_event",
        },
        TagCase {
            label: "ProjectDesignDocResolved",
            event: FrontendEvent::ProjectDesignDocResolved {
                output: ResolveProjectDesignDocOutput {
                    project_id: "proj_1".into(),
                    state: ProjectDesignDocState::NotSet,
                },
            },
            expected_tag: "project_design_doc_resolved",
        },
        TagCase {
            label: "ExecutionLabelsResolved",
            event: FrontendEvent::ExecutionLabelsResolved {
                labels: vec![
                    crate::ExecutionWorkLabel::builder()
                        .execution_id("exec_1")
                        .status(crate::ExecutionLabelStatus::Resolved)
                        .work_item_title("Fix fencer scraping")
                        .build(),
                ],
            },
            expected_tag: "execution_labels_resolved",
        },
        TagCase {
            label: "ProductDesignDocsList",
            event: FrontendEvent::ProductDesignDocsList {
                product_id: "prod_1".into(),
                state: DesignDocTreeState::Loaded {
                    tree: DesignDocTree::builder()
                        .repo_remote_url("git@github.com:brianduff/flunge.git")
                        .owner_repo("brianduff/flunge")
                        .branch("main")
                        .git_ref("b95bd654ec91f84f70f62127ef8d53317bd52ebb")
                        .entries(vec![DesignDocEntry {
                            path: "docs/design-docs/backend-preview-environments.md".into(),
                            size: Some(4096),
                        }])
                        .fetched_at("2026-07-23T12:00:00Z")
                        .build(),
                },
            },
            expected_tag: "product_design_docs_list",
        },
        TagCase {
            label: "ProductDesignDocContent",
            event: FrontendEvent::ProductDesignDocContent {
                repo_remote_url: "git@github.com:brianduff/flunge.git".into(),
                path: "docs/design-docs/backend-preview-environments.md".into(),
                git_ref: "b95bd654ec91f84f70f62127ef8d53317bd52ebb".into(),
                content: DesignDocContent::loaded("# Backend preview environments"),
            },
            expected_tag: "product_design_doc_content",
        },
        // --- Conflict-resolution receipts ---
        TagCase {
            label: "ConflictResolutionMarkedFailed",
            event: FrontendEvent::ConflictResolutionMarkedFailed {
                attempt: conflict_resolution(),
            },
            expected_tag: "conflict_resolution_marked_failed",
        },
        // --- CI-remediation receipts ---
        TagCase {
            label: "CiRemediationClassified",
            event: FrontendEvent::CiRemediationClassified {
                attempt: ci_remediation(),
            },
            expected_tag: "ci_remediation_classified",
        },
        TagCase {
            label: "CiRemediationMarkedFailed",
            event: FrontendEvent::CiRemediationMarkedFailed {
                attempt: ci_remediation(),
            },
            expected_tag: "ci_remediation_marked_failed",
        },
        TagCase {
            label: "CiRemediationRetriggered",
            event: FrontendEvent::CiRemediationRetriggered {
                attempt: ci_remediation(),
                new_id: "run_99".into(),
            },
            expected_tag: "ci_remediation_retriggered",
        },
        TagCase {
            label: "CiRemediationSucceededViaRebase",
            event: FrontendEvent::CiRemediationSucceededViaRebase {
                attempt: ci_remediation(),
                budget_refunded: true,
            },
            expected_tag: "ci_remediation_succeeded_via_rebase",
        },
        TagCase {
            label: "CiRemediationSucceededViaRebaseRejected",
            event: FrontendEvent::CiRemediationSucceededViaRebaseRejected {
                attempt_id: "cir_1".into(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/1".into(),
                status: "still_pending".into(),
                live_sha: Some("abc123".into()),
            },
            expected_tag: "ci_remediation_succeeded_via_rebase_rejected",
        },
        TagCase {
            label: "CiRemediationNoopValidated",
            event: FrontendEvent::CiRemediationNoopValidated {
                attempt: ci_remediation(),
                validated_sha: Some("abc123".into()),
                observed_sha: Some("abc123".into()),
            },
            expected_tag: "ci_remediation_noop_validated",
        },
        TagCase {
            label: "CiRemediationNoopRejected",
            event: FrontendEvent::CiRemediationNoopRejected {
                attempt_id: "cir_1".into(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/1".into(),
                status: "still_pending".into(),
                live_sha: Some("abc123".into()),
                observed_sha: Some("abc123".into()),
            },
            expected_tag: "ci_remediation_noop_rejected",
        },
        TagCase {
            label: "ConflictResolutionsList",
            event: FrontendEvent::ConflictResolutionsList { attempts: vec![] },
            expected_tag: "conflict_resolutions_list",
        },
        TagCase {
            label: "ConflictHotspots",
            event: FrontendEvent::ConflictHotspots {
                report: conflict_hotspot_report(),
            },
            expected_tag: "conflict_hotspots",
        },
        TagCase {
            label: "ConflictResolution",
            event: FrontendEvent::ConflictResolution {
                attempt: conflict_resolution(),
            },
            expected_tag: "conflict_resolution",
        },
        TagCase {
            label: "ConflictResolutionRetried",
            event: FrontendEvent::ConflictResolutionRetried {
                attempt: conflict_resolution(),
            },
            expected_tag: "conflict_resolution_retried",
        },
        TagCase {
            label: "ConflictResolutionMarkedAbandoned",
            event: FrontendEvent::ConflictResolutionMarkedAbandoned {
                attempt: conflict_resolution(),
            },
            expected_tag: "conflict_resolution_marked_abandoned",
        },
        // --- Activity-feed pushes: conflict resolution ---
        TagCase {
            label: "ConflictResolutionStarted",
            event: FrontendEvent::ConflictResolutionStarted {
                attempt: conflict_resolution().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "crz_1".into(),
                pr_url: "https://example.test/pr/42".into(),
            },
            expected_tag: "conflict_resolution_started",
        },
        TagCase {
            label: "ConflictResolutionSucceeded",
            event: FrontendEvent::ConflictResolutionSucceeded {
                attempt: conflict_resolution().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "crz_1".into(),
                pr_url: "https://example.test/pr/42".into(),
            },
            expected_tag: "conflict_resolution_succeeded",
        },
        TagCase {
            label: "ConflictResolutionFailed",
            event: FrontendEvent::ConflictResolutionFailed {
                attempt: conflict_resolution().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "crz_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                failure_reason: "gave up".into(),
            },
            expected_tag: "conflict_resolution_failed",
        },
        TagCase {
            label: "ConflictResolutionAbandoned",
            event: FrontendEvent::ConflictResolutionAbandoned {
                attempt: conflict_resolution().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "crz_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                failure_reason: "pr closed".into(),
            },
            expected_tag: "conflict_resolution_abandoned",
        },
        TagCase {
            label: "StackProposalOffered",
            event: FrontendEvent::StackProposalOffered {
                product_id: "prod_1".into(),
                base_pr_url: "https://example.test/pr/1".into(),
                base_pr_number: 1,
                dependent_pr_url: "https://example.test/pr/2".into(),
                dependent_pr_number: 2,
                overlapping_files: vec![],
            },
            expected_tag: "stack_proposal_offered",
        },
        // --- Activity-feed pushes: CI remediation ---
        TagCase {
            label: "CiRemediationStarted",
            event: FrontendEvent::CiRemediationStarted {
                attempt: ci_remediation().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "cir_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                attempt_kind: "fix".into(),
            },
            expected_tag: "ci_remediation_started",
        },
        TagCase {
            label: "CiRemediationSucceeded",
            event: FrontendEvent::CiRemediationSucceeded {
                attempt: ci_remediation().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "cir_1".into(),
                pr_url: "https://example.test/pr/42".into(),
            },
            expected_tag: "ci_remediation_succeeded",
        },
    ]
}

fn tag_cases_5() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "CiFailureCleared",
            event: FrontendEvent::CiFailureCleared {
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                attempt: Some(ci_remediation().list_entry()),
            },
            expected_tag: "ci_failure_cleared",
        },
        TagCase {
            label: "CiRemediationFailed",
            event: FrontendEvent::CiRemediationFailed {
                attempt: ci_remediation().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "cir_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                failure_reason: "gave up".into(),
            },
            expected_tag: "ci_remediation_failed",
        },
        TagCase {
            label: "CiRemediationAbandoned",
            event: FrontendEvent::CiRemediationAbandoned {
                attempt: ci_remediation().list_entry(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "cir_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                failure_reason: "opt-out".into(),
            },
            expected_tag: "ci_remediation_abandoned",
        },
        TagCase {
            label: "CiRemediationExhausted",
            event: FrontendEvent::CiRemediationExhausted {
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                attempts_used: 3,
                budget: 3,
            },
            expected_tag: "ci_remediation_exhausted",
        },
        TagCase {
            label: "CiRemediationFlakyRetriggered",
            event: FrontendEvent::CiRemediationFlakyRetriggered {
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                attempt_id: "cir_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                new_run_id: "run_99".into(),
            },
            expected_tag: "ci_remediation_flaky_retriggered",
        },
        TagCase {
            label: "CiNeverStartsAlert",
            event: FrontendEvent::CiNeverStartsAlert {
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                head_sha: "abc123".into(),
                level: "30m".into(),
                elapsed_seconds: 1800,
            },
            expected_tag: "ci_never_starts_alert",
        },
        // --- Effort audit ---
        TagCase {
            label: "EffortAuditReport",
            event: FrontendEvent::EffortAuditReport {
                report: effort_audit_report(),
            },
            expected_tag: "effort_audit_report",
        },
        TagCase {
            label: "EffortEscalationRecorded",
            event: FrontendEvent::EffortEscalationRecorded {
                event: effort_escalation(),
            },
            expected_tag: "effort_escalation_recorded",
        },
        // --- Cost reporting ---
        TagCase {
            label: "WorkItemCostReport",
            event: FrontendEvent::WorkItemCostReport {
                report: task_cost_report(),
            },
            expected_tag: "work_item_cost_report",
        },
        TagCase {
            label: "WorkItemHistory",
            event: FrontendEvent::WorkItemHistory {
                history: Box::new(
                    crate::WorkItemHistory::builder()
                        .work_item_id("wrk_1")
                        .root_work_item_id("wrk_1")
                        .short_id(42)
                        .generated_at_epoch_s(1_790_000_000)
                        .kind("task")
                        .name("Test task")
                        .summary(
                            crate::WorkItemHistorySummary::builder()
                                .cost(task_cost_report())
                                .current_status("in_review")
                                .revision_count(0)
                                .run_count(1)
                                .created_at_epoch_s(1_789_999_000)
                                .elapsed_secs(1_000)
                                .build(),
                        )
                        .build(),
                ),
            },
            expected_tag: "work_item_history",
        },
        TagCase {
            label: "DoneHistoryPage",
            event: FrontendEvent::DoneHistoryPage {
                page: crate::DoneHistoryPage {
                    product_id: "prod_1".into(),
                    root_ids: vec![],
                    items: vec![],
                    next_cursor: None,
                },
            },
            expected_tag: "done_history_page",
        },
        TagCase {
            label: "WorkRepositoryUrls",
            event: FrontendEvent::WorkRepositoryUrls {
                product_id: "prod_1".into(),
                urls: vec![],
            },
            expected_tag: "work_repository_urls",
        },
        TagCase {
            label: "CostWindowReport",
            event: FrontendEvent::CostWindowReport {
                report: window_cost_report(),
            },
            expected_tag: "cost_window_report",
        },
        TagCase {
            label: "TopCostConsumers",
            event: FrontendEvent::TopCostConsumers {
                report: top_cost_report(),
            },
            expected_tag: "top_cost_consumers",
        },
        TagCase {
            label: "TokenUsageRows",
            event: FrontendEvent::TokenUsageRows {
                report: token_usage_rows_report(),
            },
            expected_tag: "token_usage_rows",
        },
        TagCase {
            label: "TokenUsageSeries",
            event: FrontendEvent::TokenUsageSeries {
                report: token_usage_series_report(),
            },
            expected_tag: "token_usage_series",
        },
        TagCase {
            label: "TokenUsageStageBreakdown",
            event: FrontendEvent::TokenUsageStageBreakdown {
                report: token_usage_stage_breakdown_report(),
            },
            expected_tag: "token_usage_stage_breakdown",
        },
        TagCase {
            label: "RunHistory",
            event: FrontendEvent::RunHistory {
                report: runs_list_report(),
            },
            expected_tag: "run_history",
        },
        TagCase {
            label: "ReviewYieldReport",
            event: FrontendEvent::ReviewYieldReport {
                report: review_yield_report(),
            },
            expected_tag: "review_yield_report",
        },
        // --- Planner / project lifecycle ---
        TagCase {
            label: "PlannerRunsList",
            event: FrontendEvent::PlannerRunsList {
                project_id: "proj_1".into(),
                runs: vec![],
                project_plan: None,
            },
            expected_tag: "planner_runs_list",
        },
        TagCase {
            label: "PlanProjectResult",
            event: FrontendEvent::PlanProjectResult {
                project_id: "proj_1".into(),
                outcome: "staged".into(),
                message: "ok".into(),
                created: 0,
                edges: 0,
                skipped: 0,
                run_id: None,
                proposal: None,
            },
            expected_tag: "plan_project_result",
        },
        TagCase {
            label: "ProjectPostmortemResult",
            event: FrontendEvent::ProjectPostmortemResult {
                task: task(),
                created: true,
            },
            expected_tag: "project_postmortem_result",
        },
        TagCase {
            label: "ReleaseProjectResult",
            event: FrontendEvent::ReleaseProjectResult {
                project_id: "proj_1".into(),
                run_id: "run_1".into(),
                released: 0,
            },
            expected_tag: "release_project_result",
        },
        TagCase {
            label: "ResearchWorkspaceResult",
            event: FrontendEvent::ResearchWorkspaceResult {
                outcome: crate::ResearchWorkspaceOutcome::Released { lease_id: "l1".into() },
            },
            expected_tag: "research_workspace_result",
        },
        TagCase {
            label: "UnpopulateProjectResult",
            event: FrontendEvent::UnpopulateProjectResult {
                project_id: "proj_1".into(),
                run_id: "run_1".into(),
                deleted: vec![],
                preserved: vec![],
            },
            expected_tag: "unpopulate_project_result",
        },
        // --- Worker proposals ---
        TagCase {
            label: "WorkerGatewayResult",
            event: FrontendEvent::WorkerGatewayResult {
                status: "queued".into(),
                value: serde_json::json!({"id": "receipt"}),
            },
            expected_tag: "worker_gateway_result",
        },
        TagCase {
            label: "ProposalSubmitted",
            event: FrontendEvent::ProposalSubmitted {
                proposal: worker_proposal(),
                already_submitted: false,
            },
            expected_tag: "proposal_submitted",
        },
        TagCase {
            label: "ProposalRejected",
            event: FrontendEvent::ProposalRejected {
                error: ProposalSubmissionError::validation(vec![ProposalFieldError::new(
                    "reason",
                    "required field is missing",
                )]),
            },
            expected_tag: "proposal_rejected",
        },
        TagCase {
            label: "ProposalsList",
            event: FrontendEvent::ProposalsList {
                work_item_id: "task_1".into(),
                proposals: vec![worker_proposal()],
            },
            expected_tag: "proposals_list",
        },
        // --- Screenshot evidence attachments ---
        TagCase {
            label: "AttachmentStored",
            event: FrontendEvent::AttachmentStored {
                attachment: work_attachment(),
                already_stored: false,
                evidence_base_url: Some("http://127.0.0.1:8419".into()),
            },
            expected_tag: "attachment_stored",
        },
        TagCase {
            label: "AttachmentsList",
            event: FrontendEvent::AttachmentsList {
                work_item_id: "task_1".into(),
                attachments: vec![work_attachment()],
                evidence_base_url: None,
            },
            expected_tag: "attachments_list",
        },
        TagCase {
            label: "WorkerContextResult",
            event: FrontendEvent::WorkerContextResult {
                bundle: Box::new(worker_context_bundle()),
            },
            expected_tag: "worker_context_result",
        },
        TagCase {
            label: "PrStatusResult",
            event: FrontendEvent::PrStatusResult {
                status: PrStatusView::builder()
                    .pr_url("https://github.com/example/repo/pull/1")
                    .mergeable("mergeable")
                    .merge_state_status("CLEAN")
                    .head_sha("abc123")
                    .observed_at("1747000000")
                    .build(),
            },
            expected_tag: "pr_status_result",
        },
        TagCase {
            label: "PrBodyResult",
            event: FrontendEvent::PrBodyResult {
                body: PrBodyView::builder()
                    .pr_url("https://github.com/example/repo/pull/1")
                    .body("## Summary\n...")
                    .build(),
            },
            expected_tag: "pr_body_result",
        },
        TagCase {
            label: "PrChecksResult",
            event: FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder()
                    .outcome(crate::PrChecksOutcome::Pass)
                    .pr_url("https://github.com/example/repo/pull/1")
                    .head_sha("abc123")
                    .observed_at("1747000000")
                    .build(),
            },
            expected_tag: "pr_checks_result",
        },
    ]
}

fn tag_cases_6() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "PrFileContentsResult",
            event: FrontendEvent::PrFileContentsResult {
                contents: crate::PrFileContents::builder()
                    .pr_url("https://github.com/example/repo/pull/1")
                    .base_sha("base").head_sha("head").path("file.rs")
                    .old(crate::PrFileContent::Text { text: String::new() }).build(),
            },
            expected_tag: "pr_file_contents_result",
        },
        TagCase {
            label: "PrDiffResult",
            event: FrontendEvent::PrDiffResult {
                diff: crate::PrDiffView::builder()
                    .pr_url("https://github.com/example/repo/pull/1")
                    .base_sha("base123")
                    .head_sha("head456")
                    .fetched_at("1747000000")
                    .files(vec![
                        crate::PrDiffFile::builder()
                            .path("src/lib.rs")
                            .additions(1)
                            .deletions(0)
                            .status(crate::PrDiffFileStatus::Modified)
                            .patch("@@ -1,1 +1,2 @@\n a\n+b")
                            .build(),
                    ])
                    .build(),
            },
            expected_tag: "pr_diff_result",
        },
        TagCase {
            label: "ConflictRulesResult",
            event: FrontendEvent::ConflictRulesResult {
                rules: ConflictRulesView::default(),
                repair_divergence: true,
            },
            expected_tag: "conflict_rules_result",
        },
        TagCase {
            label: "CoordinatorChatResult",
            event: FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning {
                    reason: "the chat backend is not running".into(),
                },
            },
            expected_tag: "coordinator_chat_result",
        },
        TagCase {
            label: "CoordinatorConversationResult",
            event: FrontendEvent::CoordinatorConversationResult {
                page: crate::CoordinatorConversationPage::builder()
                    .entries(vec![
                        crate::CoordinatorConversationEntry::builder()
                            .role(crate::CoordinatorConversationRole::Owner)
                            .text("CI host disk is full")
                            .timestamp("2026-12-06T12:00:00Z")
                            .ts_ms(1_796_558_400_000)
                            .build(),
                    ])
                    .fenced_text("<interactive-coordinator-conversation nonce=\"abc\">\n[2026-12-06T12:00:00Z] owner: CI host disk is full\n</interactive-coordinator-conversation nonce=\"abc\">\n")
                    .has_more(false)
                    .since_epoch_secs(1_796_472_000)
                    .total_matched(1)
                    .truncated_by_size(false)
                    .build(),
            },
            expected_tag: "coordinator_conversation_result",
        },
        TagCase {
            label: "CoordinatorThreadsResult",
            event: FrontendEvent::CoordinatorThreadsResult {
                outcome: crate::CoordinatorThreadsOutcome::List {
                    threads: vec![],
                    threads_enabled: true,
                },
            },
            expected_tag: "coordinator_threads_result",
        },
        TagCase {
            label: "CoordinatorHandoffResult",
            event: FrontendEvent::CoordinatorHandoffResult {
                handoff: Some(coordinator_handoff()),
                authorization_delivery: Some(
                    CoordinatorHandoffAuthorizationDelivery::builder()
                        .requested(true)
                        .detail("accepted by the main session's inbox")
                        .build(),
                ),
            },
            expected_tag: "coordinator_handoff_result",
        },
        TagCase {
            label: "CoordinatorResetRequestStatus",
            event: FrontendEvent::CoordinatorResetRequestStatus { pending: true },
            expected_tag: "coordinator_reset_request_status",
        },
        TagCase {
            label: "CoordinatorHandoffSet",
            event: FrontendEvent::CoordinatorHandoffSet {
                handoff: coordinator_handoff(),
            },
            expected_tag: "coordinator_handoff_set",
        },
        TagCase {
            label: "CoordinatorHandoffConflict",
            event: FrontendEvent::CoordinatorHandoffConflict {
                current_write_id: "write-2".into(),
                current_body: "- latest operator note".into(),
            },
            expected_tag: "coordinator_handoff_conflict",
        },
        TagCase {
            label: "CoordinatorGuidanceList",
            event: FrontendEvent::CoordinatorGuidanceList {
                guidance: vec![
                    CoordinatorGuidanceView::builder()
                        .product_id("prod_1")
                        .fetched_at("2026-10-09T12:00:00Z")
                        .path(COORDINATOR_GUIDANCE_PATH)
                        .product_name("Boss")
                        .state(CoordinatorGuidanceState::Loaded {
                            git_ref: "b95bd654ec91f84f70f62127ef8d53317bd52ebb".into(),
                            bytes: 12,
                            markdown: "# Boss rules".into(),
                        })
                        .owner_repo("spinyfin/mono")
                        .repo_remote_url("git@github.com:spinyfin/mono.git")
                        .build(),
                    CoordinatorGuidanceView::builder()
                        .product_id("prod_2")
                        .fetched_at("2026-10-09T12:00:00Z")
                        .path(COORDINATOR_GUIDANCE_PATH)
                        .product_name("Notes")
                        .state(CoordinatorGuidanceState::NoRepoConfigured)
                        .build(),
                ],
            },
            expected_tag: "coordinator_guidance_list",
        },
        TagCase {
            label: "WorkerTierDenied",
            event: FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial::redirect(
                    "CreateTask",
                    WorkerTierDenialReason::MutatingTaxonomy,
                    "boss propose followup-task",
                ),
            },
            expected_tag: "worker_tier_denied",
        },
        // --- Feature flags & settings ---
        TagCase {
            label: "FeatureFlagCleanup",
            event: FrontendEvent::FeatureFlagCleanup {
                name: "editorial_controls".into(),
                current_state: "OFF".into(),
                suggested_enabled: Some(false),
                task_id: None,
                product_id: "boss".into(),
            },
            expected_tag: "feature_flag_cleanup",
        },
        TagCase {
            label: "FeatureFlagsList",
            event: FrontendEvent::FeatureFlagsList {
                flags: vec![],
                experiments: vec![],
            },
            expected_tag: "feature_flags_list",
        },
        TagCase {
            label: "FeatureFlagSet",
            event: FrontendEvent::FeatureFlagSet {
                name: "some_flag".into(),
                enabled: true,
            },
            expected_tag: "feature_flag_set",
        },
        // --- Engine metadata ---
        TagCase {
            label: "EngineVersionResult",
            event: FrontendEvent::EngineVersionResult {
                version: "1.0.4-dev-abc123".into(),
                git_sha: "abc123".into(),
                build_time: "2026-01-01T00:00:00Z".into(),
                binary_fingerprint: "def456".into(),
            },
            expected_tag: "engine_version_result",
        },
        TagCase {
            label: "EngineHealthResult",
            event: FrontendEvent::EngineHealthResult {
                report: EngineHealthReport {
                    engine_version: "1.0.4-dev-abc123".into(),
                    engine_git_sha: "abc123".into(),
                    anthropic_api_key_present: true,
                    dispatch_paused: false,
                    automation_paused: false,
                    review_guide_reenqueue: None,
                    issues: vec![],
                    spawn_failure_streaks: vec![],
                    conditions: vec![],
                    conditions_enabled: false,
                    post_bind_startup: None,
            background_startup: None,
                },
            },
            expected_tag: "engine_health_result",
        },
        TagCase {
            label: "ConditionsResult",
            event: FrontendEvent::ConditionsResult {
                enabled: true,
                conditions: vec![
                    crate::EngineCondition::builder()
                        .kind(crate::ConditionKind::CiInfrastructureFailure)
                        .scope(crate::ConditionScope::Host("rascal".into()))
                        .since_epoch_s(1_796_590_000)
                        .last_seen_epoch_s(1_796_590_300)
                        .evidence("No space left on device")
                        .recommended_handling("Retry the failed CI job instead of fixing or escalating.")
                        .build(),
                ],
            },
            expected_tag: "conditions_result",
        },
        TagCase {
            label: "SettingsList",
            event: FrontendEvent::SettingsList {
                settings: vec![],
                string_settings: vec![],
                coordinators: None,
            },
            expected_tag: "settings_list",
        },
        TagCase {
            label: "OffsiteBackupSettings",
            event: FrontendEvent::OffsiteBackupSettings {
                settings: OffsiteBackupSettings {
                    enabled: true,
                    destination: Some("/mnt/sync".into()),
                    keep_hourly: 24,
                    keep_daily: 14,
                    load_error: None,
                },
            },
            expected_tag: "offsite_backup_settings",
        },
        TagCase {
            label: "SettingSet",
            event: FrontendEvent::SettingSet {
                key: "some_setting".into(),
                enabled: true,
                value: None,
                coordinators: None,
            },
            expected_tag: "setting_set",
        },
        TagCase {
            label: "SelectedProductResult",
            event: FrontendEvent::SelectedProductResult {
                state: crate::SelectedProductState::AppNotConnected,
            },
            expected_tag: "selected_product_result",
        },
        TagCase {
            label: "SelectedProductReported",
            event: FrontendEvent::SelectedProductReported { accepted: true },
            expected_tag: "selected_product_reported",
        },
        // --- Hosts ---
        TagCase {
            label: "HostsList",
            event: FrontendEvent::HostsList { hosts: vec![] },
            expected_tag: "hosts_list",
        },
        TagCase {
            label: "HostResult",
            event: FrontendEvent::HostResult { host: host_snapshot() },
            expected_tag: "host_result",
        },
        TagCase {
            label: "HostUpdated",
            event: FrontendEvent::HostUpdated { host: host_snapshot() },
            expected_tag: "host_updated",
        },
        TagCase {
            label: "HostRemoved",
            event: FrontendEvent::HostRemoved { id: "local".into() },
            expected_tag: "host_removed",
        },
        // --- Metrics ---
        TagCase {
            label: "MetricsShowLiveResult",
            event: FrontendEvent::MetricsShowLiveResult { entry: None },
            expected_tag: "metrics_show_live_result",
        },
        TagCase {
            label: "MetricsListLiveResult",
            event: FrontendEvent::MetricsListLiveResult { entries: vec![] },
            expected_tag: "metrics_list_live_result",
        },
        TagCase {
            label: "MetricsResetDone",
            event: FrontendEvent::MetricsResetDone {
                name: None,
                counters_reset: 0,
                gauges_reset: 0,
            },
            expected_tag: "metrics_reset_done",
        },
        // --- Dispatch / reconcilers ---
        TagCase {
            label: "PrReconcilersKicked",
            event: FrontendEvent::PrReconcilersKicked { kicked: true },
            expected_tag: "pr_reconcilers_kicked",
        },
        TagCase {
            label: "DispatchStateResult",
            event: FrontendEvent::DispatchStateResult {
                paused: false,
                paused_since_epoch_s: None,
                reviews_exempt: false,
                reason: None,
                scope: None,
                origin: None,
            },
            expected_tag: "dispatch_state_result",
        },
        TagCase {
            label: "ExternalTrackerSyncStarted",
            event: FrontendEvent::ExternalTrackerSyncStarted {
                product_id: "prod_1".into(),
            },
            expected_tag: "external_tracker_sync_started",
        },
        // --- CI remediation lists / budget ---
        TagCase {
            label: "CiRemediationsList",
            event: FrontendEvent::CiRemediationsList { attempts: vec![] },
            expected_tag: "ci_remediations_list",
        },
        TagCase {
            label: "CiRemediation",
            event: FrontendEvent::CiRemediation {
                attempt: ci_remediation(),
            },
            expected_tag: "ci_remediation",
        },
    ]
}

fn tag_cases_7() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "CiRemediationRetryDone",
            event: FrontendEvent::CiRemediationRetryDone {
                work_item_id: "task_1".into(),
                budget: ci_budget(),
                was_exhausted: false,
            },
            expected_tag: "ci_remediation_retry_done",
        },
        TagCase {
            label: "CiFixAttemptGranted",
            event: FrontendEvent::CiFixAttemptGranted {
                work_item_id: "task_1".into(),
                attempt: ci_remediation(),
                revision_task_id: "task_rev_1".into(),
                budget: ci_budget(),
            },
            expected_tag: "ci_fix_attempt_granted",
        },
        TagCase {
            label: "CiRemediationMarkedAbandoned",
            event: FrontendEvent::CiRemediationMarkedAbandoned {
                attempt: ci_remediation(),
            },
            expected_tag: "ci_remediation_marked_abandoned",
        },
        TagCase {
            label: "CiBudget",
            event: FrontendEvent::CiBudget { budget: ci_budget() },
            expected_tag: "ci_budget",
        },
        TagCase {
            label: "CiBudgetUpdated",
            event: FrontendEvent::CiBudgetUpdated { budget: ci_budget() },
            expected_tag: "ci_budget_updated",
        },
        TagCase {
            label: "EngineAttemptsList",
            event: FrontendEvent::EngineAttemptsList {
                attempts: vec![],
                background_work: vec![],
            },
            expected_tag: "engine_attempts_list",
        },
        // --- Reveal / shutdown / auth ---
        TagCase {
            label: "WorkItemRevealed",
            event: FrontendEvent::WorkItemRevealed { id: "task_1".into() },
            expected_tag: "work_item_revealed",
        },
        TagCase {
            label: "WorkItemRevealAmbiguous",
            event: FrontendEvent::WorkItemRevealAmbiguous {
                selector: "T1".into(),
                message: "T1 exists in Boss and isse — which one?".into(),
                candidates: vec![WorkItemRevealChoice {
                    id: "task_1".into(),
                    name: "Boss row".into(),
                    product_name: "Boss".into(),
                    product_slug: "boss".into(),
                    status: "done".into(),
                }],
            },
            expected_tag: "work_item_reveal_ambiguous",
        },
        TagCase {
            label: "DocumentOpened",
            event: FrontendEvent::DocumentOpened {
                path: "/tmp/design.md".into(),
            },
            expected_tag: "document_opened",
        },
        TagCase {
            label: "ShutdownAccepted",
            event: FrontendEvent::ShutdownAccepted,
            expected_tag: "shutdown_accepted",
        },
        TagCase {
            label: "CoordinatorRecreated",
            event: FrontendEvent::CoordinatorRecreated,
            expected_tag: "coordinator_recreated",
        },
        TagCase {
            label: "ShutdownRejected",
            event: FrontendEvent::ShutdownRejected {
                reason: "token_mismatch".into(),
            },
            expected_tag: "shutdown_rejected",
        },
        TagCase {
            label: "GitHubAuthState",
            event: FrontendEvent::GitHubAuthState {
                state: GitHubAuthStateDto::Disconnected,
            },
            expected_tag: "git_hub_auth_state",
        },
        TagCase {
            label: "TrunkStatus",
            event: FrontendEvent::TrunkStatus {
                configured: true,
                source: Some("keychain".into()),
                queue_check: None,
                note: None,
            },
            expected_tag: "trunk_status",
        },
        // --- Comments ---
        TagCase {
            label: "CommentResult",
            event: FrontendEvent::CommentResult {
                comment: work_comment(),
            },
            expected_tag: "comment_result",
        },
        TagCase {
            label: "CommentsGetResult",
            event: FrontendEvent::CommentsGetResult {
                comment: work_comment(),
                thread_entries: vec![],
                answer_agent_runs: vec![],
            },
            expected_tag: "comments_get_result",
        },
        TagCase {
            label: "CommentsList",
            event: FrontendEvent::CommentsList {
                artifact_kind: "work_item".into(),
                artifact_id: "task_1".into(),
                comments: vec![],
            },
            expected_tag: "comments_list",
        },
        TagCase {
            label: "AnswerAgentRunsList",
            event: FrontendEvent::AnswerAgentRunsList {
                comment_id: "cmt_1".into(),
                answer_agent_runs: vec![],
            },
            expected_tag: "answer_agent_runs_list",
        },
        TagCase {
            label: "CommentsBannerState",
            event: FrontendEvent::CommentsBannerState {
                artifact_kind: "pr_doc".into(),
                artifact_id: "pr_doc:git@example.com:foo.git:main:doc.md".into(),
                state: CommentsBannerState {
                    revisable: false,
                    unresolved_count: 0,
                    in_revision_count: 0,
                    doc_kind: None,
                    pr_closed: false,
                },
            },
            expected_tag: "comments_banner_state",
        },
        TagCase {
            label: "CommentsResolved",
            event: FrontendEvent::CommentsResolved {
                artifact_kind: "work_item".into(),
                artifact_id: "task_1".into(),
                comments: vec![],
            },
            expected_tag: "comments_resolved",
        },
        TagCase {
            label: "CommentsReviseDocResult",
            event: FrontendEvent::CommentsReviseDocResult {
                outcome: ReviseDocOutcome::NoUnresolvedComments,
            },
            expected_tag: "comments_revise_doc_result",
        },
        // --- Terminals & merge ---
        TagCase {
            label: "ReviewTerminalProgress",
            event: FrontendEvent::ReviewTerminalProgress {
                work_item_id: "task_1".into(),
                step: "Leasing workspace".into(),
                status: "started".into(),
                elapsed_ms: 0,
                error: None,
            },
            expected_tag: "review_terminal_progress",
        },
        TagCase {
            label: "ReviewTerminalReady",
            event: FrontendEvent::ReviewTerminalReady {
                work_item_id: "task_1".into(),
                workspace_path: "/tmp/ws".into(),
                lease_id: "lease_1".into(),
            },
            expected_tag: "review_terminal_ready",
        },
        TagCase {
            label: "LiveWorkspaceTerminalReady",
            event: FrontendEvent::LiveWorkspaceTerminalReady {
                work_item_id: "task_1".into(),
                workspace_path: "/tmp/ws".into(),
            },
            expected_tag: "live_workspace_terminal_ready",
        },
        TagCase {
            label: "ReviewDriversResult",
            event: FrontendEvent::ReviewDriversResult {
                current: ReviewDrivers::default(),
                eligible: vec!["agy".into(), "claude".into(), "codex".into()],
            },
            expected_tag: "review_drivers_result",
        },
        TagCase {
            label: "ReviewGuideSummary",
            event: FrontendEvent::ReviewGuideSummary {
                summary: Some(
                    ReviewGuideSummary::builder()
                        .series_id("prgs_1")
                        .root_task_id("task_1")
                        .canonical_pr_url("https://github.com/acme/widget/pull/4")
                        .lifecycle("ready")
                        .request_epoch(1)
                        .build(),
                ),
            },
            expected_tag: "review_guide_summary",
        },
        TagCase {
            label: "ReviewGuideContent",
            event: FrontendEvent::ReviewGuideContent {
                version_id: "prgv_1".to_owned(),
                content: Some(
                    ReviewGuideVersion::builder()
                        .id("prgv_1")
                        .series_id("prgs_1")
                        .comparison_id("prgc_1")
                        .attempt_id("prga_1")
                        .markdown("# Guide\n")
                        .content_hash("deadbeef")
                        .prompt_version("review-guide-v1")
                        .generated_at("2026-01-01T00:00:00Z")
                        .build(),
                ),
            },
            expected_tag: "review_guide_content",
        },
        TagCase {
            label: "ReviewGuideRetryQueued",
            event: FrontendEvent::ReviewGuideRetryQueued {
                root_task_id: "task_1".to_owned(),
                attempt: ReviewGuideAttempt::builder()
                    .id("prga_1")
                    .series_id("prgs_1")
                    .comparison_id("prgc_1")
                    .request_epoch(2)
                    .status("queued")
                    .build(),
                already_requested: false,
            },
            expected_tag: "review_guide_retry_queued",
        },
        TagCase {
            label: "ReviewGuideGenerationRefused",
            event: FrontendEvent::ReviewGuideGenerationRefused {
                root_task_id: "task_1".to_owned(),
                reason: ReviewGuideIneligibleReason::DocOnly,
                message: "design tasks do not get review guides".to_owned(),
            },
            expected_tag: "review_guide_generation_refused",
        },
        TagCase {
            label: "MergeConfirmationRequired",
            event: FrontendEvent::MergeConfirmationRequired {
                work_item_id: "task_1".into(),
                revisions: vec![],
            },
            expected_tag: "merge_confirmation_required",
        },
        TagCase {
            label: "MergeWhenReadyAccepted",
            event: FrontendEvent::MergeWhenReadyAccepted {
                work_item_id: "task_1".into(),
                pr_url: "https://example.test/pr/42".into(),
                action: "merge_requested".into(),
            },
            expected_tag: "merge_when_ready_accepted",
        },
        TagCase {
            label: "NonBlockingReviewFindingsResult",
            event: FrontendEvent::NonBlockingReviewFindingsResult {
                work_item_id: "task_1".into(),
                chain_root_id: "task_1".into(),
                verdict_id: "rv_1".into(),
                head_sha: "abc1234".into(),
                pr_url: Some("https://example.test/pr/42".into()),
                routing_enabled: true,
                total_count: 1,
                routed_count: 0,
                remaining_count: 1,
                findings: vec![],
                destinations: vec![],
            },
            expected_tag: "non_blocking_review_findings_result",
        },
        TagCase {
            label: "NonBlockingReviewFindingsRouted",
            event: FrontendEvent::NonBlockingReviewFindingsRouted {
                work_item_id: "task_1".into(),
                chain_root_id: "task_1".into(),
                verdict_id: "rv_1".into(),
                head_sha: "abc1234".into(),
                action: crate::NonBlockingFindingRouteAction::FixInPr,
                routed_finding_ids: vec!["f1".into()],
                already_routed_finding_ids: vec![],
                destinations: vec![],
                summary: crate::NonBlockingReviewRoutingSummary::builder()
                    .verdict_id("rv_1")
                    .head_sha("abc1234")
                    .total_count(1)
                    .routed_count(1)
                    .remaining_count(0)
                    .build(),
            },
            expected_tag: "non_blocking_review_findings_routed",
        },
        TagCase {
            label: "NonBlockingReviewFindingsRoutingRejected",
            event: FrontendEvent::NonBlockingReviewFindingsRoutingRejected {
                work_item_id: "task_1".into(),
                verdict_id: "rv_1".into(),
                reason: crate::NonBlockingReviewRoutingRejectionReason::FeatureDisabled,
                message: "disabled".into(),
            },
            expected_tag: "non_blocking_review_findings_routing_rejected",
        },
        // --- Automations ---
        TagCase {
            label: "AutomationCreated",
            event: FrontendEvent::AutomationCreated {
                automation: automation(),
                open_task_count: None,
                last_run: None,
            },
            expected_tag: "automation_created",
        },
    ]
}

fn tag_cases_8() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "AutomationsList",
            event: FrontendEvent::AutomationsList {
                product_id: "prod_1".into(),
                automations: vec![],
                open_task_counts: std::collections::HashMap::new(),
                last_runs: std::collections::HashMap::new(),
            },
            expected_tag: "automations_list",
        },
        TagCase {
            label: "AutomationResult",
            event: FrontendEvent::AutomationResult {
                automation: automation(),
                open_task_count: None,
                last_run: None,
            },
            expected_tag: "automation_result",
        },
        TagCase {
            label: "AutomationUpdated",
            event: FrontendEvent::AutomationUpdated {
                automation: automation(),
                open_task_count: None,
                last_run: None,
            },
            expected_tag: "automation_updated",
        },
        TagCase {
            label: "AutomationDeleted",
            event: FrontendEvent::AutomationDeleted {
                automation_id: "aut_1".into(),
            },
            expected_tag: "automation_deleted",
        },
        TagCase {
            label: "AutomationOpenTaskCount",
            event: FrontendEvent::AutomationOpenTaskCount {
                automation_id: "aut_1".into(),
                count: 0,
            },
            expected_tag: "automation_open_task_count",
        },
        TagCase {
            label: "AutomationRunResult",
            event: FrontendEvent::AutomationRunResult { run: automation_run() },
            expected_tag: "automation_run_result",
        },
        // --- Editorial controls ---
        TagCase {
            label: "EditorialActionsList",
            event: FrontendEvent::EditorialActionsList {
                product_id: "prod_1".into(),
                actions: vec![],
            },
            expected_tag: "editorial_actions_list",
        },
        TagCase {
            label: "EditorialRulesEvaluated",
            event: FrontendEvent::EditorialRulesEvaluated {
                product_id: "prod_1".into(),
                decision: "allow".into(),
                findings: vec![],
                rewritten_body: None,
            },
            expected_tag: "editorial_rules_evaluated",
        },
        TagCase {
            label: "AutomationRunsList",
            event: FrontendEvent::AutomationRunsList {
                automation_id: "aut_1".into(),
                runs: vec![],
            },
            expected_tag: "automation_runs_list",
        },
        TagCase {
            label: "AutomationDedupSuppressionsList",
            event: FrontendEvent::AutomationDedupSuppressionsList {
                automation_id: "aut_1".into(),
                suppressions: vec![],
            },
            expected_tag: "automation_dedup_suppressions_list",
        },
        TagCase {
            label: "AutomationTasksList",
            event: FrontendEvent::AutomationTasksList {
                automation_id: "aut_1".into(),
                tasks: vec![],
            },
            expected_tag: "automation_tasks_list",
        },
        TagCase {
            label: "AutomationRunEnqueued",
            event: FrontendEvent::AutomationRunEnqueued {
                automation_id: "aut_1".into(),
            },
            expected_tag: "automation_run_enqueued",
        },
        TagCase {
            label: "AutomationStateResult",
            event: FrontendEvent::AutomationStateResult {
                paused: false,
                paused_since_epoch_s: None,
                reason: None,
            },
            expected_tag: "automation_state_result",
        },
        // --- Product decision records ---
        TagCase {
            label: "DecisionCreated",
            event: FrontendEvent::DecisionCreated { decision: decision() },
            expected_tag: "decision_created",
        },
        TagCase {
            label: "DecisionResult",
            event: FrontendEvent::DecisionResult { decision: decision() },
            expected_tag: "decision_result",
        },
        TagCase {
            label: "DecisionsList",
            event: FrontendEvent::DecisionsList {
                product_id: "prod_1".into(),
                decisions: vec![],
            },
            expected_tag: "decisions_list",
        },
        TagCase {
            label: "DecisionUpdated",
            event: FrontendEvent::DecisionUpdated { decision: decision() },
            expected_tag: "decision_updated",
        },
        // --- Ideas ---
        TagCase {
            label: "IdeaCreated",
            event: FrontendEvent::IdeaCreated { idea: idea() },
            expected_tag: "idea_created",
        },
        TagCase {
            label: "IdeaResult",
            event: FrontendEvent::IdeaResult { idea: idea() },
            expected_tag: "idea_result",
        },
        TagCase {
            label: "IdeasList",
            event: FrontendEvent::IdeasList {
                product_id: "prod_1".into(),
                ideas: vec![],
            },
            expected_tag: "ideas_list",
        },
        TagCase {
            label: "IdeaUpdated",
            event: FrontendEvent::IdeaUpdated { idea: idea() },
            expected_tag: "idea_updated",
        },
        TagCase {
            label: "IdeaDeleted",
            event: FrontendEvent::IdeaDeleted {
                idea_id: "idea_1".into(),
            },
            expected_tag: "idea_deleted",
        },
        TagCase {
            label: "IdeaGraduated",
            event: FrontendEvent::IdeaGraduated {
                idea: idea(),
                // None here exercises the tag/round-trip pin cheaply; the
                // boxed payload is pinned by the IdeaGraduatedWithChore case.
                chore: None,
                project: None,
            },
            expected_tag: "idea_graduated",
        },
        TagCase {
            label: "IdeaGraduated",
            event: FrontendEvent::IdeaGraduated {
                idea: idea(),
                chore: Some(Box::new(task())),
                project: None,
            },
            expected_tag: "idea_graduated",
        },
        TagCase {
            label: "DispatchConcurrencyResult",
            event: FrontendEvent::DispatchConcurrencyResult {
                limit: 8,
                max: 16,
                clamped_from: None,
            },
            expected_tag: "dispatch_concurrency_result",
        },
        TagCase {
            label: "DriverTrafficSplitResult",
            event: FrontendEvent::DriverTrafficSplitResult {
                split: DriverTrafficSplit::new(10, 60, 30, 0),
                routing: DriverEffectiveRouting::default(),
                levels: DriverTrafficLevelsStatus::default(),
            },
            expected_tag: "driver_traffic_split_result",
        },
        TagCase {
            label: "CodexSolPercentage",
            event: FrontendEvent::CodexSolPercentage { percentage: 50 },
            expected_tag: "codex_sol_percentage",
        },
        TagCase {
            label: "SolComparisonReport",
            event: FrontendEvent::SolComparisonReport {
                report: crate::SolComparisonReport {
                    arms: vec![],
                    notes: vec![],
                    excluded_not_applicable_reason: None,
                },
            },
            expected_tag: "sol_comparison_report",
        },
        TagCase {
            label: "ExperimentOutcomesReport",
            event: FrontendEvent::ExperimentOutcomesReport {
                report: crate::ExperimentOutcomesReport {
                    master_switch_on: true,
                    experiments: vec![],
                    outcomes: crate::ExperimentOutcomes::builder().build(),
                },
            },
            expected_tag: "experiment_outcomes_report",
        },
        TagCase {
            label: "DispatchFocusResult",
            event: FrontendEvent::DispatchFocusResult {
                focus: crate::DispatchFocusState {
                    active: false,
                    targets: vec![],
                    held_count: 0,
                    restore_error: None,
                },
            },
            expected_tag: "dispatch_focus_result",
        },
        TagCase {
            label: "DriverQuotaUsageResult",
            event: FrontendEvent::DriverQuotaUsageResult {
                snapshot: DriverQuotaSnapshot {
                    entries: vec![crate::DriverQuotaEntry {
                        driver: "agy".into(),
                        observed_at_epoch_s: 1000,
                        outcome: crate::DriverQuotaOutcome::Reading(crate::DriverQuotaReading::from_windows(
                            vec![
                                crate::DriverQuotaLimit::builder()
                                    .id("gemini-5h")
                                    .label("5h")
                                    .model_group("Gemini Models")
                                    .applies_to_dispatch(true)
                                    .used_percent(100.0)
                                    .window(crate::DriverQuotaWindow::from_minutes(300))
                                    .resets_at_epoch_s(2000)
                                    .source("agy --print /usage")
                                    .build(),
                            ],
                            0,
                        )),
                    }],
                    generated_at_epoch_s: Some(1000),
                    ..Default::default()
                },
            },
            expected_tag: "driver_quota_usage_result",
        },
        TagCase {
            label: "QuotaCalibrationResult",
            event: FrontendEvent::QuotaCalibrationResult {
                report: crate::QuotaCalibrationReport::builder()
                    .fitted_at_epoch_s(1000)
                    .stored(true)
                    .build(),
            },
            expected_tag: "quota_calibration_result",
        },
    ]
}

/// Compile-time guard that every `FrontendEvent` variant is represented in
/// [`tag_cases`]. This is a `match` with no wildcard arm: adding or renaming
/// a variant in `events.rs` breaks compilation here until a matching arm (and
/// a corresponding `tag_cases` row) is added. It is the compile-time signal
/// the module doc-comment promises — the antidote to a silent wire-break.
///
/// The function is never called; its body exists only to be type-checked.
#[allow(dead_code)]
fn every_variant_is_pinned(e: &FrontendEvent) {
    match e {
        FrontendEvent::CandidatesList { .. }
        | FrontendEvent::CandidateUpdated { .. }
        | FrontendEvent::CaptureJob { .. }
        | FrontendEvent::CaptureLocalFallbackAuthorized { .. }
        | FrontendEvent::CaptureRefused { .. }
        | FrontendEvent::CaptureResultChunk { .. }
        | FrontendEvent::CaptureSourceChunkAccepted { .. }
        | FrontendEvent::GatekeeperEvent { .. }
        | FrontendEvent::GatekeeperDigest { .. }
        | FrontendEvent::GatekeeperNotesWritten
        | FrontendEvent::GatekeeperPrFilePage { .. }
        | FrontendEvent::GatekeeperRejected { .. }
        | FrontendEvent::GatekeeperSupersededByOperator { .. }
        | FrontendEvent::CiJobLog { .. }
        | FrontendEvent::CiJobRetried { .. }
        | FrontendEvent::CriticalPriorityRequested { .. }
        | FrontendEvent::CriticalPriorityResolved { .. }
        | FrontendEvent::CriticalPriorityRequests { .. }
        | FrontendEvent::Hello { .. }
        | FrontendEvent::Subscribed { .. }
        | FrontendEvent::Unsubscribed { .. }
        | FrontendEvent::TopicEvent { .. }
        | FrontendEvent::ProductsList { .. }
        | FrontendEvent::ProjectsList { .. }
        | FrontendEvent::TasksList { .. }
        | FrontendEvent::ChoresList { .. }
        | FrontendEvent::RevisionsList { .. }
        | FrontendEvent::WorkRuntimePatch { .. }
        | FrontendEvent::BoardPopulationProgress { .. }
        | FrontendEvent::WorkTreeUpdate { .. }
        | FrontendEvent::WorkTree { .. }
        | FrontendEvent::WorkItemResult { .. }
        | FrontendEvent::WorkItemsByPrResult { .. }
        | FrontendEvent::WorkItemCreated { .. }
        | FrontendEvent::WorkItemsCreated { .. }
        | FrontendEvent::WorkItemUpdated { .. }
        | FrontendEvent::ProjectTasksReordered { .. }
        | FrontendEvent::ExecutionsList { .. }
        | FrontendEvent::ExecutionQueryResult { .. }
        | FrontendEvent::TaskRuntimeResult { .. }
        | FrontendEvent::ExecutionResult { .. }
        | FrontendEvent::ExecutionLaunchPrompt { .. }
        | FrontendEvent::ExecutionCreated { .. }
        | FrontendEvent::ExecutionRequested { .. }
        | FrontendEvent::DispatchAdmissionEvaluated { .. }
        | FrontendEvent::PrReviewTriggered { .. }
        | FrontendEvent::RunsList { .. }
        | FrontendEvent::RunResult { .. }
        | FrontendEvent::RunCreated { .. }
        | FrontendEvent::AttentionItemsList { .. }
        | FrontendEvent::AttentionItemResult { .. }
        | FrontendEvent::AttentionItemCreated { .. }
        | FrontendEvent::AttentionItemsForWorkItemList { .. }
        | FrontendEvent::AttentionItemUpdated { .. }
        | FrontendEvent::AttentionItemConverted { .. }
        | FrontendEvent::DeferredScopeAttentionsList { .. }
        | FrontendEvent::AttentionGroupsList { .. }
        | FrontendEvent::AttentionGroupResult { .. }
        | FrontendEvent::AttentionCreated { .. }
        | FrontendEvent::AttentionGroupUpdated { .. }
        | FrontendEvent::AttentionGroupActioned { .. }
        | FrontendEvent::AttentionMergesList { .. }
        | FrontendEvent::AttentionReport { .. }
        | FrontendEvent::WorkItemDeleted { .. }
        | FrontendEvent::WorkItemRestored { .. }
        | FrontendEvent::WorkError { .. }
        | FrontendEvent::DependencyCycleRejected { .. }
        | FrontendEvent::WorkItemRefused { .. }
        | FrontendEvent::WorkItemDuplicateBlocked { .. }
        | FrontendEvent::Error { .. }
        | FrontendEvent::AppSessionRegistered
        | FrontendEvent::EnginePoolConfig { .. }
        | FrontendEvent::ProbeQueued { .. }
        | FrontendEvent::ProbeDelivered { .. }
        | FrontendEvent::ProbeReplied { .. }
        | FrontendEvent::ProbeDeliveryEscalated { .. }
        | FrontendEvent::RunStopped { .. }
        | FrontendEvent::RunHeld { .. }
        | FrontendEvent::RunHoldReleased { .. }
        | FrontendEvent::WorkerPaneFocused { .. }
        | FrontendEvent::WorkerInputSent { .. }
        | FrontendEvent::WorkerPaneInterrupted { .. }
        | FrontendEvent::EngineRequest { .. }
        | FrontendEvent::WorkerLiveStatesDelta { .. }
        | FrontendEvent::WorkerLiveStatesList { .. }
        | FrontendEvent::TmuxWorkerStatusesList { .. }
        | FrontendEvent::ExecutionCancelled { .. }
        | FrontendEvent::RunReaped { .. }
        | FrontendEvent::PredecessorCleared { .. }
        | FrontendEvent::PaneRetired { .. }
        | FrontendEvent::HostedPaneStatusList { .. }
        | FrontendEvent::RunTranscriptTail { .. }
        | FrontendEvent::WorkerConversation { .. }
        | FrontendEvent::ExecutionTranscriptResult { .. }
        | FrontendEvent::ExecutionTranscriptUnavailable { .. }
        | FrontendEvent::WorkspacePoolSummaryResult { .. }
        | FrontendEvent::WorkerPoolSummaryResult { .. }
        | FrontendEvent::DependencyAdded { .. }
        | FrontendEvent::DependencyRemoved { .. }
        | FrontendEvent::DependencyList { .. }
        | FrontendEvent::DependencyDetail { .. }
        | FrontendEvent::LiveStatusEnabledSet { .. }
        | FrontendEvent::LiveStatusDisabledSlotsList { .. }
        | FrontendEvent::LiveStatusDebugReportEvent { .. }
        | FrontendEvent::ProjectDesignDocResolved { .. }
        | FrontendEvent::ExecutionLabelsResolved { .. }
        | FrontendEvent::ProductDesignDocsList { .. }
        | FrontendEvent::ProductDesignDocContent { .. }
        | FrontendEvent::ConflictResolutionMarkedFailed { .. }
        | FrontendEvent::CiRemediationClassified { .. }
        | FrontendEvent::CiRemediationMarkedFailed { .. }
        | FrontendEvent::CiRemediationRetriggered { .. }
        | FrontendEvent::CiRemediationSucceededViaRebase { .. }
        | FrontendEvent::CiRemediationSucceededViaRebaseRejected { .. }
        | FrontendEvent::CiRemediationNoopValidated { .. }
        | FrontendEvent::CiRemediationNoopRejected { .. }
        | FrontendEvent::ConflictResolutionsList { .. }
        | FrontendEvent::ConflictHotspots { .. }
        | FrontendEvent::ConflictResolution { .. }
        | FrontendEvent::ConflictResolutionRetried { .. }
        | FrontendEvent::ConflictResolutionMarkedAbandoned { .. }
        | FrontendEvent::ConflictResolutionStarted { .. }
        | FrontendEvent::ConflictResolutionSucceeded { .. }
        | FrontendEvent::ConflictResolutionFailed { .. }
        | FrontendEvent::ConflictResolutionAbandoned { .. }
        | FrontendEvent::StackProposalOffered { .. }
        | FrontendEvent::CiRemediationStarted { .. }
        | FrontendEvent::CiRemediationSucceeded { .. }
        | FrontendEvent::CiFailureCleared { .. }
        | FrontendEvent::CiRemediationFailed { .. }
        | FrontendEvent::CiRemediationAbandoned { .. }
        | FrontendEvent::CiRemediationExhausted { .. }
        | FrontendEvent::CiRemediationFlakyRetriggered { .. }
        | FrontendEvent::CiNeverStartsAlert { .. }
        | FrontendEvent::EffortAuditReport { .. }
        | FrontendEvent::EffortEscalationRecorded { .. }
        | FrontendEvent::StuckReport { .. }
        | FrontendEvent::FindingDispositionReport { .. }
        | FrontendEvent::MergeClickHistory { .. }
        | FrontendEvent::WorkItemCostReport { .. }
        | FrontendEvent::WorkItemHistory { .. }
        | FrontendEvent::DoneHistoryPage { .. }
        | FrontendEvent::WorkRepositoryUrls { .. }
        | FrontendEvent::CostWindowReport { .. }
        | FrontendEvent::TopCostConsumers { .. }
        | FrontendEvent::TokenUsageRows { .. }
        | FrontendEvent::TokenUsageSeries { .. }
        | FrontendEvent::TokenUsageStageBreakdown { .. }
        | FrontendEvent::RunHistory { .. }
        | FrontendEvent::ReviewYieldReport { .. }
        | FrontendEvent::PlannerRunsList { .. }
        | FrontendEvent::PlanProjectResult { .. }
        | FrontendEvent::ReleaseProjectResult { .. }
        | FrontendEvent::ResearchWorkspaceResult { .. }
        | FrontendEvent::ProjectPostmortemResult { .. }
        | FrontendEvent::WorkerGatewayResult { .. }
        | FrontendEvent::ProposalSubmitted { .. }
        | FrontendEvent::ProposalRejected { .. }
        | FrontendEvent::ProposalsList { .. }
        | FrontendEvent::WorkerContextResult { .. }
        | FrontendEvent::PrStatusResult { .. }
        | FrontendEvent::PrChecksResult { .. }
        | FrontendEvent::PrDiffResult { .. }
        | FrontendEvent::PrFileContentsResult { .. }
        | FrontendEvent::PrBodyResult { .. }
        | FrontendEvent::ConflictRulesResult { .. }
        | FrontendEvent::CoordinatorChatResult { .. }
        | FrontendEvent::CoordinatorConversationResult { .. }
        | FrontendEvent::CoordinatorHandoffResult { .. }
        | FrontendEvent::CoordinatorHandoffSet { .. }
        | FrontendEvent::CoordinatorHandoffConflict { .. }
        | FrontendEvent::CoordinatorResetRequestStatus { .. }
        | FrontendEvent::CoordinatorThreadsResult { .. }
        | FrontendEvent::CoordinatorGuidanceList { .. }
        | FrontendEvent::WorkerTierDenied { .. }
        | FrontendEvent::UnpopulateProjectResult { .. }
        | FrontendEvent::FeatureFlagsList { .. }
        | FrontendEvent::FeatureFlagCleanup { .. }
        | FrontendEvent::FeatureFlagSet { .. }
        | FrontendEvent::EngineVersionResult { .. }
        | FrontendEvent::EngineHealthResult { .. }
        | FrontendEvent::ConditionsResult { .. }
        | FrontendEvent::SettingsList { .. }
        | FrontendEvent::SettingSet { .. }
        | FrontendEvent::OffsiteBackupSettings { .. }
        | FrontendEvent::HostsList { .. }
        | FrontendEvent::HostResult { .. }
        | FrontendEvent::HostUpdated { .. }
        | FrontendEvent::HostRemoved { .. }
        | FrontendEvent::MetricsShowLiveResult { .. }
        | FrontendEvent::MetricsListLiveResult { .. }
        | FrontendEvent::MetricsResetDone { .. }
        | FrontendEvent::PrReconcilersKicked { .. }
        | FrontendEvent::DispatchConcurrencyResult { .. }
        | FrontendEvent::DispatchFocusResult { .. }
        | FrontendEvent::DriverTrafficSplitResult { .. }
        | FrontendEvent::CodexSolPercentage { .. }
        | FrontendEvent::SolComparisonReport { .. }
        | FrontendEvent::ExperimentOutcomesReport { .. }
        | FrontendEvent::DriverQuotaUsageResult { .. }
        | FrontendEvent::QuotaCalibrationResult { .. }
        | FrontendEvent::DispatchStateResult { .. }
        | FrontendEvent::ExternalTrackerSyncStarted { .. }
        | FrontendEvent::CiRemediationsList { .. }
        | FrontendEvent::CiRemediation { .. }
        | FrontendEvent::CiRemediationRetryDone { .. }
        | FrontendEvent::CiFixAttemptGranted { .. }
        | FrontendEvent::CiRemediationMarkedAbandoned { .. }
        | FrontendEvent::CiBudget { .. }
        | FrontendEvent::CiBudgetUpdated { .. }
        | FrontendEvent::EngineAttemptsList { .. }
        | FrontendEvent::WorkItemRevealed { .. }
        | FrontendEvent::WorkItemRevealAmbiguous { .. }
        | FrontendEvent::DocumentOpened { .. }
        | FrontendEvent::ShutdownAccepted
        | FrontendEvent::CoordinatorRecreated
        | FrontendEvent::ShutdownRejected { .. }
        | FrontendEvent::GitHubAuthState { .. }
        | FrontendEvent::TrunkStatus { .. }
        | FrontendEvent::CommentResult { .. }
        | FrontendEvent::CommentsGetResult { .. }
        | FrontendEvent::CommentsList { .. }
        | FrontendEvent::CommentsBannerState { .. }
        | FrontendEvent::CommentsResolved { .. }
        | FrontendEvent::CommentsReviseDocResult { .. }
        | FrontendEvent::AnswerAgentRunsList { .. }
        | FrontendEvent::ReviewDriversResult { .. }
        | FrontendEvent::ReviewGuideSummary { .. }
        | FrontendEvent::ReviewGuideContent { .. }
        | FrontendEvent::ReviewGuideRetryQueued { .. }
        | FrontendEvent::ReviewGuideGenerationRefused { .. }
        | FrontendEvent::ReviewTerminalReady { .. }
        | FrontendEvent::ReviewTerminalProgress { .. }
        | FrontendEvent::LiveWorkspaceTerminalReady { .. }
        | FrontendEvent::MergeConfirmationRequired { .. }
        | FrontendEvent::MergeWhenReadyAccepted { .. }
        | FrontendEvent::NonBlockingReviewFindingsResult { .. }
        | FrontendEvent::NonBlockingReviewFindingsRouted { .. }
        | FrontendEvent::NonBlockingReviewFindingsRoutingRejected { .. }
        | FrontendEvent::AutomationCreated { .. }
        | FrontendEvent::AutomationsList { .. }
        | FrontendEvent::AutomationResult { .. }
        | FrontendEvent::AutomationUpdated { .. }
        | FrontendEvent::AutomationDeleted { .. }
        | FrontendEvent::AutomationOpenTaskCount { .. }
        | FrontendEvent::AutomationRunResult { .. }
        | FrontendEvent::EditorialActionsList { .. }
        | FrontendEvent::EditorialRulesEvaluated { .. }
        | FrontendEvent::AutomationRunsList { .. }
        | FrontendEvent::AutomationDedupSuppressionsList { .. }
        | FrontendEvent::AutomationTasksList { .. }
        | FrontendEvent::AutomationRunEnqueued { .. }
        | FrontendEvent::AutomationStateResult { .. }
        | FrontendEvent::DecisionCreated { .. }
        | FrontendEvent::DecisionResult { .. }
        | FrontendEvent::DecisionsList { .. }
        | FrontendEvent::DecisionUpdated { .. }
        | FrontendEvent::IdeaCreated { .. }
        | FrontendEvent::IdeaResult { .. }
        | FrontendEvent::IdeasList { .. }
        | FrontendEvent::IdeaUpdated { .. }
        | FrontendEvent::IdeaDeleted { .. }
        | FrontendEvent::IdeaGraduated { .. }
        | FrontendEvent::ProbeRefused { .. }
        | FrontendEvent::ProbeStatusResult { .. }
        | FrontendEvent::SelectedProductResult { .. }
        | FrontendEvent::SelectedProductReported { .. }
        | FrontendEvent::AttachmentStored { .. }
        | FrontendEvent::AttachmentsList { .. }
        | FrontendEvent::OperatorDecisionSnapshot { .. }
        | FrontendEvent::OperatorQuestionsList { .. }
        | FrontendEvent::TaskFieldAuditList { .. }
        | FrontendEvent::OperatorQuestionError { .. } => {}
    }
}

#[test]
fn variants_serialize_under_their_snake_case_type_tag() {
    for case in tag_cases() {
        assert_eq!(case.event.variant_label(), case.label);
        let v = serde_json::to_value(&case.event).unwrap();
        assert_eq!(
            v["type"], case.expected_tag,
            "{} must serialize with type={:?}, got {v}",
            case.label, case.expected_tag
        );
    }
}

#[test]
fn variants_round_trip_structurally() {
    // Serialize → deserialize → re-serialize and compare the two JSON
    // values. Structural equality across the round-trip proves the
    // deserializer accepts exactly what the serializer emits — the
    // property the frontends depend on.
    for case in tag_cases() {
        let json = serde_json::to_string(&case.event).unwrap();
        let parsed: FrontendEvent = serde_json::from_str(&json).unwrap_or_else(|e| {
            panic!("{} failed to deserialize from {json}: {e}", case.label);
        });
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(&case.event).unwrap(),
            "{} did not survive a serde round-trip structurally",
            case.label
        );
    }
}

#[test]
fn grant_ci_fix_attempt_request_inlines_fields() {
    let req = FrontendRequest::GrantCiFixAttempt(crate::GrantCiFixAttempt {
        work_item_id: "task_1".into(),
    });
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["type"], "grant_ci_fix_attempt");
    assert_eq!(v["work_item_id"], "task_1");
    assert!(v.get("note").is_none());
    assert!(v.get("GrantCiFixAttempt").is_none());

    let omitted: FrontendRequest =
        serde_json::from_str(r#"{"type":"grant_ci_fix_attempt","work_item_id":"task_1"}"#).unwrap();
    match omitted {
        FrontendRequest::GrantCiFixAttempt(grant) => {
            assert_eq!(grant.work_item_id, "task_1");
        }
        other => panic!("expected GrantCiFixAttempt, got {other:?}"),
    }
}

#[test]
fn ci_stalled_condition_round_trips_over_conditions_result_wire() {
    let event = FrontendEvent::ConditionsResult {
        enabled: true,
        conditions: vec![
            crate::EngineCondition::builder()
                .kind(crate::ConditionKind::CiStalled)
                .scope(crate::ConditionScope::Queue("ci".into()))
                .since_epoch_s(1_796_590_000)
                .last_seen_epoch_s(1_796_591_800)
                .evidence(
                    "3 open PR(s) waiting on required CI checks with no check or job state change since 2026-12-14T23:00:00Z (spinyfin/mono#101, spinyfin/mono#102, spinyfin/mono#103)",
                )
                .recommended_handling(
                    "Inspect CI provider/runner status; condition clears automatically when any check moves.",
                )
                .build(),
        ],
    };
    let encoded = serde_json::to_value(&event).unwrap();
    assert_eq!(encoded["type"], "conditions_result");
    assert_eq!(encoded["enabled"], true);
    assert_eq!(encoded["conditions"][0]["kind"], "ci_stalled");
    assert_eq!(encoded["conditions"][0]["scope"]["kind"], "queue");
    assert_eq!(encoded["conditions"][0]["scope"]["target"], "ci");
    assert_eq!(encoded["conditions"][0]["since_epoch_s"], 1_796_590_000);
    assert_eq!(encoded["conditions"][0]["last_seen_epoch_s"], 1_796_591_800);
    assert_eq!(crate::ConditionKind::CiStalled.as_str(), "ci_stalled");
    assert_eq!(crate::ConditionKind::CiStalled.to_string(), "ci_stalled");

    let decoded: FrontendEvent = serde_json::from_value(encoded).unwrap();
    match decoded {
        FrontendEvent::ConditionsResult { enabled, conditions } => {
            assert!(enabled);
            assert_eq!(conditions.len(), 1);
            assert_eq!(conditions[0].kind, crate::ConditionKind::CiStalled);
            assert_eq!(conditions[0].scope, crate::ConditionScope::Queue("ci".into()));
            assert_eq!(conditions[0].since_epoch_s, 1_796_590_000);
            assert_eq!(conditions[0].last_seen_epoch_s, 1_796_591_800);
        }
        other => panic!("expected ConditionsResult, got {other:?}"),
    }
}

#[test]
fn driver_throttling_storm_condition_round_trips_over_conditions_result_wire() {
    let event = FrontendEvent::ConditionsResult {
        enabled: true,
        conditions: vec![
            crate::EngineCondition::builder()
                .kind(crate::ConditionKind::DriverThrottlingStorm)
                .scope(crate::ConditionScope::Driver(crate::DRIVER_SLUG_BEDROCK.into()))
                .since_epoch_s(1_796_590_000)
                .last_seen_epoch_s(1_796_590_090)
                .evidence("a request hit 6 consecutive HTTP 429s")
                .recommended_handling("Let retries run; do not cancel workers.")
                .build(),
        ],
    };
    let encoded = serde_json::to_value(&event).unwrap();
    assert_eq!(encoded["conditions"][0]["kind"], "driver_throttling_storm");
    assert_eq!(encoded["conditions"][0]["scope"]["kind"], "driver");
    assert_eq!(encoded["conditions"][0]["scope"]["target"], crate::DRIVER_SLUG_BEDROCK);
    let decoded: FrontendEvent = serde_json::from_value(encoded).unwrap();
    match decoded {
        FrontendEvent::ConditionsResult { conditions, .. } => {
            assert_eq!(conditions[0].kind, crate::ConditionKind::DriverThrottlingStorm);
        }
        other => panic!("expected ConditionsResult, got {other:?}"),
    }
}

#[path = "frontend_event_field_tests.rs"]
mod field_tests;

fn candidate_details() -> crate::CandidateDetails {
    crate::CandidateDetails {
        candidate: crate::CandidateTask::builder()
            .id("cand_one")
            .product_id("prod_one")
            .name("Repair parser")
            .description("Keep final record")
            .rationale("Reproduced data loss")
            .state("kept")
            .created_at("100")
            .updated_at("200")
            .build(),
        age_seconds: 100,
        origins: vec![
            crate::CandidateOrigin::builder()
                .source_key("proposal_one")
                .work_item_id("task_one")
                .chain_root_id("task_one")
                .rationale("Record missing")
                .created_at("100")
                .build(),
        ],
    }
}
