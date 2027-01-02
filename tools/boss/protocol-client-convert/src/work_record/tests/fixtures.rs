//! A value of every type a work item carries, with every optional field
//! absent (`bare_*`) and with every one populated (`full_*`).

use boss_protocol::{
    AiReviewBadge, AiReviewLastReview, AiReviewSeverityCounts, AnswerOptionLabels, AutoStopNotice, BlockedSignal,
    BranchNaming, ChoiceDisposition, CiFailureClassification, CreationTrigger, DesignPlanMergeSignoff,
    DesignPlanMergeSignoffState, EditorialRules, EffortLevel, FileCountAllowance, FileCountBypassSpec,
    MergeBlockingState, MergeHeadBounce, MergeHeadBounceReason, MergeIntent, MergePopoverStage, MergePopoverStatus,
    MergeRepairComparison, MergeRepairFileComparison, MergeRepairReview, MergeRepairReviewItem, MergeRequestEndReason,
    MergeRequestEnded, NavigatorAction, NavigatorActivityKind, NavigatorActivityRef, NavigatorCommand,
    NavigatorCommandKind, NavigatorDetail, NavigatorHumanAction, NavigatorMergeEvidence, NavigatorProjection,
    NavigatorReason, NavigatorRevisionSummary, NavigatorRoot, NavigatorRunbook, NavigatorSection, NavigatorWait,
    NonBlockingFindingDestination, NonBlockingFindingRouteAction, NonBlockingReviewRoutingSummary, OperatorAnswerType,
    OperatorChoiceItem, OperatorChoiceOption, OperatorQuestionOriginalSnapshot, OperatorQuestionProvenance,
    OperatorQuestionProvenanceOrigin, OperatorQuestionSubject, OperatorQuestionView, Product, Project,
    ProjectDesignDocState, ProjectStatus, ReasoningMode, RedactionKind, RedactionRule, ResolvedDesignDoc,
    ResolvedDesignDocKind, ReviewSection, ScopeDeferralRecord, ScopeDeferralStatus, StatusReasonSummary, Task,
    TaskCiCheck, TaskCiOverallState, TaskCiState, TaskKind, TaskStatus, TemplatePolicy, TrailerPolicy, TriggerCiBuild,
    TriggerDoc, TriggerPullRequest, TriggerSplitStep, WaitBlockerRef, WorkItemExternalRef, WorkProvenance,
    WorkProvenanceAvailability, WorkProvenanceCreatorKind, WorkProvenancePart, WorkProvenanceSource,
};

pub(super) fn bare_product() -> Product {
    Product {
        id: "id".to_owned(),
        created_at: "created_at".to_owned(),
        description: "description".to_owned(),
        name: "name".to_owned(),
        slug: "slug".to_owned(),
        status: "status".to_owned(),
        updated_at: "updated_at".to_owned(),
        last_status_actor: None,
        status_basis: None,
        default_model: None,
        default_driver: None,
        design_repo: None,
        dispatch_preamble: None,
        design_guidance: None,
        docs_repo: None,
        editorial_rules: None,
        external_tracker_config: None,
        external_tracker_kind: None,
        repo_remote_url: None,
        worker_branch_prefix: None,
        merge_mechanism: None,
    }
}

pub(super) fn full_product() -> Product {
    Product {
        id: "id".to_owned(),
        created_at: "created_at".to_owned(),
        description: "description".to_owned(),
        name: "name".to_owned(),
        slug: "slug".to_owned(),
        status: "status".to_owned(),
        updated_at: "updated_at".to_owned(),
        last_status_actor: Some("last_status_actor".to_owned()),
        status_basis: Some("status_basis".to_owned()),
        default_model: Some("default_model".to_owned()),
        default_driver: Some("default_driver".to_owned()),
        design_repo: Some("design_repo".to_owned()),
        dispatch_preamble: Some("dispatch_preamble".to_owned()),
        design_guidance: Some("design_guidance".to_owned()),
        docs_repo: Some("docs_repo".to_owned()),
        editorial_rules: Some(full_editorial_rules()),
        external_tracker_config: Some(serde_json::json!({"external_tracker_config": [1, null, "two"]})),
        external_tracker_kind: Some("external_tracker_kind".to_owned()),
        repo_remote_url: Some("repo_remote_url".to_owned()),
        worker_branch_prefix: Some("worker_branch_prefix".to_owned()),
        merge_mechanism: Some("merge_mechanism".to_owned()),
    }
}

pub(super) fn full_editorial_rules() -> EditorialRules {
    EditorialRules {
        branch_naming: full_branch_naming(),
        commit_trailer_policy: TrailerPolicy::NoAiTrailer,
        redactions: vec![full_redaction_rule()],
        template_policy: TemplatePolicy::Enforce,
        instructions: Some("instructions".to_owned()),
    }
}

pub(super) fn full_branch_naming() -> BranchNaming {
    BranchNaming::CustomPrefix {
        prefix: "prefix".to_owned(),
    }
}

pub(super) fn every_branch_naming() -> Vec<BranchNaming> {
    vec![
        BranchNaming::BossExecPrefix,
        BranchNaming::OpaqueHash,
        BranchNaming::CustomPrefix {
            prefix: "prefix".to_owned(),
        },
        BranchNaming::CustomPrefix {
            prefix: "prefix".to_owned(),
        },
    ]
}

pub(super) fn full_redaction_rule() -> RedactionRule {
    RedactionRule {
        kind: RedactionKind::Block,
        pattern: "pattern".to_owned(),
        replacement: "replacement".to_owned(),
    }
}

pub(super) fn bare_project() -> Project {
    Project {
        id: "id".to_owned(),
        short_id: None,
        product_id: "product_id".to_owned(),
        created_at: "created_at".to_owned(),
        description: "description".to_owned(),
        goal: "goal".to_owned(),
        last_status_actor: "last_status_actor".to_owned(),
        status_basis: None,
        name: "name".to_owned(),
        priority: "priority".to_owned(),
        slug: "slug".to_owned(),
        status: ProjectStatus::Planned,
        updated_at: "updated_at".to_owned(),
        design_doc_branch: None,
        design_doc_path: None,
        design_doc_repo_remote_url: None,
        parked_at: None,
        parked_by: None,
        parked_reason: None,
        parked_via: None,
    }
}

pub(super) fn full_project() -> Project {
    Project {
        id: "id".to_owned(),
        short_id: Some(57),
        product_id: "product_id".to_owned(),
        created_at: "created_at".to_owned(),
        description: "description".to_owned(),
        goal: "goal".to_owned(),
        last_status_actor: "last_status_actor".to_owned(),
        status_basis: Some("status_basis".to_owned()),
        name: "name".to_owned(),
        priority: "priority".to_owned(),
        slug: "slug".to_owned(),
        status: ProjectStatus::Archived,
        updated_at: "updated_at".to_owned(),
        design_doc_branch: Some("design_doc_branch".to_owned()),
        design_doc_path: Some("design_doc_path".to_owned()),
        design_doc_repo_remote_url: Some("design_doc_repo_remote_url".to_owned()),
        parked_at: Some("parked_at".to_owned()),
        parked_by: Some("parked_by".to_owned()),
        parked_reason: Some("parked_reason".to_owned()),
        parked_via: Some("parked_via".to_owned()),
    }
}

