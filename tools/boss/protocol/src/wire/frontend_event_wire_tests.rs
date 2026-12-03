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

use super::*;
// Enum discriminants and inputs used only by these fixtures are not part of
// the `wire` module's import set — bring them in explicitly from the crate root.
use crate::{
    AttachmentMediaType, AutomationTrigger, BoardRefusalAction, BoardRefusalCode, COORDINATOR_GUIDANCE_PATH,
    CoordinatorGuidanceState, CoordinatorHandoffAuthorizationDelivery, Decision, DecisionKind, DecisionStatus,
    DesignDocEntry, DesignDocTree, DispatchAdmissionBlocker, DispatchPauseSnapshot, EffortLevel, ExecutionKind,
    ExecutionStatus, ListHostedPanesInput, ProjectDesignDocState, ProposalFieldError, TaskKind, TaskStatus,
    WorkerTierDenialReason,
};

/// One representative event paired with the exact `"type"` tag it must
/// serialize under. The label is only for failure messages.
struct TagCase {
    label: &'static str,
    event: FrontendEvent,
    expected_tag: &'static str,
}

// --- Representative fixtures for the payload-carrying variants ------------
//
// Every variant that embeds a domain struct gets a minimal, valid instance
// here so `tag_cases` stays one-line-per-variant. Values are only as rich as
// the wire test needs — a real id string, a real enum discriminant — never a
// full realistic row.

fn coordinator_handoff() -> CoordinatorHandoffView {
    CoordinatorHandoffView::builder()
        .age_secs(240)
        .body("- greyarea is shut down")
        .writer_spawn_token("token-a")
        .written_at(1747000000)
        .written_at_iso8601("2025-05-11T22:26:40Z")
        .written_by_current_session(true)
        .build()
}

fn product() -> Product {
    Product::builder()
        .id("prod_1")
        .created_at("1747000000")
        .description("A product")
        .name("Widgets")
        .slug("widgets")
        .status("active")
        .updated_at("1747000000")
        .build()
}

fn task() -> Task {
    Task::builder()
        .id("task_1")
        .product_id("prod_1")
        .created_at("1747000000")
        .description("Do a thing")
        .kind(TaskKind::Task)
        .name("A task")
        .status(TaskStatus::Todo)
        .updated_at("1747000000")
        .build()
}

