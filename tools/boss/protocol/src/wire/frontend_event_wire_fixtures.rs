//! Representative domain-struct fixtures for [`super::frontend_event_wire_tests`].
//!
//! Every [`FrontendEvent`] variant that embeds a domain struct gets a minimal,
//! valid instance here so `tag_cases` stays one-line-per-variant. Values are
//! only as rich as the wire test needs — a real id string, a real enum
//! discriminant — never a full realistic row.

use super::super::*;
use crate::{
    AttachmentMediaType, AutomationTrigger, Decision, DecisionKind, DecisionStatus, EffortLevel, ExecutionKind,
    ExecutionStatus, TaskKind, TaskStatus,
};

pub(super) fn coordinator_handoff() -> CoordinatorHandoffView {
    CoordinatorHandoffView::builder()
        .age_secs(240)
        .body("- greyarea is shut down")
        .writer_spawn_token("token-a")
        .written_at(1747000000)
        .written_at_iso8601("2025-05-11T22:26:40Z")
        .written_by_current_session(true)
        .build()
}

pub(super) fn product() -> Product {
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

pub(super) fn task() -> Task {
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

pub(super) fn worker_proposal() -> WorkerProposal {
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

pub(super) fn work_attachment() -> WorkAttachment {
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

pub(super) fn worker_context_bundle() -> WorkerContextBundle {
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

pub(super) fn work_execution() -> WorkExecution {
    WorkExecution::builder()
        .id("exec_1")
        .work_item_id("task_1")
        .kind(ExecutionKind::ChoreImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@example.com:foo.git")
        .created_at("1747000000")
        .build()
}

pub(super) fn work_run() -> WorkRun {
    WorkRun::builder()
        .id("run_1")
        .agent_id("agent_1")
        .execution_id("exec_1")
        .created_at("1747000000")
        .status("running")
        .build()
}

pub(super) fn task_runtime() -> TaskRuntime {
    TaskRuntime::builder().work_item_id("task_1").build()
}

pub(super) fn attention_item() -> WorkAttentionItem {
    WorkAttentionItem::builder()
        .id("wai_1")
        .body_markdown("Something needs attention")
        .created_at("1747000000")
        .kind("failure")
        .status("open")
        .title("A failure")
        .build()
}

pub(super) fn attention() -> Attention {
    Attention::builder()
        .id("att_1")
        .group_id("atg_1")
        .ordinal(1)
        .created_at("1747000000")
        .build()
}

pub(super) fn attention_group() -> AttentionGroup {
    AttentionGroup::builder()
        .id("atg_1")
        .product_id("prod_1")
        .created_at("1747000000")
        .grouping_key("question|proj_1|doc:foo.md")
        .kind("question")
        .source_kind("design_doc")
        .build()
}

pub(super) fn dependency() -> WorkItemDependency {
    WorkItemDependency {
        dependent_id: "task_2".into(),
        prerequisite_id: "task_1".into(),
        created_at: "1747000000".into(),
        relation: "blocks".into(),
    }
}

pub(super) fn conflict_resolution() -> ConflictResolution {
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

pub(super) fn ci_remediation() -> CiRemediation {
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

pub(super) fn ci_budget() -> CiBudgetSnapshot {
    CiBudgetSnapshot::builder()
        .work_item_id("task_1")
        .effective(3)
        .product_default(3)
        .used(0)
        .build()
}

pub(super) fn conflict_hotspot_report() -> ConflictHotspotReport {
    ConflictHotspotReport {
        product_id: "prod_1".into(),
        total_events: 0,
        file_frequency: vec![],
        file_pair_frequency: vec![],
        class_counts: vec![],
    }
}

pub(super) fn host_snapshot() -> HostSnapshot {
    HostSnapshot::builder()
        .id("local")
        .pool_size(4)
        .enabled(true)
        .consecutive_failures(0)
        .created_at("1747000000")
        .capabilities(vec![])
        .build()
}

pub(super) fn work_comment() -> WorkComment {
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

pub(super) fn automation() -> Automation {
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

pub(super) fn decision() -> Decision {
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

pub(super) fn idea() -> Idea {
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

pub(super) fn automation_run() -> AutomationRun {
    AutomationRun::builder()
        .id("aur_1")
        .automation_id("aut_1")
        .outcome("produced_task")
        .scheduled_for("1747000000")
        .started_at("1747000000")
        .build()
}

pub(super) fn live_status_debug_report() -> crate::LiveStatusDebugReport {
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

pub(super) fn effort_audit_report() -> crate::EffortAuditReport {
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

pub(super) fn effort_escalation() -> crate::EffortEscalation {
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

pub(super) fn cost_measurement() -> crate::CostMeasurement {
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

pub(super) fn task_cost_report() -> crate::TaskCostReport {
    crate::TaskCostReport::builder()
        .work_item_id("task_1")
        .by_execution(vec![])
        .generated_at_epoch_s(1_747_000_000)
        .name("Fix cursor flicker")
        .overall(cost_measurement())
        .pricing_gaps(vec![])
        .build()
}

pub(super) fn window_cost_report() -> crate::WindowCostReport {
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

pub(super) fn top_cost_report() -> crate::TopCostReport {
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

pub(super) fn token_usage_rows_report() -> crate::TokenUsageRowsReport {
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

pub(super) fn token_usage_series_report() -> crate::TokenUsageSeriesReport {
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

pub(super) fn token_usage_stage_breakdown_report() -> crate::TokenUsageStageBreakdownReport {
    crate::TokenUsageStageBreakdownReport::builder()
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
        .since_epoch_s(1_746_000_000)
        .spans_capture_boundary(false)
        .until_epoch_s(1_747_000_000)
        .build()
}

pub(super) fn runs_list_report() -> crate::RunsListReport {
    crate::RunsListReport::builder()
        .rows(vec![])
        .generated_at_epoch_s(1_747_000_000)
        .truncated(false)
        .since_epoch_s(1_746_000_000)
        .until_epoch_s(1_747_000_000)
        .build()
}

pub(super) fn review_yield_report() -> crate::ReviewYieldReport {
    crate::ReviewYieldReport::builder()
        .generated_at_epoch_s(1_747_000_000)
        .since_epoch_s(1_746_000_000)
        .until_epoch_s(1_747_000_000)
        .build()
}

pub(super) fn candidate_details() -> crate::CandidateDetails {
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