pub(super) fn bare_task() -> Task {
    Task {
        id: "id".to_owned(),
        operator_question: None,
        short_id: None,
        product_id: "product_id".to_owned(),
        autostart: false,
        deferred: false,
        human_driven: false,
        design_reasoning_effort_xhigh: false,
        completion_summary: None,
        blocked_signals: Vec::new(),
        ci_attempts_used: 0,
        created_at: "created_at".to_owned(),
        created_via: "created_via".to_owned(),
        description: "description".to_owned(),
        has_in_progress_revision: false,
        merge_revision_work: None,
        in_revision_blocked_only: false,
        in_progress_revision_status: None,
        blocked_status_summary: None,
        has_in_progress_ci_fix_revision: false,
        ci_continuation: None,
        has_attachments: false,
        kind: TaskKind::Revision,
        last_status_actor: "last_status_actor".to_owned(),
        name: "name".to_owned(),
        priority: "priority".to_owned(),
        critical_set_by: None,
        critical_set_at: None,
        parked_at: None,
        parked_by: None,
        parked_reason: None,
        parked_via: None,
        parked_until: None,
        status: TaskStatus::Todo,
        updated_at: "updated_at".to_owned(),
        archived_by: None,
        archived_at: None,
        archived_reason: None,
        blocked_attempt_id: None,
        blocked_reason: None,
        blocked_detail: None,
        ci_attempt_budget: None,
        ci_required_detail: None,
        ci_required_state: None,
        completed_at: None,
        deleted_at: None,
        effort_level: None,
        effort_matched_rule: None,
        effort_reasons: None,
        external_ref: None,
        merge_queue_state: None,
        merge_queue_detail: None,
        merge_intent: None,
        pr_mergeable_state: None,
        conflict_resolution_deferred: false,
        auto_stop_notice: None,
        model_override: None,
        navigator: None,
        reasoning: None,
        driver: None,
        ordinal: None,
        parent_task_id: None,
        pr_state_polled_at: None,
        pr_url: None,
        project_id: None,
        repo_remote_url: None,
        review_guide_lifecycle: None,
        review_guide_readable_version_id: None,
        review_guide_selected_comparison_id: None,
        review_guide_stale_source: None,
        review_guide_update_status: None,
        review_guide_error: None,
        review_guide_eligible: None,
        review_guide_skip_reason: None,
        review_required_detail: None,
        review_required_state: None,
        review_cycle: 0,
        last_reviewed_sha: None,
        revision_parent_pr_url: None,
        revision_seq: None,
        source_automation_id: None,
        ai_reviewing: false,
        board_folded_revision: false,
        ai_review_stage: None,
        ai_review_state: None,
        ai_review_badge: None,
        ai_review_findings_revision_id: None,
        ready_for_review: false,
        review_section: None,
        pr_updated_at: None,
        review_blocked_reason: None,
        review_card_summary: None,
        review_blocked_category: None,
        ci_failure_classifications: Vec::new(),
        ci_state: None,
        merge_blocking_state: None,
        merge_popover_status: None,
        file_count_allowance: None,
        design_plan_signoff: None,
        doc_link_state: None,
        origin_task_short_id: None,
        origin_pr_number: None,
        dispatch_failed_reason: None,
        dispatch_failed_error: None,
        dispatch_failed_at: None,
        tags: Vec::new(),
        provenance: None,
    }
}

pub(super) fn full_task() -> Task {
    Task {
        id: "id".to_owned(),
        operator_question: Some(full_operator_question_view()),
        short_id: Some(103),
        product_id: "product_id".to_owned(),
        autostart: true,
        deferred: true,
        human_driven: true,
        design_reasoning_effort_xhigh: true,
        completion_summary: Some("completion_summary".to_owned()),
        blocked_signals: vec![full_blocked_signal()],
        ci_attempts_used: 111,
        created_at: "created_at".to_owned(),
        created_via: "created_via".to_owned(),
        description: "description".to_owned(),
        has_in_progress_revision: true,
        merge_revision_work: Some("merge_revision_work".to_owned()),
        in_revision_blocked_only: true,
        in_progress_revision_status: Some(Box::new(full_status_reason_summary())),
        blocked_status_summary: Some(Box::new(full_status_reason_summary())),
        has_in_progress_ci_fix_revision: true,
        ci_continuation: Some("ci_continuation".to_owned()),
        has_attachments: true,
        kind: TaskKind::Revision,
        last_status_actor: "last_status_actor".to_owned(),
        name: "name".to_owned(),
        priority: "priority".to_owned(),
        critical_set_by: Some("critical_set_by".to_owned()),
        critical_set_at: Some("critical_set_at".to_owned()),
        parked_at: Some("parked_at".to_owned()),
        parked_by: Some("parked_by".to_owned()),
        parked_reason: Some("parked_reason".to_owned()),
        parked_via: Some("parked_via".to_owned()),
        parked_until: Some("parked_until".to_owned()),
        status: TaskStatus::Archived,
        updated_at: "updated_at".to_owned(),
        archived_by: Some("archived_by".to_owned()),
        archived_at: Some("archived_at".to_owned()),
        archived_reason: Some("archived_reason".to_owned()),
        blocked_attempt_id: Some("blocked_attempt_id".to_owned()),
        blocked_reason: Some("blocked_reason".to_owned()),
        blocked_detail: Some("blocked_detail".to_owned()),
        ci_attempt_budget: Some(142),
        ci_required_detail: Some("ci_required_detail".to_owned()),
        ci_required_state: Some("ci_required_state".to_owned()),
        completed_at: Some("completed_at".to_owned()),
        deleted_at: Some("deleted_at".to_owned()),
        effort_level: Some(EffortLevel::Large),
        effort_matched_rule: Some("effort_matched_rule".to_owned()),
        effort_reasons: Some("effort_reasons".to_owned()),
        external_ref: Some(full_work_item_external_ref()),
        merge_queue_state: Some("merge_queue_state".to_owned()),
        merge_queue_detail: Some("merge_queue_detail".to_owned()),
        merge_intent: Some(full_merge_intent()),
        pr_mergeable_state: Some("pr_mergeable_state".to_owned()),
        conflict_resolution_deferred: true,
        auto_stop_notice: Some(full_auto_stop_notice()),
        model_override: Some("model_override".to_owned()),
        navigator: Some(Box::new(full_navigator_projection())),
        reasoning: Some(ReasoningMode::Investigation),
        driver: Some("driver".to_owned()),
        ordinal: Some(161),
        parent_task_id: Some("parent_task_id".to_owned()),
        pr_state_polled_at: Some("pr_state_polled_at".to_owned()),
        pr_url: Some("pr_url".to_owned()),
        project_id: Some("project_id".to_owned()),
        repo_remote_url: Some("repo_remote_url".to_owned()),
        review_guide_lifecycle: Some("review_guide_lifecycle".to_owned()),
        review_guide_readable_version_id: Some("review_guide_readable_version_id".to_owned()),
        review_guide_selected_comparison_id: Some("review_guide_selected_comparison_id".to_owned()),
        review_guide_stale_source: Some(true),
        review_guide_update_status: Some("review_guide_update_status".to_owned()),
        review_guide_error: Some("review_guide_error".to_owned()),
        review_guide_eligible: Some(true),
        review_guide_skip_reason: Some("review_guide_skip_reason".to_owned()),
        review_required_detail: Some("review_required_detail".to_owned()),
        review_required_state: Some("review_required_state".to_owned()),
        review_cycle: 177,
        last_reviewed_sha: Some("last_reviewed_sha".to_owned()),
        revision_parent_pr_url: Some("revision_parent_pr_url".to_owned()),
        revision_seq: Some(180),
        source_automation_id: Some("source_automation_id".to_owned()),
        ai_reviewing: true,
        board_folded_revision: true,
        ai_review_stage: Some("ai_review_stage".to_owned()),
        ai_review_state: Some("ai_review_state".to_owned()),
        ai_review_badge: Some(Box::new(full_ai_review_badge())),
        ai_review_findings_revision_id: Some("ai_review_findings_revision_id".to_owned()),
        ready_for_review: true,
        review_section: Some(ReviewSection::Blocked),
        pr_updated_at: Some("pr_updated_at".to_owned()),
        review_blocked_reason: Some("review_blocked_reason".to_owned()),
        review_card_summary: Some("review_card_summary".to_owned()),
        review_blocked_category: Some("review_blocked_category".to_owned()),
        ci_failure_classifications: vec![full_ci_failure_classification()],
        ci_state: Some(full_task_ci_state()),
        merge_blocking_state: Some(Box::new(full_merge_blocking_state())),
        merge_popover_status: Some(full_merge_popover_status()),
        file_count_allowance: Some(full_file_count_allowance()),
        design_plan_signoff: Some(Box::new(full_design_plan_merge_signoff())),
        doc_link_state: Some(full_project_design_doc_state()),
        origin_task_short_id: Some(201),
        origin_pr_number: Some(202),
        dispatch_failed_reason: Some("dispatch_failed_reason".to_owned()),
        dispatch_failed_error: Some("dispatch_failed_error".to_owned()),
        dispatch_failed_at: Some("dispatch_failed_at".to_owned()),
        tags: vec!["tags".to_owned()],
        provenance: Some(Box::new(full_work_provenance())),
    }
}