fn worker_proposal() -> WorkerProposal {
    WorkerProposal::builder()
        .id("prp_1")
        .execution_id("exec_1")
        .created_at("1747000000")
        .idempotency_key("auto:blocked:abc")
        .kind(ProposalKind::Blocked)
        .payload_json(r#"{"reason":"stuck"}"#)
        .work_item_id("task_1")
        .build()
}

fn work_attachment() -> WorkAttachment {
    WorkAttachment::builder()
        .id("atc_1")
        .execution_id("exec_1")
        .work_item_id("task_1")
        .caption("after the fix")
        .content_digest("aa00")
        .created_at("1747000000")
        .media_type(AttachmentMediaType::Png)
        .pixel_width(800)
        .pixel_height(600)
        .size_bytes(4096)
        .source_name("after.png")
        .build()
}

fn worker_context_bundle() -> WorkerContextBundle {
    WorkerContextBundle {
        task: task(),
        project: None,
        product: product(),
        sibling_tasks: vec![],
        own_dependencies: WorkItemDependencyDetail {
            work_item_id: "task_1".into(),
            dependents: vec![],
            prerequisites: vec![],
        },
        attention_groups: vec![],
        proposals: vec![worker_proposal()],
    }
}

fn work_execution() -> WorkExecution {
    WorkExecution::builder()
        .id("exec_1")
        .work_item_id("task_1")
        .kind(ExecutionKind::ChoreImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@example.com:foo.git")
        .created_at("1747000000")
        .build()
}

fn work_run() -> WorkRun {
    WorkRun::builder()
        .id("run_1")
        .agent_id("agent_1")
        .execution_id("exec_1")
        .created_at("1747000000")
        .status("running")
        .build()
}

fn task_runtime() -> TaskRuntime {
    TaskRuntime::builder().work_item_id("task_1").build()
}

fn attention_item() -> WorkAttentionItem {
    WorkAttentionItem::builder()
        .id("wai_1")
        .body_markdown("Something needs attention")
        .created_at("1747000000")
        .kind("failure")
        .status("open")
        .title("A failure")
        .build()
}

fn attention() -> Attention {
    Attention::builder()
        .id("att_1")
        .group_id("atg_1")
        .ordinal(1)
        .created_at("1747000000")
        .build()
}

fn attention_group() -> AttentionGroup {
    AttentionGroup::builder()
        .id("atg_1")
        .product_id("prod_1")
        .created_at("1747000000")
        .grouping_key("question|proj_1|doc:foo.md")
        .kind("question")
        .source_kind("design_doc")
        .build()
}

fn dependency() -> WorkItemDependency {
    WorkItemDependency {
        dependent_id: "task_2".into(),
        prerequisite_id: "task_1".into(),
        created_at: "1747000000".into(),
        relation: "blocks".into(),
    }
}

fn conflict_resolution() -> ConflictResolution {
    ConflictResolution::builder()
        .id("crz_1")
        .product_id("prod_1")
        .work_item_id("task_1")
        .base_branch("main")
        .created_at("1747000000")
        .head_branch("boss/exec_1")
        .pr_number(42)
        .pr_url("https://example.test/pr/42")
        .status("pending")
        .build()
}

fn ci_remediation() -> CiRemediation {
    CiRemediation::builder()
        .id("cir_1")
        .product_id("prod_1")
        .work_item_id("task_1")
        .attempt_kind("fix")
        .consumes_budget(1)
        .created_at("1747000000")
        .failed_checks("[]")
        .head_branch("boss/exec_1")
        .head_sha_at_trigger("abc123")
        .pr_number(42)
        .pr_url("https://example.test/pr/42")
        .status("pending")
        .build()
}

fn ci_budget() -> CiBudgetSnapshot {
    CiBudgetSnapshot::builder()
        .work_item_id("task_1")
        .effective(3)
        .product_default(3)
        .used(0)
        .build()
}

fn conflict_hotspot_report() -> ConflictHotspotReport {
    ConflictHotspotReport {
        product_id: "prod_1".into(),
        total_events: 0,
        file_frequency: vec![],
        file_pair_frequency: vec![],
        class_counts: vec![],
    }
}

fn host_snapshot() -> HostSnapshot {
    HostSnapshot::builder()
        .id("local")
        .pool_size(4)
        .enabled(true)
        .consecutive_failures(0)
        .created_at("1747000000")
        .capabilities(vec![])
        .build()
}

fn work_comment() -> WorkComment {
    WorkComment::builder()
        .id("cmt_1")
        .artifact_id("task_1")
        .anchor(CommentAnchor::default())
        .artifact_kind("work_item")
        .author("user:test@example.com")
        .body("A comment")
        .created_at("1747000000")
        .doc_version("v1")
        .updated_at("1747000000")
        .build()
}

fn automation() -> Automation {
    Automation::builder()
        .id("aut_1")
        .product_id("prod_1")
        .created_at("1747000000")
        .name("Nightly triage")
        .standing_instruction("Look for stale PRs")
        .trigger(AutomationTrigger::Schedule {
            cron: "0 9 * * *".into(),
            timezone: "America/Los_Angeles".into(),
        })
        .updated_at("1747000000")
        .build()
}

fn decision() -> Decision {
    Decision::builder()
        .id("dec_1")
        .product_id("prod_1")
        .body("We considered and declined this approach.")
        .created_at("1747000000")
        .created_by("human")
        .kind(DecisionKind::Wontfix)
        .status(DecisionStatus::Active)
        .title("No checkleft all-gating for now")
        .updated_at("1747000000")
        .build()
}

fn idea() -> Idea {
    Idea::builder()
        .id("idea_1")
        .product_id("prod_1")
        .body("# Draft\n\nSome markdown.")
        .created_at("1747000000")
        .name("A draft idea")
        .status(crate::IdeaStatus::Draft)
        .updated_at("1747000000")
        .build()
}

fn automation_run() -> AutomationRun {
    AutomationRun::builder()
        .id("aur_1")
        .automation_id("aut_1")
        .outcome("produced_task")
        .scheduled_for("1747000000")
        .started_at("1747000000")
        .build()
}

fn live_status_debug_report() -> crate::LiveStatusDebugReport {
    crate::LiveStatusDebugReport {
        engine_version: "1.0.4-dev-abc123".into(),
        engine_build_sha: "abc123".into(),
        engine_build_dirty: false,
        engine_build_time: "2026-01-01T00:00:00Z".into(),
        engine_binary_fingerprint: "def456".into(),
        engine_process_started_at: "2026-01-01T00:00:00Z".into(),
        anthropic_api_key_present: true,
        tracked_slot_count: 0,
        disabled_slot_count: 0,
        review_guide_reenqueue: None,
        dispatcher_stats: crate::DispatcherStatsReport::default(),
        slots: vec![],
    }
}

fn effort_audit_report() -> crate::EffortAuditReport {
    crate::EffortAuditReport::builder()
        .product_id("prod_1")
        .generated_at("1747000000")
        .product_slug("widgets")
        .rows(vec![])
        .total_chores(0)
        .total_escalations(0)
        .under_class_threshold(0.5)
        .build()
}

fn effort_escalation() -> crate::EffortEscalation {
    crate::EffortEscalation::builder()
        .id("esc_1")
        .product_id("prod_1")
        .work_item_id("task_1")
        .created_at("1747000000")
        .markers(vec!["rename".to_string()])
        .new_level(EffortLevel::Large)
        .original_level(EffortLevel::Small)
        .build()
}

fn cost_measurement() -> crate::CostMeasurement {
    crate::CostMeasurement::builder()
        .agent_active_ms(0)
        .cache_creation_tokens(0)
        .cache_read_tokens(0)
        .estimated_usd_partial(false)
        .input_tokens(100)
        .output_tokens(50)
        .runs_measured(1)
        .runs_total(1)
        .runs_unmeasured(0)
        .runs_zero(0)
        .total_tokens(150)
        .build()
}

fn task_cost_report() -> crate::TaskCostReport {
    crate::TaskCostReport::builder()
        .work_item_id("task_1")
        .by_execution(vec![])
        .generated_at_epoch_s(1_747_000_000)
        .name("Fix cursor flicker")
        .overall(cost_measurement())
        .pricing_gaps(vec![])
        .build()
}

fn window_cost_report() -> crate::WindowCostReport {
    crate::WindowCostReport::builder()
        .by_effort_level(vec![])
        .by_kind(vec![])
        .by_model(vec![])
        .by_reasoning(vec![])
        .capture_start_epoch_s(1_785_144_180)
        .generated_at_epoch_s(1_747_000_000)
        .overall(cost_measurement())
        .pricing_gaps(vec![])
        .since_epoch_s(1_746_000_000)
        .spans_capture_boundary(false)
        .until_epoch_s(1_747_000_000)
        .build()
}

fn top_cost_report() -> crate::TopCostReport {
    crate::TopCostReport::builder()
        .rows(vec![])
        .excluded_unmeasured_count(1)
        .unmeasured_coordinator(vec![
            crate::CostUnmeasuredCoordinatorRow::builder()
                .execution_id("coord_sess_abcd1234")
                .label("Coordinator session abcd1234")
                .status("active")
                .reason("Coordinator transcript not found")
                .build(),
        ])
        .generated_at_epoch_s(1_747_000_000)
        .limit(10)
        .pricing_gaps(vec![])
        .since_epoch_s(1_746_000_000)
        .truncated(false)
        .until_epoch_s(1_747_000_000)
        .build()
}

fn token_usage_rows_report() -> crate::TokenUsageRowsReport {
    crate::TokenUsageRowsReport::builder()
        .capture_start_epoch_s(1_785_144_180)
        .coverage(
            crate::UsageCoverage::builder()
                .runs_complete(0)
                .runs_partial(0)
                .runs_total(0)
                .runs_unmeasured(0)
                .runs_zero(0)
                .build(),
        )
        .generated_at_epoch_s(1_747_000_000)
        .overall(cost_measurement())
        .run_cap(20_000)
        .since_epoch_s(1_746_000_000)
        .spans_capture_boundary(false)
        .truncated(false)
        .until_epoch_s(1_747_000_000)
        .build()
}

fn token_usage_series_report() -> crate::TokenUsageSeriesReport {
    crate::TokenUsageSeriesReport::builder()
        .bucket_secs(86_400)
        .bucket_width(crate::UsageBucketWidth::Day)
        .capture_start_epoch_s(1_785_144_180)
        .coverage(crate::UsageSeriesCoverage::builder().build())
        .generated_at_epoch_s(1_747_000_000)
        .since_epoch_s(1_746_000_000)
        .spans_capture_boundary(false)
        .until_epoch_s(1_747_000_000)
        .groups(vec!["(all)".into()])
        .build()
}

/// Every `FrontendEvent` variant paired with the exact `"type"` tag it
/// must serialize under. Ordered to match the declaration order in
/// [`events.rs`](super::events) so a reviewer can diff the two side by
/// side. The compile-time exhaustiveness guard `every_variant_is_pinned`
/// forces a new variant to be represented here.
fn tag_cases() -> Vec<TagCase> {
    vec![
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
            label: "WorkerLiveStatesList",
            event: FrontendEvent::WorkerLiveStatesList {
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
        // --- Planner / project lifecycle ---
        TagCase {
            label: "PlannerRunsList",
            event: FrontendEvent::PlannerRunsList {
                project_id: "proj_1".into(),
                runs: vec![],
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
            label: "CoordinatorChatResult",
            event: FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning {
                    reason: "the chat backend is not running".into(),
                },
            },
            expected_tag: "coordinator_chat_result",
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
                },
            },
            expected_tag: "engine_health_result",
        },
        TagCase {
            label: "SettingsList",
            event: FrontendEvent::SettingsList { settings: vec![] },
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
        FrontendEvent::CriticalPriorityRequested { .. }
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
        | FrontendEvent::TaskRuntimeResult { .. }
        | FrontendEvent::ExecutionResult { .. }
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
        | FrontendEvent::WorkerLiveStatesList { .. }
        | FrontendEvent::TmuxWorkerStatusesList { .. }
        | FrontendEvent::ExecutionCancelled { .. }
        | FrontendEvent::RunReaped { .. }
        | FrontendEvent::PaneRetired { .. }
        | FrontendEvent::HostedPaneStatusList { .. }
        | FrontendEvent::RunTranscriptTail { .. }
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
        | FrontendEvent::WorkItemCostReport { .. }
        | FrontendEvent::CostWindowReport { .. }
        | FrontendEvent::TopCostConsumers { .. }
        | FrontendEvent::TokenUsageRows { .. }
        | FrontendEvent::TokenUsageSeries { .. }
        | FrontendEvent::PlannerRunsList { .. }
        | FrontendEvent::PlanProjectResult { .. }
        | FrontendEvent::ReleaseProjectResult { .. }
        | FrontendEvent::ProjectPostmortemResult { .. }
        | FrontendEvent::WorkerGatewayResult { .. }
        | FrontendEvent::ProposalSubmitted { .. }
        | FrontendEvent::ProposalRejected { .. }
        | FrontendEvent::ProposalsList { .. }
        | FrontendEvent::WorkerContextResult { .. }
        | FrontendEvent::PrStatusResult { .. }
        | FrontendEvent::PrBodyResult { .. }
        | FrontendEvent::CoordinatorChatResult { .. }
        | FrontendEvent::CoordinatorHandoffResult { .. }
        | FrontendEvent::CoordinatorHandoffSet { .. }
        | FrontendEvent::CoordinatorResetRequestStatus { .. }
        | FrontendEvent::CoordinatorGuidanceList { .. }
        | FrontendEvent::WorkerTierDenied { .. }
        | FrontendEvent::UnpopulateProjectResult { .. }
        | FrontendEvent::FeatureFlagsList { .. }
        | FrontendEvent::FeatureFlagSet { .. }
        | FrontendEvent::EngineVersionResult { .. }
        | FrontendEvent::EngineHealthResult { .. }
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
        | FrontendEvent::DispatchStateResult { .. }
        | FrontendEvent::ExternalTrackerSyncStarted { .. }
        | FrontendEvent::CiRemediationsList { .. }
        | FrontendEvent::CiRemediation { .. }
        | FrontendEvent::CiRemediationRetryDone { .. }
        | FrontendEvent::CiRemediationMarkedAbandoned { .. }
        | FrontendEvent::CiBudget { .. }
        | FrontendEvent::CiBudgetUpdated { .. }
        | FrontendEvent::EngineAttemptsList { .. }
        | FrontendEvent::WorkItemRevealed { .. }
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
        | FrontendEvent::ReviewTerminalReady { .. }
        | FrontendEvent::LiveWorkspaceTerminalReady { .. }
        | FrontendEvent::MergeConfirmationRequired { .. }
        | FrontendEvent::MergeWhenReadyAccepted { .. }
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

// --- Field-name grammar ----------------------------------------------------

#[test]
fn hello_pins_session_id_field() {
    let v = serde_json::to_value(FrontendEvent::Hello {
        session_id: "sess_1".into(),
    })
    .unwrap();
    assert_eq!(v["type"], "hello");
    assert_eq!(v["session_id"], "sess_1");
}

/// The macOS app hand-decodes the nested split object, so its four share
/// keys are wire contract, not internals.
#[test]
fn driver_traffic_split_result_pins_nested_share_field_names() {
    let v = serde_json::to_value(FrontendEvent::DriverTrafficSplitResult {
        split: DriverTrafficSplit::new(10, 20, 30, 40),
        routing: DriverEffectiveRouting::default(),
    })
    .unwrap();
    assert_eq!(v["type"], "driver_traffic_split_result");
    assert_eq!(v["split"]["grok"], 10);
    assert_eq!(v["split"]["claude"], 20);
    assert_eq!(v["split"]["codex"], 30);
    assert_eq!(v["split"]["agy"], 40);
    assert!(v.get("effective").is_none(), "{v}");
    assert!(v.get("exclusions").is_none(), "{v}");
    assert!(v.get("all_unavailable").is_none(), "{v}");
}

#[test]
fn driver_traffic_split_result_decodes_legacy_payloads_without_routing_fields() {
    let event: FrontendEvent = serde_json::from_value(serde_json::json!({
        "type": "driver_traffic_split_result",
        "split": {"grok": 10, "claude": 20, "codex": 30, "agy": 40}
    }))
    .unwrap();
    match event {
        FrontendEvent::DriverTrafficSplitResult { split, routing } => {
            assert_eq!(split, DriverTrafficSplit::new(10, 20, 30, 40));
            assert_eq!(routing, DriverEffectiveRouting::default());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn driver_traffic_split_result_round_trips_effective_routing() {
    let event = FrontendEvent::DriverTrafficSplitResult {
        split: DriverTrafficSplit::new(10, 20, 30, 40),
        routing: DriverEffectiveRouting {
            effective: Some(DriverTrafficSplit::new(0, 33, 67, 0)),
            exclusions: vec!["agy excluded: quota exhausted until 2026-01-01T00:00:00Z".into()],
            all_unavailable: false,
        },
    };
    let v = serde_json::to_value(&event).unwrap();
    assert_eq!(v["effective"]["codex"], 67);
    assert_eq!(
        v["exclusions"][0],
        "agy excluded: quota exhausted until 2026-01-01T00:00:00Z"
    );
    assert!(v.get("all_unavailable").is_none(), "{v}");
    match serde_json::from_value::<FrontendEvent>(v).unwrap() {
        FrontendEvent::DriverTrafficSplitResult { split, routing } => {
            assert_eq!(split, DriverTrafficSplit::new(10, 20, 30, 40));
            assert_eq!(routing.effective, Some(DriverTrafficSplit::new(0, 33, 67, 0)));
            assert_eq!(
                routing.exclusions,
                vec!["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"]
            );
            assert!(!routing.all_unavailable);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn subscribed_pins_topics_and_current_revision_fields() {
    let v = serde_json::to_value(FrontendEvent::Subscribed {
        topics: vec!["a".into(), "b".into()],
        current_revision: 42,
    })
    .unwrap();
    assert_eq!(v["type"], "subscribed");
    assert_eq!(v["topics"], serde_json::json!(["a", "b"]));
    assert_eq!(v["current_revision"], 42);
}

#[test]
fn topic_event_pins_field_names_and_nested_payload_tag() {
    let v = serde_json::to_value(FrontendEvent::TopicEvent {
        topic: "work.product.prod_1".into(),
        revision: 5,
        origin_session_id: "sess_2".into(),
        origin_request_id: Some("req_9".into()),
        event: TopicEventPayload::WorkInvalidated {
            reason: "updated".into(),
            product_id: Some("prod_1".into()),
            item_ids: vec!["task_1".into(), "task_2".into()],
            class: InvalidationClass::Runtime,
        },
    })
    .unwrap();
    assert_eq!(v["type"], "topic_event");
    assert_eq!(v["topic"], "work.product.prod_1");
    assert_eq!(v["revision"], 5);
    assert_eq!(v["origin_session_id"], "sess_2");
    assert_eq!(v["origin_request_id"], "req_9");
    // The nested payload carries its OWN `type` discriminator under the
    // `event` key — the frontend decodes it as a tagged sub-object.
    assert_eq!(v["event"]["type"], "work_invalidated");
    assert_eq!(v["event"]["reason"], "updated");
    assert_eq!(v["event"]["product_id"], "prod_1");
    assert_eq!(v["event"]["item_ids"], serde_json::json!(["task_1", "task_2"]));
    assert_eq!(v["event"]["class"], "runtime");
}

#[test]
fn work_invalidated_without_a_class_decodes_as_structural() {
    // An engine that predates the field sends no `class`. The app must treat
    // that push as a full-board invalidation, exactly as it always did.
    let payload: TopicEventPayload = serde_json::from_value(serde_json::json!({
        "type": "work_invalidated",
        "reason": "work_item_updated",
        "product_id": "prod_1",
        "item_ids": ["task_1"],
    }))
    .unwrap();
    let TopicEventPayload::WorkInvalidated { class, .. } = payload else {
        panic!("expected work_invalidated");
    };
    assert_eq!(class, InvalidationClass::Structural);
    assert_eq!(InvalidationClass::default(), InvalidationClass::Structural);
    assert_eq!(serde_json::to_value(InvalidationClass::Runtime).unwrap(), "runtime");
    assert_eq!(
        serde_json::to_value(InvalidationClass::Structural).unwrap(),
        "structural"
    );
}

#[test]
fn merging_invalidation_classes_lets_structural_win() {
    use InvalidationClass::{Runtime, Structural};
    assert_eq!(Runtime.merge(Runtime), Runtime);
    assert_eq!(Runtime.merge(Structural), Structural);
    assert_eq!(Structural.merge(Runtime), Structural);
    assert_eq!(Structural.merge(Structural), Structural);
}

#[test]
fn get_work_runtime_patch_request_pins_wire_names() {
    let v = serde_json::to_value(FrontendRequest::GetWorkRuntimePatch {
        product_id: "prod_1".into(),
        item_ids: vec!["task_1".into()],
    })
    .unwrap();
    assert_eq!(v["type"], "get_work_runtime_patch");
    assert_eq!(v["product_id"], "prod_1");
    assert_eq!(v["item_ids"], serde_json::json!(["task_1"]));
}

#[test]
fn work_runtime_patch_event_pins_wire_names_and_tolerates_missing_absent() {
    let v = serde_json::to_value(FrontendEvent::WorkRuntimePatch {
        product_id: "prod_1".into(),
        items: vec![],
        absent: vec!["task_9".into()],
    })
    .unwrap();
    assert_eq!(v["type"], "work_runtime_patch");
    assert_eq!(v["product_id"], "prod_1");
    assert_eq!(v["items"], serde_json::json!([]));
    assert_eq!(v["absent"], serde_json::json!(["task_9"]));
    let back: FrontendEvent =
        serde_json::from_value(serde_json::json!({"type":"work_runtime_patch","product_id":"p","items":[]})).unwrap();
    assert!(matches!(back, FrontendEvent::WorkRuntimePatch { absent, .. } if absent.is_empty()));
}

// --- Option omission grammar (skip_serializing_if) -------------------------

#[test]
fn skipped_option_field_is_omitted_not_null_when_none() {
    // `live_sha` is `#[serde(skip_serializing_if = "Option::is_none")]`.
    // A `None` must vanish from the wire entirely — absent, not JSON
    // `null`. Frontends rely on absence to distinguish "no value" from an
    // explicit null; emitting `null` would break that distinction.
    let v = serde_json::to_value(FrontendEvent::CiRemediationSucceededViaRebaseRejected {
        attempt_id: "cir_1".into(),
        work_item_id: "task_1".into(),
        pr_url: "https://example.test/pr/1".into(),
        status: "pr_closed".into(),
        live_sha: None,
    })
    .unwrap();
    assert_eq!(v["type"], "ci_remediation_succeeded_via_rebase_rejected");
    assert_eq!(v["attempt_id"], "cir_1");
    assert_eq!(v["work_item_id"], "task_1");
    assert_eq!(v["pr_url"], "https://example.test/pr/1");
    assert_eq!(v["status"], "pr_closed");
    assert!(
        v.get("live_sha").is_none(),
        "live_sha must be omitted (not null) when None, got: {v}"
    );
}

#[test]
fn skipped_option_field_is_present_when_some() {
    // The companion to the omission test: a `Some` value serializes under
    // its documented name, so absence in the test above is genuinely
    // driven by `None`, not by the field never serializing at all.
    let v = serde_json::to_value(FrontendEvent::CiRemediationSucceededViaRebaseRejected {
        attempt_id: "cir_1".into(),
        work_item_id: "task_1".into(),
        pr_url: "https://example.test/pr/1".into(),
        status: "still_pending".into(),
        live_sha: Some("deadbeef".into()),
    })
    .unwrap();
    assert_eq!(v["live_sha"], "deadbeef");
}

#[test]
fn every_remediation_lifecycle_push_carries_a_compact_row() {
    let mut count = 0;
    for case in tag_cases() {
        if ["conflict_resolution", "ci_remediation"].iter().any(|prefix| {
            ["started", "succeeded", "failed", "abandoned"]
                .iter()
                .any(|suffix| case.expected_tag == format!("{prefix}_{suffix}"))
        }) {
            let json = serde_json::to_value(&case.event).unwrap();
            let row = &json["attempt"];
            assert!(row["id"].is_string(), "{}", case.expected_tag);
            assert!(row["status"].is_string());
            assert!(row["created_at"].is_string());
            assert!(row["work_item_id"].is_string());
            assert_eq!(row["pr_url"], json["pr_url"]);
            for blob in ["conflict_diagnosis", "log_excerpt", "failed_checks"] {
                assert!(row.get(blob).is_none());
            }
            count += 1;
        }
    }
    assert_eq!(count, 8);
}

#[test]
fn unknown_invalidation_class_is_structural() {
    let payload: TopicEventPayload = serde_json::from_value(serde_json::json!({
        "type": "work_invalidated", "reason": "future_writer",
        "product_id": "prod", "item_ids": [], "class": "something_new"
    }))
    .unwrap();
    assert!(matches!(
        payload,
        TopicEventPayload::WorkInvalidated {
            class: InvalidationClass::Structural,
            ..
        }
    ));
}

/// The app hand-decodes this shape: pin the documented field names and the
/// snake_case status values.
#[test]
fn execution_label_wire_shape_is_pinned() {
    let label = crate::ExecutionWorkLabel::builder()
        .execution_id("exec_1")
        .status(crate::ExecutionLabelStatus::WorkItemDeleted)
        .kind("pr_review")
        .purpose("Review")
        .build();
    let json = serde_json::to_value(&label).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "execution_id": "exec_1",
            "status": "work_item_deleted",
            "kind": "pr_review",
            "purpose": "Review",
        })
    );

    let request = serde_json::to_value(FrontendRequest::ResolveExecutionLabels {
        execution_ids: vec!["exec_1".into()],
    })
    .unwrap();
    assert_eq!(
        request,
        serde_json::json!({"type": "resolve_execution_labels", "execution_ids": ["exec_1"]})
    );
}
