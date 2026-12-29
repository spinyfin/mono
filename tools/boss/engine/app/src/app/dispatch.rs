//! Frontend handler routing, shared by the ordered live lane and admitted reads.
use super::*;
use boss_engine_utils::heap_future::on_heap;

pub async fn dispatch_request(ctx: Dispatch, request: FrontendRequest, bulk_read: bool) {
    let attribution = boss_work_db::db_diagnostics::Attribution {
        verb: variant_name(&request),
        request_id: ctx.request_id.clone(),
        session_id: ctx.session_id.clone(),
        background: String::new(),
    };
    // Build the attributed future off this frame. `dispatch_attributed`'s first
    // poll still contains the per-verb match; constructing that future inline
    // here would put a copy of it on every connection's stack.
    attribution
        .scope(boss_engine_utils::heap_future::on_heap(|| {
            dispatch_attributed(ctx, request, bulk_read)
        }))
        .await;
}

#[inline(never)]
async fn dispatch_attributed(mut ctx: Dispatch, request: FrontendRequest, bulk_read: bool) {
    if read_admission::read_lane(&request) != read_admission::ReadLane::Ordered
        && !matches!(request, FrontendRequest::GetWorkTree { .. })
    {
        ctx.sink
            .view_reads
            .lock()
            .expect("view reads poisoned")
            .begin(&ctx.request_id, read_admission::key(&request));
    }
    if bulk_read {
        let connection = if matches!(
            request,
            FrontendRequest::ListProposals { .. }
                | FrontendRequest::GetWorkTree { .. }
                | FrontendRequest::GetWorkRuntimePatch { .. }
        ) {
            ctx.work_db.reader()
        } else {
            ctx.work_db.query_connection()
        };
        match connection {
            Ok(db) => ctx.work_db = Arc::new(db),
            Err(err) => {
                send_response(
                    &ctx.sink,
                    &ctx.request_id,
                    FrontendEvent::Error {
                        message: format!("opening read RPC connection: {err}"),
                    },
                );
                return;
            }
        }
    }
    // Build each handler future in a separate frame that returns before
    // polling. Box::pin(handler(..)) still reserves a stack temporary for
    // every arm in this unoptimised poll function, adding over a megabyte
    // of stack before the selected handler runs.
    let dispatch_fut: Pin<Box<dyn Future<Output = ()> + Send>> = match request {
        // This guard must precede every variant: background coordinator event
        // mutations are intercepted even when the variant has another handler.
        r if gatekeeper::is_event_mutation(&r)
            && ctx.server_state.classify_peer(ctx.peer_pid) == PeerClass::BackgroundCoordinator =>
        {
            on_heap(|| gatekeeper::handle(ctx, r))
        }
        r @ FrontendRequest::AbandonCiRemediation { .. } => {
            on_heap(|| ci_remediation::handle_abandon_ci_remediation(ctx, r))
        }
        r @ FrontendRequest::AbandonConflictResolution { .. } => {
            on_heap(|| conflict_resolution::handle_abandon_conflict_resolution(ctx, r))
        }
        r @ FrontendRequest::AcceptCandidate { .. } => on_heap(|| candidates::handle(ctx, r)),
        r @ FrontendRequest::AcceptDeferredScopeAttention { .. } => {
            on_heap(|| attentions::handle_accept_deferred_scope_attention(ctx, r))
        }
        r @ FrontendRequest::ActionAttentionGroup { .. } => {
            on_heap(|| attentions::handle_action_attention_group(ctx, r))
        }
        r @ FrontendRequest::AddDependency { .. } => {
            on_heap(|| dependencies::handle_add_dependency(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::AddGatekeeperHumanGate { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::AddHost { .. } => on_heap(|| hosts::handle_add_host(ctx, r)),
        r @ FrontendRequest::AddHostTag { .. } => on_heap(|| hosts::handle_add_host_tag(ctx, r)),
        r @ FrontendRequest::AnswerAttention { .. } => on_heap(|| attentions::handle_answer_attention(ctx, r)),
        r @ FrontendRequest::AnswerOperatorQuestion { .. } => on_heap(|| work_items::handle_operator_question(ctx, r)),
        r @ FrontendRequest::AuditProductEffort { .. } => on_heap(|| effort::handle_audit_product_effort(ctx, r)),
        r @ FrontendRequest::CancelCapture { .. } => on_heap(|| capture::handle_cancel_capture(ctx, r)),
        r @ FrontendRequest::CancelExecution { .. } => on_heap(|| executions::handle_cancel_execution(ctx, r)),
        r @ FrontendRequest::CaptureStatus { .. } => on_heap(|| capture::handle_capture_status(ctx, r)),
        r @ FrontendRequest::CaptureSubmit { .. } => on_heap(|| capture::handle_capture_submit(ctx, r)),
        r @ FrontendRequest::CaptureUploadSourceChunk { .. } => {
            on_heap(|| capture::handle_capture_upload_source_chunk(ctx, r))
        }
        r @ FrontendRequest::CaptureWatch { .. } => on_heap(|| capture::handle_capture_watch(ctx, r)),
        r @ FrontendRequest::ClassifyCiRemediation { .. } => {
            on_heap(|| ci_remediation::handle_classify_ci_remediation(ctx, r))
        }
        r @ FrontendRequest::ClearPredecessor { .. } => on_heap(|| clear_predecessor::handle(ctx, r)),
        r @ FrontendRequest::CommentsApproveEdit { .. } => on_heap(|| comments::handle_comments_proposed_edit(ctx, r)),
        r @ FrontendRequest::CommentsBannerState { .. } => on_heap(|| comments::handle_comments_banner_state(ctx, r)),
        r @ FrontendRequest::CommentsCreate { .. } => on_heap(|| comments::handle_comments_create(ctx, r)),
        r @ FrontendRequest::CommentsDismiss { .. } => on_heap(|| comments::handle_comments_dismiss(ctx, r)),
        r @ FrontendRequest::CommentsDismissEdit { .. } => on_heap(|| comments::handle_comments_proposed_edit(ctx, r)),
        r @ FrontendRequest::CommentsGet { .. } => on_heap(|| comments::handle_comments_get(ctx, r)),
        r @ FrontendRequest::CommentsList { .. } => on_heap(|| comments::handle_comments_list(ctx, r)),
        r @ FrontendRequest::CommentsPostAnswer { .. } => on_heap(|| comments::handle_comments_post_answer(ctx, r)),
        r @ FrontendRequest::CommentsPostFollowup { .. } => on_heap(|| comments::handle_comments_post_followup(ctx, r)),
        r @ FrontendRequest::CommentsRecordGuideOutcome { .. } => {
            on_heap(|| comments::handle_comments_record_guide_outcome(ctx, r))
        }
        r @ FrontendRequest::CommentsResolve { .. } => on_heap(|| comments::handle_comments_resolve(ctx, r)),
        r @ FrontendRequest::CommentsReviseDoc { .. } => on_heap(|| comments::handle_comments_revise_doc(ctx, r)),
        r @ FrontendRequest::CommentsSetIntent { .. } => on_heap(|| comments::handle_comments_set_intent(ctx, r)),
        r @ FrontendRequest::CommentsSetStatus { .. } => on_heap(|| comments::handle_comments_set_status(ctx, r)),
        r @ FrontendRequest::CommentsUpdateAnchor { .. } => on_heap(|| comments::handle_comments_update_anchor(ctx, r)),
        r @ FrontendRequest::CoordinatorChat { .. } => on_heap(|| coordinator_chat::handle_coordinator_chat(ctx, r)),
        r @ FrontendRequest::CoordinatorThreads { .. } => {
            on_heap(|| coordinator_threads_cli::handle_coordinator_threads(ctx, r))
        }
        r @ FrontendRequest::CreateAttention { .. } => on_heap(|| attentions::handle_create_attention(ctx, r)),
        r @ FrontendRequest::CreateAttentionItem { .. } => on_heap(|| attentions::handle_create_attention_item(ctx, r)),
        r @ FrontendRequest::CreateAutomation { .. } => on_heap(|| automations::handle_create_automation(ctx, r)),
        r @ FrontendRequest::CreateAutomationTask { .. } => {
            on_heap(|| automations::handle_create_automation_task(ctx, r))
        }
        r @ FrontendRequest::CreateChore { .. } => on_heap(|| work_items::handle_create_chore(ctx, r)),
        r @ FrontendRequest::CreateDecision { .. } => on_heap(|| decisions::handle_create_decision(ctx, r)),
        r @ FrontendRequest::CreateExecution { .. } => on_heap(|| executions::handle_create_execution(ctx, r)),
        r @ FrontendRequest::CreateIdea { .. } => on_heap(|| ideas::handle_create_idea(ctx.into_catalog(), r)),
        r @ FrontendRequest::CreateInvestigation { .. } => on_heap(|| work_items::handle_create_investigation(ctx, r)),
        r @ FrontendRequest::CreateManyChores { .. } => on_heap(|| work_items::handle_create_many_chores(ctx, r)),
        r @ FrontendRequest::CreateManyTasks { .. } => on_heap(|| work_items::handle_create_many_tasks(ctx, r)),
        r @ FrontendRequest::CreateProduct { .. } => on_heap(|| products::handle_create_product(ctx.into_catalog(), r)),
        r @ FrontendRequest::CreateProject { .. } => on_heap(|| projects::handle_create_project(ctx.into_catalog(), r)),
        r @ FrontendRequest::CreateRevision { .. } => on_heap(|| work_items::handle_create_revision(ctx, r)),
        r @ FrontendRequest::CreateRun { .. } => on_heap(|| executions::handle_create_run(ctx, r)),
        r @ FrontendRequest::CreateTask { .. } => on_heap(|| work_items::handle_create_task(ctx, r)),
        r @ FrontendRequest::CreateTaskFromDeferredScopeAttention { .. } => {
            on_heap(|| attentions::handle_create_task_from_deferred_scope_attention(ctx, r))
        }
        r @ FrontendRequest::DebugLiveStatusPipeline => {
            on_heap(|| live_status::handle_debug_live_status_pipeline(ctx, r))
        }
        r @ FrontendRequest::DeleteAutomation { .. } => on_heap(|| automations::handle_delete_automation(ctx, r)),
        r @ FrontendRequest::DeleteIdea { .. } => on_heap(|| ideas::handle_delete_idea(ctx.into_catalog(), r)),
        r @ FrontendRequest::DeleteWorkItem { .. } => on_heap(|| work_items::handle_delete_work_item(ctx, r)),
        r @ FrontendRequest::DisableAutomation { .. } => on_heap(|| automations::handle_disable_automation(ctx, r)),
        r @ FrontendRequest::DismissAttention { .. } => on_heap(|| attentions::handle_dismiss_attention(ctx, r)),
        r @ FrontendRequest::DismissOperatorQuestion { .. } => on_heap(|| work_items::handle_operator_question(ctx, r)),
        r @ FrontendRequest::DownloadCaptureResultChunk { .. } => {
            on_heap(|| capture::handle_download_capture_result_chunk(ctx, r))
        }
        r @ FrontendRequest::EnableAutomation { .. } => on_heap(|| automations::handle_enable_automation(ctx, r)),
        r @ FrontendRequest::EngineResponse { .. } => on_heap(|| sessions::handle_engine_response(ctx, r)),
        r @ FrontendRequest::EvaluateDispatchAdmission { .. } => {
            on_heap(|| executions::handle_evaluate_dispatch_admission(ctx, r))
        }
        r @ FrontendRequest::EvaluateEditorialRules { .. } => {
            on_heap(|| products::handle_evaluate_editorial_rules(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::ExecutionTranscript { .. } => on_heap(|| executions::handle_execution_transcript(ctx, r)),
        r @ FrontendRequest::FeatureFlagCleanup { .. } => on_heap(|| engine_meta::flag_cleanup::handle(ctx, r)),
        r @ FrontendRequest::FindWorkItemsByPr { .. } => on_heap(|| work_items::handle_find_work_items_by_pr(ctx, r)),
        r @ FrontendRequest::FixNonBlockingReviewFindings { .. } => {
            on_heap(|| non_blocking_review_routing::handle_fix_non_blocking_review_findings(ctx, r))
        }
        r @ FrontendRequest::FocusWorkerPane { .. } => on_heap(|| panes::handle_focus_worker_pane(ctx, r)),
        r @ FrontendRequest::FollowUpNonBlockingReviewFindings { .. } => {
            on_heap(|| non_blocking_review_routing::handle_follow_up_non_blocking_review_findings(ctx, r))
        }
        r @ FrontendRequest::GatekeeperBossBug { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::GenerateReviewGuide { .. } => {
            on_heap(|| review_guide::handle_generate_review_guide(ctx, r))
        }
        r @ FrontendRequest::GetActivityFeed { .. } => {
            on_heap(|| activity::handle_get_activity_feed(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetAttentionGroup { .. } => on_heap(|| attentions::handle_get_attention_group(ctx, r)),
        r @ FrontendRequest::GetAttentionItem { .. } => on_heap(|| attentions::handle_get_attention_item(ctx, r)),
        r @ FrontendRequest::GetAttentionReport { .. } => {
            on_heap(|| attention_report::handle_get_attention_report(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetAutomation { .. } => on_heap(|| automations::handle_get_automation(ctx, r)),
        r @ FrontendRequest::GetAutomationOpenTaskCount { .. } => {
            on_heap(|| automations::handle_get_automation_open_task_count(ctx, r))
        }
        r @ FrontendRequest::GetAutomationState => on_heap(|| engine_meta::handle_get_automation_state(ctx, r)),
        r @ FrontendRequest::GetCiBudget { .. } => on_heap(|| ci_remediation::handle_get_ci_budget(ctx, r)),
        r @ FrontendRequest::GetCiRemediation { .. } => on_heap(|| ci_remediation::handle_get_ci_remediation(ctx, r)),
        r @ FrontendRequest::GetCodexSolPercentage => on_heap(|| engine_meta::handle_codex_sol_percentage(ctx, r)),
        r @ FrontendRequest::GetConditions => on_heap(|| conditions::handle_get_conditions(ctx, r)),
        r @ FrontendRequest::GetConflictHotspots { .. } => {
            on_heap(|| conflict_resolution::handle_get_conflict_hotspots(ctx, r))
        }
        r @ FrontendRequest::GetConflictResolution { .. } => {
            on_heap(|| conflict_resolution::handle_get_conflict_resolution(ctx, r))
        }
        r @ FrontendRequest::GetConflictRules { .. } => on_heap(|| conflict_rules::handle_get_conflict_rules(ctx, r)),
        r @ FrontendRequest::GetCoordinatorConversation(_) => {
            on_heap(|| coordinator_conversation::handle_get_coordinator_conversation(ctx, r))
        }
        r @ FrontendRequest::GetCoordinatorHandoff { .. } => {
            on_heap(|| coordinator_handoff::handle_get_coordinator_handoff(ctx, r))
        }
        r @ FrontendRequest::GetCostWindowReport { .. } => {
            on_heap(|| cost::handle_get_cost_window_report(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetDecision { .. } => on_heap(|| decisions::handle_get_decision(ctx, r)),
        r @ FrontendRequest::GetDispatchConcurrency => on_heap(|| engine_meta::handle_get_dispatch_concurrency(ctx, r)),
        r @ FrontendRequest::GetDispatchFocus => on_heap(|| dispatch_focus::handle_get_dispatch_focus(ctx, r)),
        r @ FrontendRequest::GetDispatchState => on_heap(|| engine_meta::handle_get_dispatch_state(ctx, r)),
        r @ FrontendRequest::GetDoneHistory { .. } => on_heap(|| done_history::handle(ctx, r)),
        r @ FrontendRequest::GetDriverQuotaUsage { .. } => {
            on_heap(|| engine_meta::handle_get_driver_quota_usage(ctx, r))
        }
        r @ FrontendRequest::GetDriverTrafficSplit => on_heap(|| engine_meta::handle_get_driver_traffic_split(ctx, r)),
        r @ FrontendRequest::GetEngineHealth => on_heap(|| engine_meta::handle_get_engine_health(ctx, r)),
        r @ FrontendRequest::GetEnginePoolConfig => on_heap(|| engine_meta::handle_get_engine_pool_config(ctx, r)),
        r @ FrontendRequest::GetEngineVersion => on_heap(|| engine_meta::handle_get_engine_version(ctx, r)),
        r @ FrontendRequest::GetExecution { .. } => on_heap(|| executions::handle_get_execution(ctx, r)),
        r @ FrontendRequest::GetExecutionLaunchPrompt { .. } => {
            on_heap(|| executions::handle_get_execution_launch_prompt(ctx, r))
        }
        r @ FrontendRequest::GetExperimentOutcomes { .. } => {
            on_heap(|| cost::handle_get_experiment_outcomes(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetFindingDispositionReport { .. } => {
            on_heap(|| cost::handle_finding_disposition_report(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetGatekeeperDigest { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::GetGatekeeperEvent { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::GetGatekeeperPrFile { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::GetHost { .. } => on_heap(|| hosts::handle_get_host(ctx, r)),
        r @ FrontendRequest::GetIdea { .. } => on_heap(|| ideas::handle_get_idea(ctx.into_catalog(), r)),
        r @ FrontendRequest::GetMergeClickHistory { .. } => {
            on_heap(|| merge_click_history::handle_get_merge_click_history(ctx, r))
        }
        r @ FrontendRequest::GetNonBlockingReviewFindings { .. } => {
            on_heap(|| non_blocking_review_routing::handle_get_non_blocking_review_findings(ctx, r))
        }
        r @ FrontendRequest::GetOffsiteBackup => on_heap(|| engine_meta::handle_get_offsite_backup(ctx, r)),
        r @ FrontendRequest::GetPrBody { .. } => on_heap(|| pr_status::handle_get_pr_body(ctx, r)),
        r @ FrontendRequest::GetPrChecks { .. } => on_heap(|| pr_status::handle_get_pr_checks(ctx, r)),
        r @ FrontendRequest::GetPrDiff { .. } => on_heap(|| pr_diff::handle_get_pr_diff(ctx, r)),
        r @ FrontendRequest::GetPrFileContents { .. } => on_heap(|| pr_file_contents::handle(ctx, r)),
        r @ FrontendRequest::GetPrStatus { .. } => on_heap(|| pr_status::handle_get_pr_status(ctx, r)),
        r @ FrontendRequest::GetProductDesignDoc { .. } => {
            on_heap(|| design_docs::handle_get_product_design_doc(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::GetQuotaCalibration { .. } => {
            on_heap(|| quota_calibration::handle_get_quota_calibration(ctx, r))
        }
        r @ FrontendRequest::GetReviewDrivers => on_heap(|| engine_meta::handle_get_review_drivers(ctx, r)),
        r @ FrontendRequest::GetReviewGuideContent { .. } => {
            on_heap(|| review_guide::handle_get_review_guide_content(ctx, r))
        }
        r @ FrontendRequest::GetReviewGuideSummary { .. } => {
            on_heap(|| review_guide::handle_get_review_guide_summary(ctx, r))
        }
        r @ FrontendRequest::GetReviewYieldReport(_) => {
            on_heap(|| cost::handle_get_review_yield_report(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetRun { .. } => on_heap(|| executions::handle_get_run(ctx, r)),
        r @ FrontendRequest::GetRunHistory(_) => on_heap(|| cost::handle_get_run_history(ctx.into_reporting(), r)),
        r @ FrontendRequest::GetSelectedProduct => on_heap(|| selected_product::handle_get_selected_product(ctx, r)),
        r @ FrontendRequest::GetSettings => on_heap(|| engine_meta::handle_get_settings(ctx, r)),
        r @ FrontendRequest::GetSolComparisonReport { .. } => {
            on_heap(|| engine_meta::handle_sol_comparison_report(ctx, r))
        }
        r @ FrontendRequest::GetStuckReport { .. } => on_heap(|| cost::handle_stuck_report(ctx.into_reporting(), r)),
        r @ FrontendRequest::GetTaskRuntime { .. } => on_heap(|| executions::handle_get_task_runtime(ctx, r)),
        r @ FrontendRequest::GetTokenUsageRows(_) => {
            on_heap(|| cost::handle_get_token_usage_rows(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetTokenUsageSeries(_) => {
            on_heap(|| cost::handle_get_token_usage_series(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetTokenUsageStageBreakdown(_) => {
            on_heap(|| cost::handle_get_token_usage_stage_breakdown(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetTopCostConsumers { .. } => {
            on_heap(|| cost::handle_get_top_cost_consumers(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetWorkItem { .. } => on_heap(|| work_items::handle_get_work_item(ctx, r)),
        r @ FrontendRequest::GetWorkItemByShortId { .. } => {
            on_heap(|| work_items::handle_get_work_item_by_short_id(ctx, r))
        }
        r @ FrontendRequest::GetWorkItemCostReport { .. } => {
            on_heap(|| cost::handle_get_work_item_cost_report(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetWorkItemHistory { .. } => {
            on_heap(|| history::handle_get_work_item_history(ctx.into_reporting(), r))
        }
        r @ FrontendRequest::GetWorkRepositoryUrls { .. } => on_heap(|| done_history::handle(ctx, r)),
        r @ FrontendRequest::GetWorkRuntimePatch { .. } => {
            on_heap(|| work_items::handle_get_work_runtime_patch(ctx, r))
        }
        r @ FrontendRequest::GetWorkTree { .. } => on_heap(|| work_items::handle_get_work_tree(ctx, r)),
        r @ FrontendRequest::GetWorkerContext { .. } => on_heap(|| context::handle_get_worker_context(ctx, r)),
        r @ FrontendRequest::GitHubAuthCancel => on_heap(|| github_auth::handle_git_hub_auth_cancel(ctx, r)),
        r @ FrontendRequest::GitHubAuthDisconnect => on_heap(|| github_auth::handle_git_hub_auth_disconnect(ctx, r)),
        r @ FrontendRequest::GitHubAuthStart => on_heap(|| github_auth::handle_git_hub_auth_start(ctx, r)),
        r @ FrontendRequest::GitHubAuthStatus => on_heap(|| github_auth::handle_git_hub_auth_status(ctx, r)),
        r @ FrontendRequest::GraduateIdea { .. } => on_heap(|| ideas::handle_graduate_idea(ctx.into_catalog(), r)),
        r @ FrontendRequest::GrantCiFixAttempt(_) => on_heap(|| ci_remediation::handle_grant_ci_fix_attempt(ctx, r)),
        r @ FrontendRequest::HoldRun { .. } => on_heap(|| executions::handle_hold_run(ctx, r)),
        r @ FrontendRequest::InterruptWorkerPane { .. } => on_heap(|| panes::handle_interrupt_worker_pane(ctx, r)),
        r @ FrontendRequest::KickPrReconcilers => on_heap(|| engine_meta::handle_kick_pr_reconcilers(ctx, r)),
        r @ FrontendRequest::LinkWorkItemExternalRef { .. } => {
            on_heap(|| external_tracker::handle_link_work_item_external_ref(ctx, r))
        }
        r @ FrontendRequest::ListAnswerAgentRuns { .. } => on_heap(|| comments::handle_list_answer_agent_runs(ctx, r)),
        r @ FrontendRequest::ListAttachments { .. } => on_heap(|| attachments::handle_list_attachments(ctx, r)),
        r @ FrontendRequest::ListAttachmentsForWorkItem { .. } => {
            on_heap(|| attachments::handle_list_attachments_for_work_item(ctx, r))
        }
        r @ FrontendRequest::ListAttentionGroups { .. } => on_heap(|| attentions::handle_list_attention_groups(ctx, r)),
        r @ FrontendRequest::ListAttentionItems { .. } => on_heap(|| attentions::handle_list_attention_items(ctx, r)),
        r @ FrontendRequest::ListAttentionItemsForWorkItem { .. } => {
            on_heap(|| attentions::handle_list_attention_items_for_work_item(ctx, r))
        }
        r @ FrontendRequest::ListAttentionMerges { .. } => on_heap(|| attentions::handle_list_attention_merges(ctx, r)),
        r @ FrontendRequest::ListAutomationDedupSuppressions { .. } => {
            on_heap(|| automations::handle_list_automation_dedup_suppressions(ctx, r))
        }
        r @ FrontendRequest::ListAutomationRuns { .. } => on_heap(|| automations::handle_list_automation_runs(ctx, r)),
        r @ FrontendRequest::ListAutomationTasks { .. } => {
            on_heap(|| automations::handle_list_automation_tasks(ctx, r))
        }
        r @ FrontendRequest::ListAutomations { .. } => on_heap(|| automations::handle_list_automations(ctx, r)),
        r @ FrontendRequest::ListCandidates { .. } => on_heap(|| candidates::handle(ctx, r)),
        r @ FrontendRequest::ListChores { .. } => on_heap(|| work_items::handle_list_chores(ctx, r)),
        r @ FrontendRequest::ListCiRemediations { .. } => {
            on_heap(|| ci_remediation::handle_list_ci_remediations(ctx, r))
        }
        r @ FrontendRequest::ListConflictResolutions { .. } => {
            on_heap(|| conflict_resolution::handle_list_conflict_resolutions(ctx, r))
        }
        r @ FrontendRequest::ListCoordinatorGuidance { .. } => {
            on_heap(|| coordinator_guidance::handle_list_coordinator_guidance(ctx, r))
        }
        r @ FrontendRequest::ListCriticalPriorityRequests => on_heap(|| critical_requests::handle(ctx, r)),
        r @ FrontendRequest::ListDecisions { .. } => on_heap(|| decisions::handle_list_decisions(ctx, r)),
        r @ FrontendRequest::ListDeferredScopeAttentions { .. } => {
            on_heap(|| attentions::handle_list_deferred_scope_attentions(ctx, r))
        }
        r @ FrontendRequest::ListDependencies { .. } => {
            on_heap(|| dependencies::handle_list_dependencies(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::ListDependenciesDetailed { .. } => {
            on_heap(|| dependencies::handle_list_dependencies_detailed(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::ListEditorialActions { .. } => {
            on_heap(|| automations::handle_list_editorial_actions(ctx, r))
        }
        r @ FrontendRequest::ListEngineAttempts { .. } => on_heap(|| executions::handle_list_engine_attempts(ctx, r)),
        r @ FrontendRequest::ListExecutions { .. } => on_heap(|| executions::handle_list_executions(ctx, r)),
        r @ FrontendRequest::ListFeatureFlags => on_heap(|| engine_meta::handle_list_feature_flags(ctx, r)),
        r @ FrontendRequest::ListHostedPaneStatuses => on_heap(|| panes::handle_list_hosted_pane_statuses(ctx, r)),
        r @ FrontendRequest::ListHosts => on_heap(|| hosts::handle_list_hosts(ctx, r)),
        r @ FrontendRequest::ListIdeas { .. } => on_heap(|| ideas::handle_list_ideas(ctx.into_catalog(), r)),
        r @ FrontendRequest::ListLiveStatusDisabledSlots => {
            on_heap(|| live_status::handle_list_live_status_disabled_slots(ctx, r))
        }
        r @ FrontendRequest::ListOperatorQuestions { .. } => on_heap(|| work_items::handle_operator_question(ctx, r)),
        r @ FrontendRequest::ListPlannerRuns { .. } => on_heap(|| planner_ops::handle_list_planner_runs(ctx, r)),
        r @ FrontendRequest::ListProductDesignDocs { .. } => {
            on_heap(|| design_docs::handle_list_product_design_docs(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::ListProducts => on_heap(|| products::handle_list_products(ctx.into_catalog(), r)),
        r @ FrontendRequest::ListProjects { .. } => on_heap(|| projects::handle_list_projects(ctx.into_catalog(), r)),
        r @ FrontendRequest::ListProposals { .. } => on_heap(|| proposals::handle_list_proposals(ctx, r)),
        r @ FrontendRequest::ListRevisions { .. } => on_heap(|| work_items::handle_list_revisions(ctx, r)),
        r @ FrontendRequest::ListRuns { .. } => on_heap(|| executions::handle_list_runs(ctx, r)),
        r @ FrontendRequest::ListTaskFieldAudit { .. } => on_heap(|| work_items::handle_list_task_field_audit(ctx, r)),
        r @ FrontendRequest::ListTasks { .. } => on_heap(|| work_items::handle_list_tasks(ctx, r)),
        r @ FrontendRequest::ListTmuxWorkerStatuses => on_heap(|| panes::handle_list_tmux_worker_statuses(ctx, r)),
        r @ FrontendRequest::ListWorkerLiveStates => on_heap(|| panes::handle_list_worker_live_states(ctx, r)),
        r @ FrontendRequest::MarkCiRemediationFailed { .. } => {
            on_heap(|| ci_remediation::handle_mark_ci_remediation_failed(ctx, r))
        }
        r @ FrontendRequest::MarkCiRemediationNoop { .. } => {
            on_heap(|| ci_remediation::handle_mark_ci_remediation_noop(ctx, r))
        }
        r @ FrontendRequest::MarkCiRemediationRetriggered { .. } => {
            on_heap(|| ci_remediation::handle_mark_ci_remediation_retriggered(ctx, r))
        }
        r @ FrontendRequest::MarkCiRemediationSucceededViaRebase { .. } => {
            on_heap(|| ci_remediation::handle_mark_ci_remediation_succeeded_via_rebase(ctx, r))
        }
        r @ FrontendRequest::MarkConflictResolutionFailed { .. } => {
            on_heap(|| conflict_resolution::handle_mark_conflict_resolution_failed(ctx, r))
        }
        r @ FrontendRequest::MergeWhenReady { .. } => on_heap(|| review::handle_merge_when_ready(ctx, r)),
        r @ FrontendRequest::MetricsListLive => on_heap(|| metrics::handle_metrics_list_live(ctx, r)),
        r @ FrontendRequest::MetricsReset { .. } => on_heap(|| metrics::handle_metrics_reset(ctx, r)),
        r @ FrontendRequest::MetricsShowLive { .. } => on_heap(|| metrics::handle_metrics_show_live(ctx, r)),
        r @ FrontendRequest::MoveWorkItemOnBoard { .. } => {
            on_heap(|| work_items::handle_move_work_item_on_board(ctx, r))
        }
        r @ FrontendRequest::OpenDocument { .. } => on_heap(|| panes::handle_open_document(ctx, r)),
        r @ FrontendRequest::OpenLiveWorkspaceTerminal { .. } => {
            on_heap(|| review::handle_open_live_workspace_terminal(ctx, r))
        }
        r @ FrontendRequest::OpenReviewTerminal { .. } => on_heap(|| review::handle_open_review_terminal(ctx, r)),
        r @ FrontendRequest::ParkWorkItem { .. } => on_heap(|| work_items::handle_park_work_item(ctx, r)),
        r @ FrontendRequest::PlanProject { .. } => on_heap(|| planner_ops::handle_plan_project(ctx, r)),
        r @ FrontendRequest::PreviewDriverTrafficLevel { .. } => {
            on_heap(|| engine_meta::handle_preview_driver_traffic_level(ctx, r))
        }
        r @ FrontendRequest::ProbeRun { .. } => on_heap(|| executions::handle_probe_run(ctx, r)),
        r @ FrontendRequest::ProbeStatus { .. } => on_heap(|| executions::handle_probe_status(ctx, r)),
        r @ FrontendRequest::QueryExecutions { .. } => on_heap(|| executions::handle_query_executions(ctx, r)),
        r @ FrontendRequest::ReadCiJobLog { .. } => on_heap(|| ci_jobs::handle_read_ci_job_log(ctx, r)),
        r @ FrontendRequest::ReapRun { .. } => on_heap(|| executions::handle_reap_run(ctx, r)),
        r @ FrontendRequest::RecheckPrChecks { .. } => on_heap(|| pr_status::handle_recheck_pr_checks(ctx, r)),
        r @ FrontendRequest::RecheckWorkerLiveness { .. } => on_heap(|| panes::handle_recheck_worker_liveness(ctx, r)),
        r @ FrontendRequest::RecordEffortEscalation { .. } => {
            on_heap(|| effort::handle_record_effort_escalation(ctx, r))
        }
        r @ FrontendRequest::RecordProducerSideConflict { .. } => {
            on_heap(|| conflict_resolution::handle_record_producer_side_conflict(ctx, r))
        }
        r @ FrontendRequest::RecreateCoordinator { .. } => on_heap(|| sessions::handle_recreate_coordinator(ctx, r)),
        r @ FrontendRequest::RegisterAppSession => on_heap(|| sessions::handle_register_app_session(ctx, r)),
        r @ FrontendRequest::RegisterCapabilities { .. } => {
            on_heap(|| engine_meta::handle_register_capabilities(ctx, r))
        }
        r @ FrontendRequest::RejectCandidate { .. } => on_heap(|| candidates::handle(ctx, r)),
        r @ FrontendRequest::ReleaseHoldRun { .. } => on_heap(|| executions::handle_release_hold_run(ctx, r)),
        r @ FrontendRequest::ReleaseProject { .. } => on_heap(|| planner_ops::handle_release_project(ctx, r)),
        r @ FrontendRequest::ReleaseReviewTerminal { .. } => on_heap(|| review::handle_release_review_terminal(ctx, r)),
        r @ FrontendRequest::RemoveDependency { .. } => {
            on_heap(|| dependencies::handle_remove_dependency(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::RemoveHost { .. } => on_heap(|| hosts::handle_remove_host(ctx, r)),
        r @ FrontendRequest::RemoveHostTag { .. } => on_heap(|| hosts::handle_remove_host_tag(ctx, r)),
        r @ FrontendRequest::ReorderProjectTasks { .. } => {
            on_heap(|| projects::handle_reorder_project_tasks(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::RepairMisfiledItem { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::ReportCoordinatorDraftState { .. } => {
            on_heap(|| coordinator_auto_upgrade::handle_report_coordinator_draft_state(ctx, r))
        }
        r @ FrontendRequest::ReportSelectedProduct { .. } => {
            on_heap(|| selected_product::handle_report_selected_product(ctx, r))
        }
        r @ FrontendRequest::RequestCriticalPriority { .. } => on_heap(|| critical_requests::handle(ctx, r)),
        r @ FrontendRequest::RequestExecution { .. } => on_heap(|| executions::handle_request_execution(ctx, r)),
        r @ FrontendRequest::RequestWorkerPaneAttach { .. } => {
            on_heap(|| panes::handle_request_worker_pane_attach(ctx, r))
        }
        r @ FrontendRequest::ResearchWorkspace { .. } => {
            on_heap(|| research_workspace::handle_research_workspace(ctx, r))
        }
        r @ FrontendRequest::ResolveCriticalPriorityRequest { .. } => on_heap(|| critical_requests::handle(ctx, r)),
        r @ FrontendRequest::ResolveExecutionLabels { .. } => {
            on_heap(|| executions::handle_resolve_execution_labels(ctx, r))
        }
        r @ FrontendRequest::ResolveGatekeeperEvent { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::ResolveProjectDesignDoc { .. } => {
            on_heap(|| projects::handle_resolve_project_design_doc(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::RestoreCandidate { .. } => on_heap(|| candidates::handle(ctx, r)),
        r @ FrontendRequest::RestoreWorkItem { .. } => on_heap(|| work_items::handle_restore_work_item(ctx, r)),
        r @ FrontendRequest::RetirePane { .. } => on_heap(|| panes::handle_retire_pane(ctx, r)),
        r @ FrontendRequest::RetryCiJob { .. } => on_heap(|| ci_jobs::handle_retry_ci_job(ctx, r)),
        r @ FrontendRequest::RetryCiRemediation { .. } => {
            on_heap(|| ci_remediation::handle_retry_ci_remediation(ctx, r))
        }
        r @ FrontendRequest::RetryConflictResolution { .. } => {
            on_heap(|| conflict_resolution::handle_retry_conflict_resolution(ctx, r))
        }
        r @ FrontendRequest::RetryReviewGuide { .. } => on_heap(|| review_guide::handle_retry_review_guide(ctx, r)),
        r @ FrontendRequest::RevealWorkItem { .. } => on_heap(|| work_items::handle_reveal_work_item(ctx, r)),
        r @ FrontendRequest::RevokeDecision { .. } => on_heap(|| decisions::handle_revoke_decision(ctx, r)),
        r @ FrontendRequest::RunAutomation { .. } => on_heap(|| automations::handle_run_automation(ctx, r)),
        r @ FrontendRequest::SendInputToWorker { .. } => on_heap(|| panes::handle_send_input_to_worker(ctx, r)),
        r @ FrontendRequest::SetAutomationPaused { .. } => {
            on_heap(|| engine_meta::handle_set_automation_paused(ctx, r))
        }
        r @ FrontendRequest::SetBedrockMaxWorkers { .. } => {
            on_heap(|| engine_meta::handle_set_bedrock_max_workers(ctx, r))
        }
        r @ FrontendRequest::SetBedrockMonthlyBudget { .. } => {
            on_heap(|| engine_meta::handle_set_bedrock_monthly_budget(ctx, r))
        }
        r @ FrontendRequest::SetCiBudget { .. } => on_heap(|| ci_remediation::handle_set_ci_budget(ctx, r)),
        r @ FrontendRequest::SetCodexSolPercentage { .. } => {
            on_heap(|| engine_meta::handle_codex_sol_percentage(ctx, r))
        }
        r @ FrontendRequest::SetCoordinatorHandoff { .. } => {
            on_heap(|| coordinator_handoff::handle_set_coordinator_handoff(ctx, r))
        }
        r @ FrontendRequest::SetDispatchConcurrency { .. } => {
            on_heap(|| engine_meta::handle_set_dispatch_concurrency(ctx, r))
        }
        r @ FrontendRequest::SetDispatchPaused { .. } => on_heap(|| engine_meta::handle_set_dispatch_paused(ctx, r)),
        r @ FrontendRequest::SetDriverPacingOverride { .. } => {
            on_heap(|| engine_meta::handle_set_driver_pacing_override(ctx, r))
        }
        r @ FrontendRequest::SetDriverTrafficLevel { .. } => {
            on_heap(|| engine_meta::handle_set_driver_traffic_level(ctx, r))
        }
        r @ FrontendRequest::SetDriverTrafficSplit { .. } => {
            on_heap(|| engine_meta::handle_set_driver_traffic_split(ctx, r))
        }
        r @ FrontendRequest::SetExperimentState { .. } => on_heap(|| engine_meta::handle_set_experiment_state(ctx, r)),
        r @ FrontendRequest::SetFeatureFlag { .. } => on_heap(|| engine_meta::handle_set_feature_flag(ctx, r)),
        r @ FrontendRequest::SetHostEnabled { .. } => on_heap(|| hosts::handle_set_host_enabled(ctx, r)),
        r @ FrontendRequest::SetLiveStatusEnabled { .. } => {
            on_heap(|| live_status::handle_set_live_status_enabled(ctx, r))
        }
        r @ FrontendRequest::SetOffsiteBackup { .. } => on_heap(|| engine_meta::handle_set_offsite_backup(ctx, r)),
        r @ FrontendRequest::SetOpenRouterMaxWorkers { .. } => {
            on_heap(|| engine_meta::handle_set_openrouter_max_workers(ctx, r))
        }
        r @ FrontendRequest::SetOpenRouterWeeklyBudget { .. } => {
            on_heap(|| engine_meta::handle_set_openrouter_weekly_budget(ctx, r))
        }
        r @ FrontendRequest::SetProductDefaultDriver { .. } => {
            on_heap(|| products::handle_set_product_default_driver(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::SetProductDefaultModel { .. } => {
            on_heap(|| products::handle_set_product_default_model(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::SetProductEditorialRules { .. } => {
            on_heap(|| products::handle_set_product_editorial_rules(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::SetProductExternalTracker { .. } => {
            on_heap(|| external_tracker::handle_set_product_external_tracker(ctx, r))
        }
        r @ FrontendRequest::SetProductMergeMechanism { .. } => {
            on_heap(|| products::handle_set_product_merge_mechanism(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::SetProjectDesignDoc { .. } => {
            on_heap(|| projects::handle_set_project_design_doc(ctx.into_catalog(), r))
        }
        r @ FrontendRequest::SetReviewDrivers { .. } => on_heap(|| engine_meta::handle_set_review_drivers(ctx, r)),
        r @ FrontendRequest::SetSetting { .. } => on_heap(|| engine_meta::handle_set_setting(ctx, r)),
        r @ FrontendRequest::SetTaskDocPointer { .. } => on_heap(|| work_items::handle_set_task_doc_pointer(ctx, r)),
        r @ FrontendRequest::Shutdown { .. } => on_heap(|| sessions::handle_shutdown(ctx, r)),
        r @ FrontendRequest::SpawnCapabilityRestored => on_heap(|| sessions::handle_spawn_capability_restored(ctx, r)),
        r @ FrontendRequest::StartProjectPostmortem { .. } => on_heap(|| project_postmortem_ops::handle_start(ctx, r)),
        r @ FrontendRequest::StopRun { .. } => on_heap(|| executions::handle_stop_run(ctx, r)),
        r @ FrontendRequest::SubmitAttachment { .. } => on_heap(|| attachments::handle_submit_attachment(ctx, r)),
        r @ FrontendRequest::SubmitProposal { .. } => on_heap(|| proposals::handle_submit_proposal(ctx, r)),
        r @ FrontendRequest::Subscribe { .. } => on_heap(|| subscriptions::handle_subscribe(ctx, r)),
        r @ FrontendRequest::SupersedeDecision { .. } => on_heap(|| decisions::handle_supersede_decision(ctx, r)),
        r @ FrontendRequest::SyncProductExternalTracker { .. } => {
            on_heap(|| external_tracker::handle_sync_product_external_tracker(ctx, r))
        }
        r @ FrontendRequest::TailRunTranscript { .. } => on_heap(|| executions::handle_tail_run_transcript(ctx, r)),
        r @ FrontendRequest::TriageFollowupProposal { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
        r @ FrontendRequest::TriggerPrReview { .. } => on_heap(|| review_start::handle_trigger_pr_review(ctx, r)),
        r @ FrontendRequest::TrunkSetToken { .. } => on_heap(|| trunk_auth::handle_trunk_set_token(ctx, r)),
        r @ FrontendRequest::TrunkStatus => on_heap(|| trunk_auth::handle_trunk_status(ctx, r)),
        r @ FrontendRequest::UnlinkWorkItemExternalRef { .. } => {
            on_heap(|| external_tracker::handle_unlink_work_item_external_ref(ctx, r))
        }
        r @ FrontendRequest::UnpopulateProject { .. } => on_heap(|| planner_ops::handle_unpopulate_project(ctx, r)),
        r @ FrontendRequest::UnsetFeatureFlag { .. } => on_heap(|| engine_meta::handle_unset_feature_flag(ctx, r)),
        r @ FrontendRequest::Unsubscribe { .. } => on_heap(|| subscriptions::handle_unsubscribe(ctx, r)),
        r @ FrontendRequest::UpdateAutomation { .. } => on_heap(|| automations::handle_update_automation(ctx, r)),
        r @ FrontendRequest::UpdateDispatchFocus { .. } => {
            on_heap(|| dispatch_focus::handle_update_dispatch_focus(ctx, r))
        }
        r @ FrontendRequest::UpdateIdea { .. } => on_heap(|| ideas::handle_update_idea(ctx.into_catalog(), r)),
        r @ FrontendRequest::UpdateWorkItem { .. } => on_heap(|| work_items::handle_update_work_item(ctx, r)),
        r @ FrontendRequest::VerifyCoordinatorResetRequest { .. } => {
            on_heap(|| coordinator_handoff::handle_verify_coordinator_reset_request(ctx, r))
        }
        r @ FrontendRequest::WorkerConversation { .. } => {
            on_heap(|| worker_conversation::handle_worker_conversation(ctx, r))
        }
        r @ FrontendRequest::WorkerPoolSummary => on_heap(|| engine_meta::handle_worker_pool_summary(ctx, r)),
        r @ FrontendRequest::WorkspacePoolSummary => on_heap(|| engine_meta::handle_workspace_pool_summary(ctx, r)),
        r @ FrontendRequest::WriteGatekeeperNotes { .. } => on_heap(|| gatekeeper::handle(ctx, r)),
    };
    dispatch_fut.await;
}

#[cfg(test)]
mod ordering_tests {
    #[test]
    fn dispatch_has_one_sorted_arm_per_request_after_the_gatekeeper_guard() {
        let source = include_str!("dispatch.rs");
        let table = source.split(" = match request {\n").nth(1).unwrap();
        let table = table.split("\n    };").next().unwrap();
        // The sole ordering exception is the documented gatekeeper guard.
        assert_eq!(table.matches("r if ").count(), 1);
        assert!(table.find("r if ").unwrap() < table.find("r @ ").unwrap());
        assert!(!table.contains("| FrontendRequest::"));
        assert!(!table.contains("| r @ "));
        let names: Vec<_> = table
            .lines()
            .filter_map(|line| {
                let row = line.trim().strip_prefix("r @ FrontendRequest::")?;
                assert!(!row.contains(" if "), "document any new ordering exception");
                Some(row.split([' ', '{', '(']).next().unwrap())
            })
            .collect();
        assert!(!names.is_empty());
        assert_eq!(
            table.matches("=>").count(),
            names.len() + 1,
            "unrecognized dispatch arm"
        );
        for pair in names.windows(2) {
            assert!(pair[0] < pair[1], "dispatch arms must be unique and sorted: {pair:?}");
        }
    }
}