pub(super) fn full_operator_question_view() -> OperatorQuestionView {
    OperatorQuestionView {
        id: "id".to_owned(),
        text: "text".to_owned(),
        answer_type: full_operator_answer_type(),
        explanation: "explanation".to_owned(),
        asked_at: "asked_at".to_owned(),
        execution_id: "execution_id".to_owned(),
        run_summary: Some("run_summary".to_owned()),
        provenance: Some(Box::new(full_operator_question_provenance())),
        preparing: true,
        question_kind: Some("question_kind".to_owned()),
    }
}

pub(super) fn full_operator_answer_type() -> OperatorAnswerType {
    OperatorAnswerType::PerItemChoice {
        items: vec![full_operator_choice_item()],
        choices: vec!["choices".to_owned()],
        bulk_labels: vec!["bulk_labels".to_owned()],
        subject: Some(full_operator_question_subject()),
    }
}

pub(super) fn every_operator_answer_type() -> Vec<OperatorAnswerType> {
    vec![
        OperatorAnswerType::YesNo,
        OperatorAnswerType::YesNoWait {
            name: "name".to_owned(),
            brief: "brief".to_owned(),
        },
        OperatorAnswerType::CreatePrerequisiteTask {
            name: "name".to_owned(),
            brief: "brief".to_owned(),
            file_count_bypass: None,
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: None,
            existing_pr: None,
            work_item_id: "work_item_id".to_owned(),
            name: "name".to_owned(),
            pr_url: None,
        },
        OperatorAnswerType::MultipleChoice {
            choices: Vec::new(),
            options: Vec::new(),
            scope_deferral: None,
        },
        OperatorAnswerType::PerItemChoice {
            items: Vec::new(),
            choices: Vec::new(),
            bulk_labels: Vec::new(),
            subject: None,
        },
        OperatorAnswerType::YesNoWait {
            name: "name".to_owned(),
            brief: "brief".to_owned(),
        },
        OperatorAnswerType::CreatePrerequisiteTask {
            name: "name".to_owned(),
            brief: "brief".to_owned(),
            file_count_bypass: Some(full_file_count_bypass_spec()),
            option_labels: Some(full_answer_option_labels()),
            existing_id: Some("existing_id".to_owned()),
            existing_pr: Some("existing_pr".to_owned()),
        },
        OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some("existing_id".to_owned()),
            existing_pr: Some("existing_pr".to_owned()),
            work_item_id: "work_item_id".to_owned(),
            name: "name".to_owned(),
            pr_url: Some("pr_url".to_owned()),
        },
        OperatorAnswerType::MultipleChoice {
            choices: vec!["choices".to_owned()],
            options: vec![full_operator_choice_option()],
            scope_deferral: Some(Box::new(full_scope_deferral_status())),
        },
        OperatorAnswerType::PerItemChoice {
            items: vec![full_operator_choice_item()],
            choices: vec!["choices".to_owned()],
            bulk_labels: vec!["bulk_labels".to_owned()],
            subject: Some(full_operator_question_subject()),
        },
    ]
}

pub(super) fn full_file_count_bypass_spec() -> FileCountBypassSpec {
    FileCountBypassSpec {
        files: 253,
        limit: 254,
        split_clunky_reason: Some("split_clunky_reason".to_owned()),
    }
}

pub(super) fn full_answer_option_labels() -> AnswerOptionLabels {
    AnswerOptionLabels {
        yes: "yes".to_owned(),
        no: "no".to_owned(),
    }
}

pub(super) fn full_operator_choice_option() -> OperatorChoiceOption {
    OperatorChoiceOption {
        disposition: ChoiceDisposition::RewriteOntoBase,
        label: "label".to_owned(),
        addendum: Some("addendum".to_owned()),
        target: Some("target".to_owned()),
    }
}

pub(super) fn full_scope_deferral_status() -> ScopeDeferralStatus {
    ScopeDeferralStatus {
        untracked_findings: vec!["untracked_findings".to_owned()],
        claimed_tracking: true,
        required_by_original_brief: true,
        gives_up: "gives_up".to_owned(),
        confirm_effect: "confirm_effect".to_owned(),
        reject_effect: Some("reject_effect".to_owned()),
        choice_effects: vec!["choice_effects".to_owned()],
        archived_task_ids: vec!["archived_task_ids".to_owned()],
        records: vec![full_scope_deferral_record()],
    }
}

pub(super) fn full_scope_deferral_record() -> ScopeDeferralRecord {
    ScopeDeferralRecord {
        id: "id".to_owned(),
        work_item_id: "work_item_id".to_owned(),
        summary: "summary".to_owned(),
        display_id: Some("display_id".to_owned()),
        status: Some("status".to_owned()),
        pr_url: Some("pr_url".to_owned()),
        reason: Some("reason".to_owned()),
    }
}

pub(super) fn full_operator_choice_item() -> OperatorChoiceItem {
    OperatorChoiceItem {
        scope_deferral: Some(Box::new(full_scope_deferral_status())),
        id: "id".to_owned(),
        label: "label".to_owned(),
        severity: Some("severity".to_owned()),
        summary: Some("summary".to_owned()),
        file: Some("file".to_owned()),
        detail: Some("detail".to_owned()),
        evidence: Some("evidence".to_owned()),
        recommendation: Some("recommendation".to_owned()),
        recommended_choice: Some("recommended_choice".to_owned()),
        source_url: Some("source_url".to_owned()),
        source_label: Some("source_label".to_owned()),
    }
}

pub(super) fn full_operator_question_subject() -> OperatorQuestionSubject {
    OperatorQuestionSubject {
        pr_number: Some(303),
        pr_url: Some("pr_url".to_owned()),
        work_item_id: Some("work_item_id".to_owned()),
        work_item_name: Some("work_item_name".to_owned()),
    }
}

pub(super) fn full_operator_question_provenance() -> OperatorQuestionProvenance {
    OperatorQuestionProvenance {
        forwarded_rewrite: true,
        gatekeeper_event_id: "gatekeeper_event_id".to_owned(),
        origin: OperatorQuestionProvenanceOrigin::PassthroughRateLimit,
        decision_summary: Some("decision_summary".to_owned()),
        original_question: Some(full_operator_question_original_snapshot()),
    }
}

pub(super) fn full_operator_question_original_snapshot() -> OperatorQuestionOriginalSnapshot {
    OperatorQuestionOriginalSnapshot {
        explanation: "explanation".to_owned(),
        text: "text".to_owned(),
        run_summary: Some("run_summary".to_owned()),
    }
}

pub(super) fn full_blocked_signal() -> BlockedSignal {
    BlockedSignal {
        work_item_id: "work_item_id".to_owned(),
        created_at: "created_at".to_owned(),
        reason: "reason".to_owned(),
        attempt_id: Some("attempt_id".to_owned()),
        cleared_at: Some("cleared_at".to_owned()),
    }
}

pub(super) fn full_status_reason_summary() -> StatusReasonSummary {
    StatusReasonSummary {
        tone: "tone".to_owned(),
        summary: "summary".to_owned(),
        next_step: Some("next_step".to_owned()),
        detail: Some("detail".to_owned()),
        blockers: vec![full_wait_blocker_ref()],
        wait_chain: vec![full_wait_blocker_ref()],
        next_actor: Some("next_actor".to_owned()),
        reason_unknown: true,
        dispatch_wait_reason: Some("dispatch_wait_reason".to_owned()),
        link_url: Some("link_url".to_owned()),
        link_label: Some("link_label".to_owned()),
    }
}

pub(super) fn full_wait_blocker_ref() -> WaitBlockerRef {
    WaitBlockerRef {
        work_item_id: "work_item_id".to_owned(),
        product_id: "product_id".to_owned(),
        short_id: Some(349),
        kind: "kind".to_owned(),
        title: "title".to_owned(),
        status: "status".to_owned(),
        pr_url: Some("pr_url".to_owned()),
        pr_label: Some("pr_label".to_owned()),
        state_label: Some("state_label".to_owned()),
        next_actor: Some("next_actor".to_owned()),
    }
}

pub(super) fn full_work_item_external_ref() -> WorkItemExternalRef {
    WorkItemExternalRef {
        canonical_id: "canonical_id".to_owned(),
        kind: "kind".to_owned(),
        raw: serde_json::json!({"raw": [1, null, "two"]}),
        web_url: "web_url".to_owned(),
        synced_at: Some("synced_at".to_owned()),
        unbound_at: Some("unbound_at".to_owned()),
    }
}

pub(super) fn full_merge_intent() -> MergeIntent {
    MergeIntent {
        id: "id".to_owned(),
        work_item_id: "work_item_id".to_owned(),
        pr_url: "pr_url".to_owned(),
        status: "status".to_owned(),
        approved_head_sha: Some("approved_head_sha".to_owned()),
        decided_head_sha: Some("decided_head_sha".to_owned()),
        reason: Some("reason".to_owned()),
        detail: Some("detail".to_owned()),
        head_bounce: Some(full_merge_head_bounce()),
        retry_at: Some(382),
        stale_head_sha: Some("stale_head_sha".to_owned()),
        automatic_merges: 384,
        requested_at: "requested_at".to_owned(),
        ended_at: Some("ended_at".to_owned()),
    }
}

pub(super) fn full_merge_head_bounce() -> MergeHeadBounce {
    MergeHeadBounce {
        approved_head: "approved_head".to_owned(),
        current_head: "current_head".to_owned(),
        reason: MergeHeadBounceReason::HumanOrUnknownChanges,
    }
}

pub(super) fn full_auto_stop_notice() -> AutoStopNotice {
    AutoStopNotice {
        audit_id: 398,
        reason_code: "reason_code".to_owned(),
        detail: Some("detail".to_owned()),
        changed_at: "changed_at".to_owned(),
        autostart_disabled: true,
        execution_abandoned: true,
    }
}

pub(super) fn full_navigator_projection() -> NavigatorProjection {
    NavigatorProjection {
        version: 406,
        root_task_id: "root_task_id".to_owned(),
        root: Some(full_navigator_root()),
    }
}

pub(super) fn full_navigator_root() -> NavigatorRoot {
    NavigatorRoot {
        runbook: Some(full_navigator_runbook()),
        actions: vec![full_navigator_action()],
        activities: vec![full_navigator_activity_ref()],
        commands: vec![full_navigator_command()],
        default_detail: NavigatorDetail::Unknown,
        reason: full_navigator_reason(),
        reason_label: "reason_label".to_owned(),
        revisions: full_navigator_revision_summary(),
        section: NavigatorSection::Unknown,
        sort_key: "sort_key".to_owned(),
        merge_evidence: Some(full_navigator_merge_evidence()),
    }
}

pub(super) fn full_navigator_runbook() -> NavigatorRunbook {
    NavigatorRunbook {
        applicable_total: 433,
        checked: 434,
        unverifiable_done: 435,
        regressed: 436,
        awaiting_approval: 437,
        active_actions: 438,
        can_complete: true,
    }
}

pub(super) fn full_navigator_action() -> NavigatorAction {
    NavigatorAction::Unknown
}

pub(super) fn every_navigator_action() -> Vec<NavigatorAction> {
    vec![
        NavigatorAction::Attention {
            attention_id: "attention_id".to_owned(),
            kind: NavigatorHumanAction::Question,
            task_id: "task_id".to_owned(),
        },
        NavigatorAction::OpenInput {
            activity: bare_navigator_activity_ref(),
        },
        NavigatorAction::Unknown,
        NavigatorAction::Attention {
            attention_id: "attention_id".to_owned(),
            kind: NavigatorHumanAction::Unknown,
            task_id: "task_id".to_owned(),
        },
        NavigatorAction::OpenInput {
            activity: full_navigator_activity_ref(),
        },
    ]
}

pub(super) fn bare_navigator_activity_ref() -> NavigatorActivityRef {
    NavigatorActivityRef {
        execution_id: "execution_id".to_owned(),
        task_id: "task_id".to_owned(),
        run_id: None,
        started_at: None,
    }
}

pub(super) fn full_navigator_activity_ref() -> NavigatorActivityRef {
    NavigatorActivityRef {
        execution_id: "execution_id".to_owned(),
        task_id: "task_id".to_owned(),
        run_id: Some("run_id".to_owned()),
        started_at: Some(453),
    }
}

pub(super) fn full_navigator_command() -> NavigatorCommand {
    NavigatorCommand {
        kind: NavigatorCommandKind::Unknown,
        task_id: "task_id".to_owned(),
    }
}

pub(super) fn full_navigator_reason() -> NavigatorReason {
    NavigatorReason::Unknown
}

pub(super) fn every_navigator_reason() -> Vec<NavigatorReason> {
    vec![
        NavigatorReason::Merged {
            evidence: bare_navigator_merge_evidence(),
        },
        NavigatorReason::Active {
            activity: NavigatorActivityKind::Implementing,
        },
        NavigatorReason::Human {
            action: NavigatorHumanAction::Question,
        },
        NavigatorReason::Waiting {
            wait: bare_navigator_wait(),
        },
        NavigatorReason::Unknown,
        NavigatorReason::Merged {
            evidence: full_navigator_merge_evidence(),
        },
        NavigatorReason::Active {
            activity: NavigatorActivityKind::Unknown,
        },
        NavigatorReason::Human {
            action: NavigatorHumanAction::Unknown,
        },
        NavigatorReason::Waiting {
            wait: full_navigator_wait(),
        },
    ]
}

pub(super) fn bare_navigator_merge_evidence() -> NavigatorMergeEvidence {
    NavigatorMergeEvidence {
        pr_url: "pr_url".to_owned(),
        observed_at: "observed_at".to_owned(),
        merged_at: None,
    }
}

pub(super) fn full_navigator_merge_evidence() -> NavigatorMergeEvidence {
    NavigatorMergeEvidence {
        pr_url: "pr_url".to_owned(),
        observed_at: "observed_at".to_owned(),
        merged_at: Some("merged_at".to_owned()),
    }
}

pub(super) fn bare_navigator_wait() -> NavigatorWait {
    NavigatorWait::Failed
}

pub(super) fn full_navigator_wait() -> NavigatorWait {
    NavigatorWait::Unknown
}

pub(super) fn every_navigator_wait() -> Vec<NavigatorWait> {
    vec![
        NavigatorWait::Failed,
        NavigatorWait::Interrupted,
        NavigatorWait::Queued,
        NavigatorWait::Ready,
        NavigatorWait::Starting,
        NavigatorWait::Waiting,
        NavigatorWait::ActivityUnavailable,
        NavigatorWait::WaitingReview,
        NavigatorWait::WaitingChecks,
        NavigatorWait::Merging,
        NavigatorWait::ApplyingReview,
        NavigatorWait::ReviewQueued,
        NavigatorWait::RepairQueued,
        NavigatorWait::WaitingDependency,
        NavigatorWait::FocusHeld,
        NavigatorWait::DispatchPaused,
        NavigatorWait::Capacity,
        NavigatorWait::Quota,
        NavigatorWait::Backoff,
        NavigatorWait::ChainHold,
        NavigatorWait::NotBefore { at: "at".to_owned() },
        NavigatorWait::Parked,
        NavigatorWait::Deferred,
        NavigatorWait::DeferredConflict { blocker: None },
        NavigatorWait::HumanWork,
        NavigatorWait::UnavailableParent,
        NavigatorWait::Diagnostic {
            label: "label".to_owned(),
        },
        NavigatorWait::CompletedWithoutPr,
        NavigatorWait::MergeUnverified,
        NavigatorWait::Unknown,
        NavigatorWait::NotBefore { at: "at".to_owned() },
        NavigatorWait::DeferredConflict {
            blocker: Some("blocker".to_owned()),
        },
        NavigatorWait::Diagnostic {
            label: "label".to_owned(),
        },
    ]
}

pub(super) fn full_navigator_revision_summary() -> NavigatorRevisionSummary {
    NavigatorRevisionSummary {
        open: 478,
        total: 479,
        current_task_id: Some("current_task_id".to_owned()),
    }
}

pub(super) fn full_ai_review_badge() -> AiReviewBadge {
    AiReviewBadge {
        label: "label".to_owned(),
        system_image: "system_image".to_owned(),
        tooltip: "tooltip".to_owned(),
        last_review: Some(full_ai_review_last_review()),
        tooltip_after_review: Some("tooltip_after_review".to_owned()),
        findings_markdown: Some("findings_markdown".to_owned()),
        finding_count: Some(490),
        findings_revision_title: Some("findings_revision_title".to_owned()),
        findings_revision_status: Some("findings_revision_status".to_owned()),
        severity_counts: Some(full_ai_review_severity_counts()),
        skip_gate_outcome: Some("skip_gate_outcome".to_owned()),
        non_blocking_routing: Some(full_non_blocking_review_routing_summary()),
    }
}

pub(super) fn full_ai_review_last_review() -> AiReviewLastReview {
    AiReviewLastReview {
        reviewed_sha: "reviewed_sha".to_owned(),
        reviewed_at: Some(499),
        finding_count: Some(500),
        completed_clean: true,
    }
}

pub(super) fn full_ai_review_severity_counts() -> AiReviewSeverityCounts {
    AiReviewSeverityCounts {
        critical: 506,
        high: 507,
        medium: 508,
        low: 509,
    }
}

pub(super) fn full_non_blocking_review_routing_summary() -> NonBlockingReviewRoutingSummary {
    NonBlockingReviewRoutingSummary {
        verdict_id: "verdict_id".to_owned(),
        destinations: vec![full_non_blocking_finding_destination()],
        head_sha: "head_sha".to_owned(),
        remaining_count: 518,
        routed_count: 519,
        total_count: 520,
    }
}

pub(super) fn full_non_blocking_finding_destination() -> NonBlockingFindingDestination {
    NonBlockingFindingDestination {
        work_item_id: "work_item_id".to_owned(),
        action: NonBlockingFindingRouteAction::FollowUpAfterMerge,
        created: true,
        finding_ids: vec!["finding_ids".to_owned()],
        kind: TaskKind::Revision,
        status: TaskStatus::Archived,
        title: "title".to_owned(),
    }
}

pub(super) fn full_ci_failure_classification() -> CiFailureClassification {
    CiFailureClassification {
        id: "id".to_owned(),
        work_item_id: "work_item_id".to_owned(),
        pr_url: "pr_url".to_owned(),
        head_sha: "head_sha".to_owned(),
        check_name: "check_name".to_owned(),
        build_id: Some("build_id".to_owned()),
        job_id: "job_id".to_owned(),
        host: Some("host".to_owned()),
        verdict: "verdict".to_owned(),
        decision: "decision".to_owned(),
        matched_signature: Some("matched_signature".to_owned()),
        signal_label: Some("signal_label".to_owned()),
        log_excerpt: Some("log_excerpt".to_owned()),
        retry_job_id: Some("retry_job_id".to_owned()),
        retry_source_job_id: Some("retry_source_job_id".to_owned()),
        prior_host: Some("prior_host".to_owned()),
        retry_host: Some("retry_host".to_owned()),
        same_host_retry: true,
        refunded_attempt_id: Some("refunded_attempt_id".to_owned()),
        display_summary: Some("display_summary".to_owned()),
        created_at: "created_at".to_owned(),
    }
}

pub(super) fn full_task_ci_state() -> TaskCiState {
    TaskCiState {
        state: TaskCiOverallState::Unknown,
        checks: vec![full_task_ci_check()],
        head_sha: Some("head_sha".to_owned()),
        observed_at: Some("observed_at".to_owned()),
    }
}

pub(super) fn full_task_ci_check() -> TaskCiCheck {
    TaskCiCheck {
        name: "name".to_owned(),
        status: Some("status".to_owned()),
        conclusion: Some("conclusion".to_owned()),
        required: Some(true),
        target_url: Some("target_url".to_owned()),
        surface: Some("surface".to_owned()),
    }
}

pub(super) fn full_merge_blocking_state() -> MergeBlockingState {
    MergeBlockingState {
        kind: "kind".to_owned(),
        badge_label: "badge_label".to_owned(),
        status_line: "status_line".to_owned(),
        tooltip: "tooltip".to_owned(),
        next_actor: Some("next_actor".to_owned()),
        next_step: Some("next_step".to_owned()),
        popover_title: Some("popover_title".to_owned()),
        conflict_fix_failed: true,
        active_revision_id: Some("active_revision_id".to_owned()),
    }
}

pub(super) fn full_merge_popover_status() -> MergePopoverStatus {
    MergePopoverStatus {
        stage: MergePopoverStage::Ended,
        ended_request: Some(full_merge_request_ended()),
        request_merge: true,
        repair_review: Some(full_merge_repair_review()),
        summary: "summary".to_owned(),
        detail: "detail".to_owned(),
        blockers: vec![full_wait_blocker_ref()],
        tone: "tone".to_owned(),
        next_actor: Some("next_actor".to_owned()),
        next_step: Some("next_step".to_owned()),
        action: Some("action".to_owned()),
        retry_conflict_fix: true,
        running_revision_id: Some("running_revision_id".to_owned()),
    }
}

pub(super) fn full_merge_request_ended() -> MergeRequestEnded {
    MergeRequestEnded {
        reason: MergeRequestEndReason::MissingMainSnapshot,
        files: vec!["files".to_owned()],
        approved_head: "approved_head".to_owned(),
        repaired_head: "repaired_head".to_owned(),
        detail: "detail".to_owned(),
        comparison: Some(full_merge_repair_comparison()),
    }
}

pub(super) fn full_merge_repair_comparison() -> MergeRepairComparison {
    MergeRepairComparison {
        approved_base: "approved_base".to_owned(),
        repaired_base: "repaired_base".to_owned(),
        files: vec![full_merge_repair_file_comparison()],
    }
}

pub(super) fn full_merge_repair_file_comparison() -> MergeRepairFileComparison {
    MergeRepairFileComparison {
        file: "file".to_owned(),
        approved_patch: "approved_patch".to_owned(),
        repaired_patch: "repaired_patch".to_owned(),
    }
}

pub(super) fn full_merge_repair_review() -> MergeRepairReview {
    MergeRepairReview {
        summary: "summary".to_owned(),
        primary_concern: Some("primary_concern".to_owned()),
        items: vec![full_merge_repair_review_item()],
        detail: "detail".to_owned(),
    }
}

pub(super) fn full_merge_repair_review_item() -> MergeRepairReviewItem {
    MergeRepairReviewItem {
        file: "file".to_owned(),
        description: "description".to_owned(),
    }
}

pub(super) fn full_file_count_allowance() -> FileCountAllowance {
    FileCountAllowance {
        files: 646,
        limit: 647,
        execution_id: "execution_id".to_owned(),
        recorded_at: "recorded_at".to_owned(),
        summary: "summary".to_owned(),
    }
}

pub(super) fn full_design_plan_merge_signoff() -> DesignPlanMergeSignoff {
    DesignPlanMergeSignoff {
        state: DesignPlanMergeSignoffState::Approved,
        proposal_id: "proposal_id".to_owned(),
        reviewed_pr_url: "reviewed_pr_url".to_owned(),
        reviewed_pr_head_sha: "reviewed_pr_head_sha".to_owned(),
        current_pr_head_sha: Some("current_pr_head_sha".to_owned()),
        in_scope_entry_count: 668,
        deferred_entry_count: 669,
        estimated_changed_files: 670,
        estimated_changed_lines: 671,
        size_signoff_required: true,
        size_note: Some("size_note".to_owned()),
        size_summary: "size_summary".to_owned(),
        scope_decisions: vec!["scope_decisions".to_owned()],
        approval_statement: "approval_statement".to_owned(),
        blocks_merge: true,
        merge_blocked_reason: Some("merge_blocked_reason".to_owned()),
    }
}

pub(super) fn full_project_design_doc_state() -> ProjectDesignDocState {
    ProjectDesignDocState::Broken {
        reason: "reason".to_owned(),
    }
}

pub(super) fn every_project_design_doc_state() -> Vec<ProjectDesignDocState> {
    vec![
        ProjectDesignDocState::NotSet,
        ProjectDesignDocState::Resolved {
            resolved: bare_resolved_design_doc(),
            workspace_path: None,
            web_url: "web_url".to_owned(),
            raw_content_url: None,
        },
        ProjectDesignDocState::Broken {
            reason: "reason".to_owned(),
        },
        ProjectDesignDocState::Resolved {
            resolved: full_resolved_design_doc(),
            workspace_path: Some("workspace_path".to_owned()),
            web_url: "web_url".to_owned(),
            raw_content_url: Some("raw_content_url".to_owned()),
        },
        ProjectDesignDocState::Broken {
            reason: "reason".to_owned(),
        },
    ]
}

pub(super) fn bare_resolved_design_doc() -> ResolvedDesignDoc {
    ResolvedDesignDoc {
        branch: "branch".to_owned(),
        fetch_ref: None,
        kind: bare_resolved_design_doc_kind(),
        path: "path".to_owned(),
        repo_remote_url: "repo_remote_url".to_owned(),
    }
}

pub(super) fn full_resolved_design_doc() -> ResolvedDesignDoc {
    ResolvedDesignDoc {
        branch: "branch".to_owned(),
        fetch_ref: Some("fetch_ref".to_owned()),
        kind: full_resolved_design_doc_kind(),
        path: "path".to_owned(),
        repo_remote_url: "repo_remote_url".to_owned(),
    }
}

pub(super) fn bare_resolved_design_doc_kind() -> ResolvedDesignDocKind {
    ResolvedDesignDocKind::SameProduct {
        product_id: "product_id".to_owned(),
    }
}

pub(super) fn full_resolved_design_doc_kind() -> ResolvedDesignDocKind {
    ResolvedDesignDocKind::External
}

pub(super) fn every_resolved_design_doc_kind() -> Vec<ResolvedDesignDocKind> {
    vec![
        ResolvedDesignDocKind::SameProduct {
            product_id: "product_id".to_owned(),
        },
        ResolvedDesignDocKind::OtherProduct {
            product_id: "product_id".to_owned(),
        },
        ResolvedDesignDocKind::External,
        ResolvedDesignDocKind::SameProduct {
            product_id: "product_id".to_owned(),
        },
        ResolvedDesignDocKind::OtherProduct {
            product_id: "product_id".to_owned(),
        },
    ]
}

pub(super) fn full_work_provenance() -> WorkProvenance {
    WorkProvenance {
        creator_kind: WorkProvenanceCreatorKind::LegacyUnknown,
        creator_label: "creator_label".to_owned(),
        created_at: "created_at".to_owned(),
        summary: "summary".to_owned(),
        availability: WorkProvenanceAvailability::Unavailable,
        parts: vec![full_work_provenance_part()],
        sources: vec![full_work_provenance_source()],
        creator_actor: Some("creator_actor".to_owned()),
        created_via: Some("created_via".to_owned()),
        reason: Some("reason".to_owned()),
        trigger: Some(full_creation_trigger()),
    }
}

pub(super) fn full_work_provenance_part() -> WorkProvenancePart {
    WorkProvenancePart::Timestamp {
        value: "value".to_owned(),
    }
}

pub(super) fn every_work_provenance_part() -> Vec<WorkProvenancePart> {
    vec![
        WorkProvenancePart::Text {
            text: "text".to_owned(),
        },
        WorkProvenancePart::Source {
            source_index: 0,
            label: "label".to_owned(),
        },
        WorkProvenancePart::Timestamp {
            value: "value".to_owned(),
        },
        WorkProvenancePart::Text {
            text: "text".to_owned(),
        },
        WorkProvenancePart::Source {
            source_index: 721,
            label: "label".to_owned(),
        },
        WorkProvenancePart::Timestamp {
            value: "value".to_owned(),
        },
    ]
}

pub(super) fn full_work_provenance_source() -> WorkProvenanceSource {
    WorkProvenanceSource::Thread {
        thread_id: "thread_id".to_owned(),
        message_id: Some("message_id".to_owned()),
        label: Some("label".to_owned()),
    }
}

pub(super) fn every_work_provenance_source() -> Vec<WorkProvenanceSource> {
    vec![
        WorkProvenanceSource::WorkItem {
            id: "id".to_owned(),
            short_id: None,
            product_id: None,
            product_slug: None,
            name: None,
            unavailable: false,
        },
        WorkProvenanceSource::Project {
            id: "id".to_owned(),
            name: None,
            product_id: None,
            unavailable: false,
        },
        WorkProvenanceSource::PullRequest {
            url: None,
            number: None,
            repo: None,
        },
        WorkProvenanceSource::PrComment {
            url: "url".to_owned(),
            comment_id: "comment_id".to_owned(),
        },
        WorkProvenanceSource::DigestEvent {
            event_id: "event_id".to_owned(),
            trigger_kind: None,
            handled_work_item_id: None,
            handled_work_item_short_id: None,
            handled_work_item_product_id: None,
            handled_work_item_name: None,
            handled_work_item_unavailable: false,
        },
        WorkProvenanceSource::Automation {
            automation_id: "automation_id".to_owned(),
            name: None,
            unavailable: false,
        },
        WorkProvenanceSource::ReviewBatch {
            batch_id: None,
            proposal_id: None,
            execution_id: None,
            phase: None,
            finding_count: None,
        },
        WorkProvenanceSource::SplitFollowup {
            relation: "relation".to_owned(),
            origin_work_item_id: None,
            origin_short_id: None,
            origin_product_id: None,
            origin_name: None,
            proposal_id: None,
            attention_id: None,
            idea_id: None,
            unavailable: false,
        },
        WorkProvenanceSource::CoordinatorChat {
            session_id: None,
            generation_id: None,
            message_id: None,
            sent_at: None,
            transport: None,
        },
        WorkProvenanceSource::WorkerExecution {
            execution_id: "execution_id".to_owned(),
            work_item_id: None,
        },
        WorkProvenanceSource::ExternalTracker {
            tracker_kind: "tracker_kind".to_owned(),
            canonical_id: "canonical_id".to_owned(),
            web_url: None,
        },
        WorkProvenanceSource::DesignDoc {
            path: "path".to_owned(),
            repo_remote_url: None,
            git_ref: None,
            web_url: None,
        },
        WorkProvenanceSource::CiBuild {
            number: None,
            url: None,
        },
        WorkProvenanceSource::Thread {
            thread_id: "thread_id".to_owned(),
            message_id: None,
            label: None,
        },
        WorkProvenanceSource::WorkItem {
            id: "id".to_owned(),
            short_id: Some(742),
            product_id: Some("product_id".to_owned()),
            product_slug: Some("product_slug".to_owned()),
            name: Some("name".to_owned()),
            unavailable: true,
        },
        WorkProvenanceSource::Project {
            id: "id".to_owned(),
            name: Some("name".to_owned()),
            product_id: Some("product_id".to_owned()),
            unavailable: true,
        },
        WorkProvenanceSource::PullRequest {
            url: Some("url".to_owned()),
            number: Some(752),
            repo: Some("repo".to_owned()),
        },
        WorkProvenanceSource::PrComment {
            url: "url".to_owned(),
            comment_id: "comment_id".to_owned(),
        },
        WorkProvenanceSource::DigestEvent {
            event_id: "event_id".to_owned(),
            trigger_kind: Some("trigger_kind".to_owned()),
            handled_work_item_id: Some("handled_work_item_id".to_owned()),
            handled_work_item_short_id: Some(759),
            handled_work_item_product_id: Some("handled_work_item_product_id".to_owned()),
            handled_work_item_name: Some("handled_work_item_name".to_owned()),
            handled_work_item_unavailable: true,
        },
        WorkProvenanceSource::Automation {
            automation_id: "automation_id".to_owned(),
            name: Some("name".to_owned()),
            unavailable: true,
        },
        WorkProvenanceSource::ReviewBatch {
            batch_id: Some("batch_id".to_owned()),
            proposal_id: Some("proposal_id".to_owned()),
            execution_id: Some("execution_id".to_owned()),
            phase: Some("phase".to_owned()),
            finding_count: Some(770),
        },
        WorkProvenanceSource::SplitFollowup {
            relation: "relation".to_owned(),
            origin_work_item_id: Some("origin_work_item_id".to_owned()),
            origin_short_id: Some(773),
            origin_product_id: Some("origin_product_id".to_owned()),
            origin_name: Some("origin_name".to_owned()),
            proposal_id: Some("proposal_id".to_owned()),
            attention_id: Some("attention_id".to_owned()),
            idea_id: Some("idea_id".to_owned()),
            unavailable: true,
        },
        WorkProvenanceSource::CoordinatorChat {
            session_id: Some("session_id".to_owned()),
            generation_id: Some("generation_id".to_owned()),
            message_id: Some("message_id".to_owned()),
            sent_at: Some("sent_at".to_owned()),
            transport: Some("transport".to_owned()),
        },
        WorkProvenanceSource::WorkerExecution {
            execution_id: "execution_id".to_owned(),
            work_item_id: Some("work_item_id".to_owned()),
        },
        WorkProvenanceSource::ExternalTracker {
            tracker_kind: "tracker_kind".to_owned(),
            canonical_id: "canonical_id".to_owned(),
            web_url: Some("web_url".to_owned()),
        },
        WorkProvenanceSource::DesignDoc {
            path: "path".to_owned(),
            repo_remote_url: Some("repo_remote_url".to_owned()),
            git_ref: Some("git_ref".to_owned()),
            web_url: Some("web_url".to_owned()),
        },
        WorkProvenanceSource::CiBuild {
            number: Some(794),
            url: Some("url".to_owned()),
        },
        WorkProvenanceSource::Thread {
            thread_id: "thread_id".to_owned(),
            message_id: Some("message_id".to_owned()),
            label: Some("label".to_owned()),
        },
    ]
}

pub(super) fn full_creation_trigger() -> CreationTrigger {
    CreationTrigger::IdeaGraduation {
        idea_id: "idea_id".to_owned(),
    }
}

pub(super) fn every_creation_trigger() -> Vec<CreationTrigger> {
    vec![
        CreationTrigger::DirectRequest {
            actor: "actor".to_owned(),
            created_via: "created_via".to_owned(),
        },
        CreationTrigger::ApprovedDesignPlan {
            design_task_id: "design_task_id".to_owned(),
            plan_proposal_id: None,
            approved_by: None,
            approved_at: None,
            design_doc: None,
            planner_run_id: None,
        },
        CreationTrigger::StoredDesignPlan {
            design_task_id: "design_task_id".to_owned(),
            plan_proposal_id: None,
            design_doc: None,
            planner_run_id: "planner_run_id".to_owned(),
        },
        CreationTrigger::DesignPlanner {
            design_task_id: None,
            planner_run_id: None,
            design_doc: None,
        },
        CreationTrigger::ProjectDesignSeed {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::ProjectPlanRecovery {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::DesignPostmortem {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::PostmortemFollowup {
            postmortem_task_id: "postmortem_task_id".to_owned(),
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::AutomationRun {
            automation_id: "automation_id".to_owned(),
        },
        CreationTrigger::MergeConflict {
            pr: bare_trigger_pull_request(),
            conflict_attempt_id: "conflict_attempt_id".to_owned(),
        },
        CreationTrigger::CiFailure {
            pr: bare_trigger_pull_request(),
            remediation_id: "remediation_id".to_owned(),
            head_sha: None,
            build: None,
        },
        CreationTrigger::ReviewFindings {
            pr: bare_trigger_pull_request(),
            review_batch_id: None,
            proposal_id: None,
            review_run_id: None,
            post_merge: false,
        },
        CreationTrigger::ReviewScopeGate {
            pr: bare_trigger_pull_request(),
            review_batch_id: None,
            proposal_id: None,
        },
        CreationTrigger::WorkerFollowupProposal {
            proposal_id: "proposal_id".to_owned(),
            origin_work_item_id: None,
        },
        CreationTrigger::AnsweredQuestionGroup {
            attention_group_id: "attention_group_id".to_owned(),
        },
        CreationTrigger::CoordinatorCandidate {
            candidate_id: "candidate_id".to_owned(),
        },
        CreationTrigger::GatekeeperAction {
            gatekeeper_event_id: "gatekeeper_event_id".to_owned(),
        },
        CreationTrigger::PreservedRevision {
            revision_id: "revision_id".to_owned(),
            chain_root_id: "chain_root_id".to_owned(),
        },
        CreationTrigger::StandingMergeRequest {
            pr: bare_trigger_pull_request(),
        },
        CreationTrigger::DeferredScope {
            origin_work_item_id: "origin_work_item_id".to_owned(),
            proposal_id: None,
        },
        CreationTrigger::PrerequisiteSplit {
            step: TriggerSplitStep::FileLimitSplit,
            origin_work_item_id: "origin_work_item_id".to_owned(),
            proposal_id: None,
        },
        CreationTrigger::CommentFeedback {
            comment_series_id: None,
            artifact_kind: None,
            artifact_id: None,
        },
        CreationTrigger::Progression {
            action: "action".to_owned(),
            source_work_item_id: "source_work_item_id".to_owned(),
        },
        CreationTrigger::FlagCleanup {
            flag: "flag".to_owned(),
        },
        CreationTrigger::ExternalTrackerImport {
            tracker_kind: "tracker_kind".to_owned(),
            canonical_id: "canonical_id".to_owned(),
            url: None,
        },
        CreationTrigger::IdeaGraduation {
            idea_id: "idea_id".to_owned(),
        },
        CreationTrigger::DirectRequest {
            actor: "actor".to_owned(),
            created_via: "created_via".to_owned(),
        },
        CreationTrigger::ApprovedDesignPlan {
            design_task_id: "design_task_id".to_owned(),
            plan_proposal_id: Some("plan_proposal_id".to_owned()),
            approved_by: Some("approved_by".to_owned()),
            approved_at: Some("approved_at".to_owned()),
            design_doc: Some(full_trigger_doc()),
            planner_run_id: Some("planner_run_id".to_owned()),
        },
        CreationTrigger::StoredDesignPlan {
            design_task_id: "design_task_id".to_owned(),
            plan_proposal_id: Some("plan_proposal_id".to_owned()),
            design_doc: Some(full_trigger_doc()),
            planner_run_id: "planner_run_id".to_owned(),
        },
        CreationTrigger::DesignPlanner {
            design_task_id: Some("design_task_id".to_owned()),
            planner_run_id: Some("planner_run_id".to_owned()),
            design_doc: Some(full_trigger_doc()),
        },
        CreationTrigger::ProjectDesignSeed {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::ProjectPlanRecovery {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::DesignPostmortem {
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::PostmortemFollowup {
            postmortem_task_id: "postmortem_task_id".to_owned(),
            project_id: "project_id".to_owned(),
        },
        CreationTrigger::AutomationRun {
            automation_id: "automation_id".to_owned(),
        },
        CreationTrigger::MergeConflict {
            pr: full_trigger_pull_request(),
            conflict_attempt_id: "conflict_attempt_id".to_owned(),
        },
        CreationTrigger::CiFailure {
            pr: full_trigger_pull_request(),
            remediation_id: "remediation_id".to_owned(),
            head_sha: Some("head_sha".to_owned()),
            build: Some(full_trigger_ci_build()),
        },
        CreationTrigger::ReviewFindings {
            pr: full_trigger_pull_request(),
            review_batch_id: Some("review_batch_id".to_owned()),
            proposal_id: Some("proposal_id".to_owned()),
            review_run_id: Some("review_run_id".to_owned()),
            post_merge: true,
        },
        CreationTrigger::ReviewScopeGate {
            pr: full_trigger_pull_request(),
            review_batch_id: Some("review_batch_id".to_owned()),
            proposal_id: Some("proposal_id".to_owned()),
        },
        CreationTrigger::WorkerFollowupProposal {
            proposal_id: "proposal_id".to_owned(),
            origin_work_item_id: Some("origin_work_item_id".to_owned()),
        },
        CreationTrigger::AnsweredQuestionGroup {
            attention_group_id: "attention_group_id".to_owned(),
        },
        CreationTrigger::CoordinatorCandidate {
            candidate_id: "candidate_id".to_owned(),
        },
        CreationTrigger::GatekeeperAction {
            gatekeeper_event_id: "gatekeeper_event_id".to_owned(),
        },
        CreationTrigger::PreservedRevision {
            revision_id: "revision_id".to_owned(),
            chain_root_id: "chain_root_id".to_owned(),
        },
        CreationTrigger::StandingMergeRequest {
            pr: full_trigger_pull_request(),
        },
        CreationTrigger::DeferredScope {
            origin_work_item_id: "origin_work_item_id".to_owned(),
            proposal_id: Some("proposal_id".to_owned()),
        },
        CreationTrigger::PrerequisiteSplit {
            step: TriggerSplitStep::Continuation,
            origin_work_item_id: "origin_work_item_id".to_owned(),
            proposal_id: Some("proposal_id".to_owned()),
        },
        CreationTrigger::CommentFeedback {
            comment_series_id: Some("comment_series_id".to_owned()),
            artifact_kind: Some("artifact_kind".to_owned()),
            artifact_id: Some("artifact_id".to_owned()),
        },
        CreationTrigger::Progression {
            action: "action".to_owned(),
            source_work_item_id: "source_work_item_id".to_owned(),
        },
        CreationTrigger::FlagCleanup {
            flag: "flag".to_owned(),
        },
        CreationTrigger::ExternalTrackerImport {
            tracker_kind: "tracker_kind".to_owned(),
            canonical_id: "canonical_id".to_owned(),
            url: Some("url".to_owned()),
        },
        CreationTrigger::IdeaGraduation {
            idea_id: "idea_id".to_owned(),
        },
    ]
}

pub(super) fn full_trigger_doc() -> TriggerDoc {
    TriggerDoc {
        repo_remote_url: Some("repo_remote_url".to_owned()),
        path: "path".to_owned(),
        git_ref: Some("git_ref".to_owned()),
    }
}

pub(super) fn bare_trigger_pull_request() -> TriggerPullRequest {
    TriggerPullRequest {
        url: None,
        number: None,
        repo: None,
    }
}

pub(super) fn full_trigger_pull_request() -> TriggerPullRequest {
    TriggerPullRequest {
        url: Some("url".to_owned()),
        number: Some(896),
        repo: Some("repo".to_owned()),
    }
}

pub(super) fn full_trigger_ci_build() -> TriggerCiBuild {
    TriggerCiBuild {
        number: Some(898),
        url: Some("url".to_owned()),
    }
}
