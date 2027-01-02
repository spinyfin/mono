import Foundation

extension EngineClient {
    func parseWorkRuntimePatchCard(_ entry: [String: Any]) -> WorkRuntimePatchCard? {
        guard let itemPayload = entry["item"] as? [String: Any],
              let item = parseWorkItem(itemPayload),
              let runtimePayload = entry["runtime"] as? [String: Any],
              let runtime = parseTaskRuntime(runtimePayload) else { return nil }
        return WorkRuntimePatchCard(item: item, runtime: runtime)
    }

    // MARK: - Automation parsers

    func parseAutomation(_ payload: [String: Any]) -> AppAutomation? {
        guard let id = payload["id"] as? String,
              let productId = payload["product_id"] as? String,
              let name = payload["name"] as? String,
              let triggerPayload = payload["trigger"] as? [String: Any],
              let triggerKind = triggerPayload["kind"] as? String,
              let standingInstruction = payload["standing_instruction"] as? String,
              let createdVia = payload["created_via"] as? String,
              let createdAt = payload["created_at"] as? String,
              let updatedAt = payload["updated_at"] as? String
        else {
            return nil
        }

        let enabled: Bool
        if let e = payload["enabled"] as? Bool {
            enabled = e
        } else if let e = payload["enabled"] as? NSNumber {
            enabled = e.boolValue
        } else {
            enabled = true
        }

        let trigger: AppAutomationTrigger
        switch triggerKind {
        case "schedule":
            guard let cron = triggerPayload["cron"] as? String,
                  let timezone = triggerPayload["timezone"] as? String
            else { return nil }
            trigger = .schedule(cron: cron, timezone: timezone)
        default:
            return nil
        }

        let openTaskLimit = (payload["open_task_limit"] as? NSNumber)?.intValue ?? 1

        return AppAutomation(
            id: id,
            shortID: (payload["short_id"] as? NSNumber)?.intValue,
            productID: productId,
            name: name,
            repoRemoteURL: payload["repo_remote_url"] as? String,
            trigger: trigger,
            standingInstruction: standingInstruction,
            openTaskLimit: openTaskLimit,
            catchUpWindowSecs: (payload["catch_up_window_secs"] as? NSNumber)?.intValue,
            enabled: enabled,
            createdVia: createdVia,
            createdAt: createdAt,
            updatedAt: updatedAt,
            lastFiredAt: payload["last_fired_at"] as? String,
            lastOutcome: payload["last_outcome"] as? String,
            nextDueAt: payload["next_due_at"] as? String
        )
    }

    func parseAutomationRun(_ payload: [String: Any]) -> AppAutomationRun? {
        guard let id = payload["id"] as? String,
              let automationID = payload["automation_id"] as? String,
              let scheduledFor = payload["scheduled_for"] as? String,
              let startedAt = payload["started_at"] as? String,
              let outcome = payload["outcome"] as? String
        else {
            return nil
        }
        return AppAutomationRun(
            id: id,
            automationID: automationID,
            scheduledFor: scheduledFor,
            startedAt: startedAt,
            finishedAt: payload["finished_at"] as? String,
            triageExecutionID: payload["triage_execution_id"] as? String,
            outcome: outcome,
            producedTaskID: payload["produced_task_id"] as? String,
            detail: payload["detail"] as? String,
            repeatCount: (payload["repeat_count"] as? Int) ?? 1
        )
    }

    // MARK: - Editorial parsers

    func parseEditorialAction(_ payload: [String: Any]) -> EditorialAction? {
        guard let id = payload["id"] as? String,
              let productID = payload["product_id"] as? String,
              let executionID = payload["execution_id"] as? String,
              let toolCommand = payload["tool_command"] as? String,
              let action = payload["action"] as? String,
              let reason = payload["reason"] as? String,
              let createdAt = payload["created_at"] as? String
        else {
            return nil
        }
        return EditorialAction(
            id: id,
            productID: productID,
            executionID: executionID,
            prURL: payload["pr_url"] as? String,
            toolCommand: toolCommand,
            action: action,
            reason: reason,
            createdAt: createdAt
        )
    }

    func parseProduct(_ payload: [String: Any]) -> WorkProduct? {
        guard let id = payload["id"] as? String,
              let name = payload["name"] as? String,
              let slug = payload["slug"] as? String,
              let description = payload["description"] as? String,
              let status = payload["status"] as? String,
              let createdAt = payload["created_at"] as? String,
              let updatedAt = payload["updated_at"] as? String
        else {
            return nil
        }

        var externalTrackerConfigString: String? = nil
        if let configObj = payload["external_tracker_config"],
           !(configObj is NSNull),
           let data = try? JSONSerialization.data(withJSONObject: configObj) {
            externalTrackerConfigString = String(data: data, encoding: .utf8)
        }

        var editorialRules: EditorialRules? = nil
        if let rulesObj = payload["editorial_rules"],
           !(rulesObj is NSNull),
           let data = try? JSONSerialization.data(withJSONObject: rulesObj) {
            editorialRules = try? JSONDecoder().decode(EditorialRules.self, from: data)
        }

        return WorkProduct(
            id: id,
            name: name,
            slug: slug,
            description: description,
            repoRemoteURL: payload["repo_remote_url"] as? String,
            status: status,
            createdAt: createdAt,
            updatedAt: updatedAt,
            externalTrackerKind: payload["external_tracker_kind"] as? String,
            externalTrackerConfig: externalTrackerConfigString,
            workerBranchPrefix: payload["worker_branch_prefix"] as? String,
            editorialRules: editorialRules,
            docsRepo: payload["docs_repo"] as? String,
            mergeMechanism: payload["merge_mechanism"] as? String
        )
    }

    func parseProject(_ payload: [String: Any]) -> WorkProject? {
        guard let id = payload["id"] as? String,
              let productId = payload["product_id"] as? String,
              let name = payload["name"] as? String,
              let slug = payload["slug"] as? String,
              let description = payload["description"] as? String,
              let goal = payload["goal"] as? String,
              let status = payload["status"] as? String,
              let priority = payload["priority"] as? String,
              let createdAt = payload["created_at"] as? String,
              let updatedAt = payload["updated_at"] as? String
        else {
            return nil
        }

        return WorkProject(
            id: id,
            productID: productId,
            name: name,
            slug: slug,
            description: description,
            goal: goal,
            status: status,
            priority: priority,
            createdAt: createdAt,
            updatedAt: updatedAt,
            lastStatusActor: (payload["last_status_actor"] as? String) ?? "human",
            statusBasis: payload["status_basis"] as? String,
            designDocRepoRemoteURL: payload["design_doc_repo_remote_url"] as? String,
            designDocBranch: payload["design_doc_branch"] as? String,
            designDocPath: payload["design_doc_path"] as? String,
            shortID: (payload["short_id"] as? NSNumber)?.intValue,
            parkedAt: payload["parked_at"] as? String,
            parkedBy: payload["parked_by"] as? String,
            parkedReason: payload["parked_reason"] as? String,
            parkedVia: payload["parked_via"] as? String
        )
    }

    func parseTask(_ payload: [String: Any]) -> WorkTask? {
        guard let id = payload["id"] as? String,
              let productId = payload["product_id"] as? String,
              let kind = payload["kind"] as? String,
              let name = payload["name"] as? String,
              let description = payload["description"] as? String,
              let status = payload["status"] as? String,
              let createdAt = payload["created_at"] as? String,
              let updatedAt = payload["updated_at"] as? String
        else {
            return nil
        }

        let ordinal = (payload["ordinal"] as? NSNumber)?.intValue
        // Pre-priority engines may not emit the field at all; default
        // to `medium` to match the schema default rather than crashing
        // the parse on a missing key.
        let priority = (payload["priority"] as? String) ?? "medium"

        return WorkTask(
            id: id,
            productID: productId,
            projectID: payload["project_id"] as? String,
            kind: kind,
            name: name,
            description: description,
            status: status,
            priority: priority,
            ordinal: ordinal,
            prURL: payload["pr_url"] as? String,
            deletedAt: payload["deleted_at"] as? String,
            createdAt: createdAt,
            updatedAt: updatedAt,
            lastStatusActor: (payload["last_status_actor"] as? String) ?? "human",
            createdVia: (payload["created_via"] as? String) ?? "unknown",
            provenance: WorkProvenance.parse(payload["provenance"]),
            repoRemoteURL: payload["repo_remote_url"] as? String,
            blockedReason: payload["blocked_reason"] as? String,
            blockedDetail: payload["blocked_detail"] as? String,
            blockedAttemptID: payload["blocked_attempt_id"] as? String,
            shortID: (payload["short_id"] as? NSNumber)?.intValue,
            autostart: (payload["autostart"] as? Bool) ?? false,
            deferred: (payload["deferred"] as? Bool) ?? false,
            humanDriven: (payload["human_driven"] as? Bool) ?? false,
            completionSummary: payload["completion_summary"] as? String,
            ciRequiredState: payload["ci_required_state"] as? String,
            ciRequiredDetail: payload["ci_required_detail"] as? String,
            ciFailureClassifications: WorkCiFailureClassification.parseList(payload["ci_failure_classifications"]),
            reviewRequiredState: payload["review_required_state"] as? String,
            reviewRequiredDetail: payload["review_required_detail"] as? String,
            prStatePolledAt: payload["pr_state_polled_at"] as? String,
            mergeQueueState: payload["merge_queue_state"] as? String,
            mergeQueueDetail: payload["merge_queue_detail"] as? String,
            mergeIntent: WorkMergeIntent.parse(payload["merge_intent"]),
            mergeBlockingState: WorkMergeBlockingState.parse(payload["merge_blocking_state"]),
            mergePopoverStatus: WorkMergePopoverStatus.parse(payload["merge_popover_status"]),
            backgroundReviewState: payload["background_review_state"] as? String,
            fileCountAllowance: WorkFileCountAllowance.parse(payload["file_count_allowance"]),
            designPlanSignoff: WorkDesignPlanSignoff.parse(payload["design_plan_signoff"]),
            prMergeableState: payload["pr_mergeable_state"] as? String,
            conflictResolutionDeferred: payload["conflict_resolution_deferred"] as? Bool ?? false,
            autoStopNotice: AutoStopNotice.parse(payload["auto_stop_notice"]),
            externalRef: parseExternalRef(payload["external_ref"]),
            parentTaskId: payload["parent_task_id"] as? String,
            revisionSeq: (payload["revision_seq"] as? NSNumber)?.intValue,
            revisionParentPrUrl: payload["revision_parent_pr_url"] as? String,
            hasInProgressRevision: (payload["has_in_progress_revision"] as? Bool) ?? false,
            inRevisionBlockedOnly: (payload["in_revision_blocked_only"] as? Bool) ?? false,
            inProgressRevisionStatus: StatusReasonSummary.parse(payload["in_progress_revision_status"]),
            blockedStatusSummary: StatusReasonSummary.parse(payload["blocked_status_summary"]),
            hasInProgressCiFixRevision: (payload["has_in_progress_ci_fix_revision"] as? Bool) ?? false,
            ciContinuation: payload["ci_continuation"] as? String,
            hasAttachments: (payload["has_attachments"] as? Bool) ?? false,
            effortLevel: EffortChipMapping.normalized(payload["effort_level"] as? String),
            reasoning: (payload["reasoning"] as? String)
                .flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 },
            sourceAutomationId: payload["source_automation_id"] as? String,
            parkedAt: payload["parked_at"] as? String,
            parkedBy: payload["parked_by"] as? String,
            parkedReason: payload["parked_reason"] as? String,
            parkedVia: payload["parked_via"] as? String,
            parkedUntil: payload["parked_until"] as? String,
            aiReviewing: (payload["ai_reviewing"] as? Bool) ?? false,
            aiReviewStage: payload["ai_review_stage"] as? String,
            boardFoldedRevision: payload["board_folded_revision"] as? Bool ?? false,
            aiReviewState: payload["ai_review_state"] as? String,
            aiReviewBadge: AIReviewBadgePresentation.parse(payload["ai_review_badge"]),
            aiReviewFindingsRevisionId: payload["ai_review_findings_revision_id"] as? String,
            lastReviewedSha: (payload["last_reviewed_sha"] as? String)
                .flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 },
            readyForReview: (payload["ready_for_review"] as? Bool) ?? false,
            reviewSection: (payload["review_section"] as? String).flatMap(ReviewSection.init(rawValue:)),
            // Key presence, not value: a section-aware engine sends `null`
            // for a non-Review row, a pre-field engine omits the key.
            reviewSectionReported: payload["review_section"] != nil,
            prUpdatedAt: payload["pr_updated_at"] as? String,
            reviewBlockedReason: payload["review_blocked_reason"] as? String,
            reviewCardSummary: payload["review_card_summary"] as? String,
            reviewBlockedCategory: payload["review_blocked_category"] as? String,
            docLinkState: parseDocLinkState(payload["doc_link_state"]),
            reviewGuideLifecycle: payload["review_guide_lifecycle"] as? String,
            reviewGuideReadableVersionId: payload["review_guide_readable_version_id"] as? String,
            reviewGuideSelectedComparisonId: payload["review_guide_selected_comparison_id"] as? String,
            reviewGuideStaleSource: payload["review_guide_stale_source"] as? Bool,
            reviewGuideError: payload["review_guide_error"] as? String,
            reviewGuideEligible: payload["review_guide_eligible"] as? Bool,
            reviewGuideSkipReason: payload["review_guide_skip_reason"] as? String,
            originTaskShortId: (payload["origin_task_short_id"] as? NSNumber)?.intValue,
            originPrNumber: (payload["origin_pr_number"] as? NSNumber)?.intValue,
            completedAt: payload["completed_at"] as? String,
            dispatchFailedReason: payload["dispatch_failed_reason"] as? String,
            dispatchFailedError: payload["dispatch_failed_error"] as? String,
            dispatchFailedAt: payload["dispatch_failed_at"] as? String,
            tags: parseWorkItemTags(payload["tags"]),
            operatorQuestion: OperatorQuestion.parse(payload["operator_question"]),
            navigator: NavigatorProjection.parse(payload["navigator"])
        )
    }

    /// Decode free-form work-item tags from the wire. Absent / null / empty
    /// → `[]` so pre-feature engines and zero-tag rows collapse the UI row.
    /// Non-string entries are dropped rather than failing the whole task.
    func parseWorkItemTags(_ value: Any?) -> [String] {
        guard let raw = value as? [Any] else { return [] }
        return raw.compactMap { entry in
            guard let s = entry as? String else { return nil }
            let trimmed = s.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
    }

    /// Decode the per-task `doc_link_state` wire object (engine-resolved
    /// `ProjectDesignDocState`) for any work item. Absent / null on every
    /// task that has no per-task pointer. Reuses the
    /// `ProjectDesignDocState` Codable decoder so the resolved/broken/
    /// not_set shapes stay in lockstep with the project RPC path.
    func parseDocLinkState(_ value: Any?) -> ProjectDesignDocState? {
        guard let value, !(value is NSNull),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return try? JSONDecoder().decode(ProjectDesignDocState.self, from: data)
    }

    func parseExternalRef(_ value: Any?) -> WorkItemExternalRef? {
        guard let dict = value as? [String: Any],
              let kind = dict["kind"] as? String,
              let canonicalID = dict["canonical_id"] as? String,
              let webURL = dict["web_url"] as? String
        else { return nil }
        var rawString = "{}"
        if let rawObj = dict["raw"],
           !(rawObj is NSNull),
           let data = try? JSONSerialization.data(withJSONObject: rawObj) {
            rawString = String(data: data, encoding: .utf8) ?? "{}"
        }
        return WorkItemExternalRef(
            kind: kind,
            canonicalID: canonicalID,
            raw: rawString,
            webURL: webURL,
            syncedAt: dict["synced_at"] as? String,
            unboundAt: dict["unbound_at"] as? String
        )
    }

    func parseConflictResolution(_ payload: [String: Any]) -> WorkConflictResolution? {
        guard let id = payload["id"] as? String,
              let productID = payload["product_id"] as? String,
              let workItemID = payload["work_item_id"] as? String,
              let prURL = payload["pr_url"] as? String,
              let headBranch = payload["head_branch"] as? String,
              let baseBranch = payload["base_branch"] as? String,
              let status = payload["status"] as? String,
              let createdAt = payload["created_at"] as? String
        else {
            return nil
        }
        let prNumber = (payload["pr_number"] as? NSNumber)?.intValue ?? 0
        return WorkConflictResolution(
            id: id,
            productID: productID,
            workItemID: workItemID,
            prURL: prURL,
            prNumber: prNumber,
            headBranch: headBranch,
            baseBranch: baseBranch,
            baseSHAAtTrigger: payload["base_sha_at_trigger"] as? String,
            headSHABefore: payload["head_sha_before"] as? String,
            headSHAAfter: payload["head_sha_after"] as? String,
            status: status,
            failureReason: payload["failure_reason"] as? String,
            cubeLeaseID: payload["cube_lease_id"] as? String,
            cubeWorkspaceID: payload["cube_workspace_id"] as? String,
            workerID: payload["worker_id"] as? String,
            conflictDiagnosis: payload["conflict_diagnosis"] as? String,
            createdAt: createdAt,
            startedAt: payload["started_at"] as? String,
            finishedAt: payload["finished_at"] as? String,
            revisionTaskId: payload["revision_task_id"] as? String,
            mechanicalRungInFlight: (payload["mechanical_rung_in_flight"] as? NSNumber)?.intValue
        )
    }

    func parseEngineAttemptListEntry(_ payload: [String: Any]) -> EngineAttemptListEntry? {
        guard let id = payload["id"] as? String,
              let productID = payload["product_id"] as? String,
              let createdAt = payload["created_at"] as? String,
              let kind = payload["kind"] as? String,
              let prURL = payload["pr_url"] as? String,
              let status = payload["status"] as? String
        else {
            return nil
        }
        let extra = (payload["extra"] as? [String: Any] ?? [:]).reduce(into: [String: String]()) {
            result, entry in
            if let value = entry.value as? String {
                result[entry.key] = value
            }
        }
        return EngineAttemptListEntry(
            id: id,
            productID: productID,
            createdAt: createdAt,
            extra: extra,
            kind: kind,
            prURL: prURL,
            status: status,
            failureReason: payload["failure_reason"] as? String,
            finishedAt: payload["finished_at"] as? String,
            startedAt: payload["started_at"] as? String,
            workItemID: payload["work_item_id"] as? String
        )
    }

    func parseBackgroundWorkItem(_ payload: [String: Any]) -> BackgroundWorkItem? {
        guard let id = payload["id"] as? String,
              let kindRaw = payload["kind"] as? String,
              let phase = payload["phase"] as? String,
              let productID = payload["product_id"] as? String,
              let sourceID = payload["source_id"] as? String,
              let title = payload["title"] as? String
        else {
            return nil
        }
        return BackgroundWorkItem(
            id: id,
            kind: BackgroundWorkKind(rawValue: kindRaw),
            phase: phase,
            productID: productID,
            sourceID: sourceID,
            title: title,
            projectID: payload["project_id"] as? String,
            startedAt: payload["started_at"] as? String,
            workItemID: payload["work_item_id"] as? String
        )
    }

    func parseCiRemediation(_ payload: [String: Any]) -> WorkCiRemediation? {
        guard let id = payload["id"] as? String,
              let productID = payload["product_id"] as? String,
              let workItemID = payload["work_item_id"] as? String,
              let prURL = payload["pr_url"] as? String,
              let headBranch = payload["head_branch"] as? String,
              let headSHAAtTrigger = payload["head_sha_at_trigger"] as? String,
              let attemptKind = payload["attempt_kind"] as? String,
              let failedChecks = payload["failed_checks"] as? String,
              let status = payload["status"] as? String,
              let createdAt = payload["created_at"] as? String
        else {
            return nil
        }
        let prNumber = (payload["pr_number"] as? NSNumber)?.intValue ?? 0
        let consumesBudget = (payload["consumes_budget"] as? NSNumber)?.intValue ?? 0
        return WorkCiRemediation(
            id: id,
            productID: productID,
            workItemID: workItemID,
            prURL: prURL,
            prNumber: prNumber,
            headBranch: headBranch,
            headSHAAtTrigger: headSHAAtTrigger,
            headSHAAfter: payload["head_sha_after"] as? String,
            attemptKind: attemptKind,
            consumesBudget: consumesBudget,
            failedChecks: failedChecks,
            triageClass: payload["triage_class"] as? String,
            logExcerpt: payload["log_excerpt"] as? String,
            status: status,
            failureReason: payload["failure_reason"] as? String,
            cubeLeaseID: payload["cube_lease_id"] as? String,
            cubeWorkspaceID: payload["cube_workspace_id"] as? String,
            workerID: payload["worker_id"] as? String,
            createdAt: createdAt,
            startedAt: payload["started_at"] as? String,
            finishedAt: payload["finished_at"] as? String,
            revisionTaskId: payload["revision_task_id"] as? String
        )
    }

    func parseTaskRuntime(_ payload: [String: Any]) -> WorkTaskRuntime? {
        guard let workItemID = payload["work_item_id"] as? String else {
            return nil
        }
        return WorkTaskRuntime(
            workItemID: workItemID,
            executionStatus: payload["execution_status"] as? String,
            runStatus: payload["run_status"] as? String,
            executionID: payload["execution_id"] as? String,
            dispatchRetryAt: payload["dispatch_retry_at"] as? String,
            dispatchWaitReason: payload["dispatch_wait_reason"] as? String,
            dispatchWaitSince: payload["dispatch_wait_since"] as? String,
            dispatchNotBefore: payload["dispatch_not_before"] as? String,
            dispatchWaitBlocker: (payload["dispatch_wait_blocker"] as? [String: Any]).flatMap(DispatchWaitBlocker.init),
            dispatchWaitLabel: payload["dispatch_wait_label"] as? String,
            dispatchFailures: (payload["dispatch_failures"] as? [[String: Any]] ?? [])
                .compactMap(DispatchFailureAttempt.init),
            queuedDisplay: (payload["queued_display"] as? [String: Any]).flatMap(QueuedDisplay.init),
            nextActor: payload["next_actor"] as? String,
            waitChain: (payload["wait_chain"] as? [[String: Any]] ?? [])
                .compactMap(WaitBlockerRef.init(payload:))
        )
    }

    func parseWorkItemDependency(_ payload: [String: Any]) -> WorkItemDependency? {
        guard let dependentID = payload["dependent_id"] as? String,
              let prerequisiteID = payload["prerequisite_id"] as? String
        else {
            return nil
        }
        let relation = payload["relation"] as? String ?? "blocks"
        return WorkItemDependency(
            dependentID: dependentID,
            prerequisiteID: prerequisiteID,
            relation: relation
        )
    }


    func parseAttentionItem(_ payload: [String: Any]) -> WorkAttentionItem? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let item = try? JSONDecoder().decode(WorkAttentionItem.self, from: data)
        else {
            return nil
        }
        return item
    }

    func parseDeferredScopeAttention(_ payload: [String: Any]) -> DeferredScopeAttention? {
        guard let itemRaw = payload["item"] as? [String: Any],
              let item = parseAttentionItem(itemRaw),
              let sourceWorkItemID = payload["source_work_item_id"] as? String
        else {
            return nil
        }
        return DeferredScopeAttention(item: item, sourceWorkItemID: sourceWorkItemID)
    }

    func parsePlannerRun(_ payload: [String: Any]) -> PlannerRun? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let run = try? JSONDecoder().decode(PlannerRun.self, from: data)
        else {
            return nil
        }
        return run
    }

    func parseUnpopulatePreservedTask(_ payload: [String: Any]) -> UnpopulatePreservedTask? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let task = try? JSONDecoder().decode(UnpopulatePreservedTask.self, from: data)
        else {
            return nil
        }
        return task
    }

    func parseAttentionGroup(_ payload: [String: Any]) -> AttentionGroup? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let group = try? JSONDecoder().decode(AttentionGroup.self, from: data)
        else {
            return nil
        }
        return group
    }

    func parseAttention(_ payload: [String: Any]) -> Attention? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let attention = try? JSONDecoder().decode(Attention.self, from: data)
        else {
            return nil
        }
        return attention
    }

    func parseAttentionMerge(_ payload: [String: Any]) -> AttentionMerge? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let merge = try? JSONDecoder().decode(AttentionMerge.self, from: data)
        else {
            return nil
        }
        return merge
    }

    func parseWorkItem(_ payload: [String: Any]) -> WorkItemPayload? {
        guard let itemType = payload["item_type"] as? String else {
            return nil
        }

        switch itemType {
        case "product":
            guard let product = parseProduct(payload) else { return nil }
            return .product(product)
        case "project":
            guard let project = parseProject(payload) else { return nil }
            return .project(project)
        case "task":
            guard let task = parseTask(payload) else { return nil }
            return .task(task)
        case "chore":
            guard let task = parseTask(payload) else { return nil }
            return .chore(task)
        default:
            return nil
        }
    }

    func parseWorkerLiveState(_ payload: [String: Any]) -> WorkerLiveState? {
        guard
            let slotId = (payload["slot_id"] as? NSNumber)?.intValue,
            let runId = payload["run_id"] as? String,
            let activityRaw = payload["activity"] as? String,
            let activity = WorkerActivity(rawValue: activityRaw)
        else {
            return nil
        }
        let model = payload["model"] as? String ?? ""
        let shellPid = (payload["shell_pid"] as? NSNumber)?.int32Value ?? 0
        return WorkerLiveState(
            name: payload["name"] as? String,
            slotId: slotId,
            runId: runId,
            model: model,
            observedModel: payload["observed_model"] as? String,
            shellPid: shellPid,
            lastEventAt: payload["last_event_at"] as? String,
            currentTool: payload["current_tool"] as? String,
            lastToolEndedAt: payload["last_tool_ended_at"] as? String,
            activity: activity,
            liveStatus: payload["live_status"] as? String,
            liveStatusAt: payload["live_status_at"] as? String,
            recoveryStatus: payload["recovery_status"] as? String,
            tmuxHosted: (payload["tmux_hosted"] as? NSNumber)?.boolValue,
            recoveryResumeAt: (payload["recovery_resume_at"] as? NSNumber)?.int64Value,
            waitReason: payload["wait_reason"] as? String,
            waitExpiresAt: payload["wait_expires_at"] as? String,
            agentType: payload["agent_type"] as? String,
            reviewStage: payload["review_stage"] as? String,
            executionKind: payload["kind"] as? String,
            projectId: payload["project_id"] as? String,
            projectName: payload["project_name"] as? String,
            hostId: payload["host_id"] as? String,
            startedAt: payload["started_at"] as? String,
            pool: payload["pool"] as? String,
            viewerAttachError: payload["viewer_attach_error"] as? String,
            hungSince: payload["hung_since"] as? String,
            workItemId: payload["work_item_id"] as? String,
            workItemName: payload["work_item_name"] as? String,
            owningWorkItemId: payload["owning_work_item_id"] as? String,
            owningWorkItemTitle: payload["owning_work_item_title"] as? String,
            workItemShortId: (payload["work_item_short_id"] as? NSNumber)?.intValue,
            productId: payload["product_id"] as? String,
            productName: payload["product_name"] as? String,
            prURL: payload["pr_url"] as? String,
            driver: payload["driver"] as? String,
            experiments: WorkerExperiments.parse(payload["experiments"]),
            conversationFeed: (payload["conversation_feed"] as? NSNumber)?.boolValue ?? false
        )
    }

    func parseFeatureFlag(_ payload: [String: Any]) -> FeatureFlag? {
        guard
            let name = payload["name"] as? String,
            !name.isEmpty,
            let description = payload["description"] as? String,
            let category = payload["category"] as? String,
            let defaultEnabled = (payload["default_enabled"] as? NSNumber)?.boolValue,
            let enabled = (payload["enabled"] as? NSNumber)?.boolValue
        else {
            return nil
        }
        let capabilityPresent = (payload["capability_present"] as? NSNumber)?.boolValue
        let stateSinceEpochS = (payload["state_since_epoch_s"] as? NSNumber)?.int64Value
        let stateSinceExact = (payload["state_since_exact"] as? NSNumber)?.boolValue ?? false
        return FeatureFlag(
            name: name,
            description: description,
            category: category,
            defaultEnabled: defaultEnabled,
            enabled: enabled,
            capabilityPresent: capabilityPresent,
            stateSinceEpochS: stateSinceEpochS,
            stateSinceExact: stateSinceExact
        )
    }

    func parseEngineHealthIssue(_ payload: [String: Any]) -> EngineHealthIssue? {
        guard
            let kind = payload["kind"] as? String,
            !kind.isEmpty,
            let severity = payload["severity"] as? String,
            let title = payload["title"] as? String,
            let body = payload["body"] as? String
        else {
            return nil
        }
        return EngineHealthIssue(kind: kind, severity: severity, title: title, body: body)
    }

    func parseTrunkQueueCheck(_ payload: [String: Any]) -> TrunkQueueCheck? {
        guard
            let ok = (payload["ok"] as? NSNumber)?.boolValue,
            let detail = payload["detail"] as? String
        else {
            return nil
        }
        return TrunkQueueCheck(ok: ok, detail: detail)
    }

    func parseEngineHost(_ payload: [String: Any]) -> EngineHost? {
        guard
            let hostId = payload["id"] as? String,
            !hostId.isEmpty,
            let poolSize = (payload["pool_size"] as? NSNumber)?.intValue,
            let enabled = (payload["enabled"] as? NSNumber)?.boolValue,
            let createdAt = payload["created_at"] as? String
        else {
            return nil
        }
        let rawCaps = payload["capabilities"] as? [[String: Any]] ?? []
        let capabilities = rawCaps.compactMap { cap -> EngineHostCapability? in
            guard
                let capability = cap["capability"] as? String,
                let source = cap["source"] as? String
            else { return nil }
            return EngineHostCapability(capability: capability, source: source)
        }
        return EngineHost(
            hostId: hostId,
            sshTarget: payload["ssh_target"] as? String,
            poolSize: poolSize,
            enabled: enabled,
            lastSeenAt: payload["last_seen_at"] as? String,
            lastErrorText: payload["last_error_text"] as? String,
            createdAt: createdAt,
            capabilities: capabilities
        )
    }

    func parseEngineSetting(_ payload: [String: Any]) -> EngineSetting? {
        guard
            let key = payload["key"] as? String,
            !key.isEmpty,
            let description = payload["description"] as? String,
            let defaultEnabled = (payload["default_enabled"] as? NSNumber)?.boolValue,
            let enabled = (payload["enabled"] as? NSNumber)?.boolValue
        else {
            return nil
        }
        return EngineSetting(
            key: key,
            description: description,
            defaultEnabled: defaultEnabled,
            enabled: enabled
        )
    }

    func parseStrictInt64(_ raw: Any?) -> Int64? {
        guard let number = raw as? NSNumber else { return nil }
        if CFGetTypeID(number) == CFBooleanGetTypeID() { return nil }
        if CFNumberIsFloatType(number) { return nil }
        var value: Int64 = 0
        guard CFNumberGetValue(number, .sInt64Type, &value) else { return nil }
        return value
    }

    func parseEngineIntSetting(_ payload: [String: Any]) -> EngineIntSetting? {
        guard
            let key = payload["key"] as? String,
            !key.isEmpty,
            let description = payload["description"] as? String,
            let defaultValue = parseStrictInt64(payload["default_value"]),
            let value = parseStrictInt64(payload["value"]),
            let min = parseStrictInt64(payload["min"]),
            let max = parseStrictInt64(payload["max"]),
            min <= max
        else {
            return nil
        }
        return EngineIntSetting(
            key: key,
            description: description,
            defaultValue: defaultValue,
            value: value,
            min: min,
            max: max
        )
    }

    func parseEngineStringSetting(_ payload: [String: Any]) -> EngineStringSetting? {
        guard
            let key = payload["key"] as? String,
            !key.isEmpty,
            let description = payload["description"] as? String,
            let defaultValue = payload["default_value"] as? String,
            let value = payload["value"] as? String
        else {
            return nil
        }
        let allowedValues = payload["allowed_values"] as? [String] ?? []
        let allowsCustom = (payload["allows_custom"] as? NSNumber)?.boolValue ?? false
        return EngineStringSetting(
            key: key,
            description: description,
            defaultValue: defaultValue,
            value: value,
            allowedValues: allowedValues,
            allowsCustom: allowsCustom
        )
    }

    func parseCoordinatorConfigStatus(_ payload: [String: Any]) -> CoordinatorConfigStatus? {
        guard
            let model = payload["model"] as? String,
            let effort = payload["effort"] as? String
        else {
            return nil
        }
        let driver = payload["driver"] as? String ?? "claude"
        let configuredDriver = payload["configured_driver"] as? String ?? driver
        let configuredModel = payload["configured_model"] as? String ?? model
        let envOverrideVar = payload["env_override_var"] as? String
        let envOverrideValue = payload["env_override_value"] as? String
        let running = (payload["running"] as? NSNumber)?.boolValue ?? false
        let runningDriver = payload["running_driver"] as? String
        let runningModel = payload["running_model"] as? String
        let runningEffort = payload["running_effort"] as? String
        let restartPending = (payload["restart_pending"] as? NSNumber)?.boolValue ?? false
        let busy = (payload["busy"] as? NSNumber)?.boolValue ?? false
        let enabled = (payload["enabled"] as? NSNumber)?.boolValue ?? true
        let nativeChatEnabled = (payload["native_chat_enabled"] as? NSNumber)?.boolValue ?? false
        return CoordinatorConfigStatus(
            driver: driver,
            configuredDriver: configuredDriver,
            model: model,
            effort: effort,
            configuredModel: configuredModel,
            envOverrideVar: envOverrideVar,
            envOverrideValue: envOverrideValue,
            running: running,
            runningDriver: runningDriver,
            runningModel: runningModel,
            runningEffort: runningEffort,
            restartPending: restartPending,
            busy: busy,
            enabled: enabled,
            nativeChatEnabled: nativeChatEnabled
        )
    }

    func parseCoordinatorsConfigSnapshot(_ payload: [String: Any]) -> CoordinatorsConfigSnapshot? {
        guard
            let rawInteractive = payload["interactive"] as? [String: Any],
            let interactive = parseCoordinatorConfigStatus(rawInteractive),
            let rawBackground = payload["background"] as? [String: Any],
            let background = parseCoordinatorConfigStatus(rawBackground)
        else {
            return nil
        }
        return CoordinatorsConfigSnapshot(interactive: interactive, background: background)
    }

    func parseEngineMetric(_ payload: [String: Any]) -> EngineMetric? {
        guard
            let name = payload["name"] as? String,
            !name.isEmpty,
            let description = payload["description"] as? String,
            let kind = payload["kind"] as? String,
            let value = (payload["value"] as? NSNumber)?.int64Value,
            let timestampMs = (payload["timestamp_ms"] as? NSNumber)?.int64Value
        else {
            return nil
        }
        let stale = (payload["stale"] as? NSNumber)?.boolValue ?? false
        return EngineMetric(
            name: name,
            description: description,
            kind: kind,
            value: value,
            timestampMs: timestampMs,
            stale: stale
        )
    }

    func parseExecutionVM(_ payload: [String: Any]) -> ExecutionVM? {
        guard let id = payload["id"] as? String,
              !id.isEmpty,
              let workItemId = payload["work_item_id"] as? String,
              !workItemId.isEmpty,
              let kind = payload["kind"] as? String,
              let status = payload["status"] as? String
        else {
            return nil
        }
        // For most kinds `work_item_id` already names the owning task. A
        // `pr_review_guide` run's `work_item_id` is a comparison id instead;
        // the engine resolves the owning task via its comparison -> series
        // -> root-task join and hands it back as `owning_task_id` so this
        // row still groups under the right task's transcript list.
        let owningTaskId = payload["owning_task_id"] as? String
        let startedAt = payload["started_at"] as? String
        let endedAt = payload["ended_at"] as? String
        return ExecutionVM(
            id: id,
            workItemId: owningTaskId ?? workItemId,
            kind: kind,
            status: status,
            driver: payload["driver"] as? String,
            model: payload["model"] as? String,
            effortLevel: payload["effort_level"] as? String,
            runId: payload["run_id"] as? String,
            startedAt: startedAt,
            endedAt: endedAt,
            startedDate: startedAt.flatMap(BackgroundWorkElapsed.parse),
            endedDate: endedAt.flatMap(BackgroundWorkElapsed.parse)
        )
    }

    /// Decode one wire `WorkAttachment` row (screenshot evidence).
    func parseAttachmentVM(_ payload: [String: Any]) -> AttachmentVM? {
        guard let id = payload["id"] as? String,
              !id.isEmpty,
              let executionId = payload["execution_id"] as? String,
              let workItemId = payload["work_item_id"] as? String,
              !workItemId.isEmpty,
              let contentDigest = payload["content_digest"] as? String,
              let createdAt = payload["created_at"] as? String,
              let mediaType = payload["media_type"] as? String,
              let sourceName = payload["source_name"] as? String
        else {
            return nil
        }
        return AttachmentVM(
            id: id,
            executionId: executionId,
            workItemId: workItemId,
            caption: (payload["caption"] as? String) ?? "",
            contentDigest: contentDigest,
            createdAt: createdAt,
            mediaType: mediaType,
            pixelWidth: (payload["pixel_width"] as? NSNumber)?.intValue ?? 0,
            pixelHeight: (payload["pixel_height"] as? NSNumber)?.intValue ?? 0,
            sizeBytes: (payload["size_bytes"] as? NSNumber)?.int64Value ?? 0,
            sourceName: sourceName,
            reclaimedAt: payload["reclaimed_at"] as? String
        )
    }

    /// Decode one wire `TranscriptSegment`. The segment shape is uniform
    /// and snake_cased, so we re-serialize the dict and let `Codable` do
    /// the field mapping (same approach as `parseAttentionItem`).
    func parseTranscriptSegment(_ payload: [String: Any]) -> TranscriptSegmentVM? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let seg = try? JSONDecoder().decode(TranscriptSegmentVM.self, from: data)
        else {
            return nil
        }
        return seg
    }

    // MARK: - Coordinator Chat

    private func parseCoordinatorUInt64(_ value: Any?) -> UInt64? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID()
        else { return nil }
        if number.doubleValue < 0 { return nil }
        return number.uint64Value
    }

    private func parseCoordinatorInt(_ value: Any?) -> Int? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID()
        else { return nil }
        return number.intValue
    }

    private func parseCoordinatorDouble(_ value: Any?) -> Double? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID()
        else { return nil }
        return number.doubleValue
    }

    func parseCoordinatorChatTopicEvent(_ payload: [String: Any]) -> CoordinatorChatTopicEvent? {
        guard payload["type"] as? String == "coordinator_chat",
              let generation = payload["generation"] as? String,
              let updatePayload = payload["update"] as? [String: Any],
              let update = parseCoordinatorChatTopicUpdate(updatePayload)
        else { return nil }
        return CoordinatorChatTopicEvent(generation: generation, update: update)
    }

    func parseCoordinatorChatTopicUpdate(_ payload: [String: Any]) -> CoordinatorChatTopicUpdate? {
        guard let type = payload["type"] as? String else { return nil }
        switch type {
        case "item":
            guard let itemPayload = payload["item"] as? [String: Any],
                  let item = parseCoordinatorChatItem(itemPayload)
            else { return nil }
            return .item(item)
        case "delta":
            guard let deltaPayload = payload["delta"] as? [String: Any],
                  let delta = parseCoordinatorChatDelta(deltaPayload)
            else { return nil }
            return .delta(delta)
        case "state":
            guard let statePayload = payload["state"] as? [String: Any],
                  let state = parseCoordinatorChatConnectionState(statePayload)
            else { return nil }
            return .state(state)
        case "clear_state":
            return parseCoordinatorChatClearState(payload["clear"]).map { .clearState($0) }
        case "threads":
            return .threads(
                upserted: parseCoordinatorThreadSummaries(payload["upserted"]),
                removedIds: (payload["removed_ids"] as? [Any] ?? []).compactMap { $0 as? String },
                mergedIds: (payload["merged_ids"] as? [String: Any] ?? [:]).compactMapValues { $0 as? String },
                itemThreads: parseCoordinatorChatItemThreadTags(payload["item_threads"]),
                threadsEnabled: payload["threads_enabled"] as? Bool ?? true
            )
        default:
            return nil
        }
    }

    func parseCoordinatorChatClearState(_ value: Any?) -> CoordinatorChatClearState? {
        guard let payload = value as? [String: Any],
              let cleared = payload["cleared"] as? Bool,
              let revision = parseCoordinatorUInt64(payload["revision"])
        else { return nil }
        return CoordinatorChatClearState(cleared: cleared, revision: revision)
    }

    func parseCoordinatorThreadSummaries(_ value: Any?) -> [CoordinatorThreadSummary] {
        (value as? [[String: Any]] ?? []).compactMap(parseCoordinatorThreadSummary)
    }

    func parseCoordinatorThreadSummary(_ payload: [String: Any]) -> CoordinatorThreadSummary? {
        guard let id = payload["id"] as? String, !id.isEmpty,
              let primaryProductId = payload["primary_product_id"] as? String,
              let title = payload["title"] as? String,
              let status = payload["status"] as? String
        else { return nil }
        let links = (payload["links"] as? [[String: Any]] ?? []).compactMap { entry -> CoordinatorThreadLink? in
            guard let kind = entry["target_kind"] as? String,
                  let targetId = entry["target_id"] as? String, !targetId.isEmpty
            else { return nil }
            return CoordinatorThreadLink(
                kind: CoordinatorThreadLinkKind(wire: kind),
                targetId: targetId,
                productId: (entry["product_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            )
        }
        return CoordinatorThreadSummary(
            id: id,
            primaryProductId: primaryProductId,
            title: title,
            statusLine: payload["status_line"] as? String ?? "",
            status: CoordinatorThreadStatus(wire: status),
            creationTrigger: CoordinatorThreadCreationTrigger(wire: payload["creation_trigger"] as? String ?? ""),
            primaryProjectId: (payload["primary_project_id"] as? String).flatMap { $0.isEmpty ? nil : $0 },
            createdAtMs: parseCoordinatorUInt64(payload["created_at"]) ?? 0,
            updatedAtMs: parseCoordinatorUInt64(payload["updated_at"]) ?? 0,
            lastActivityAtMs: parseCoordinatorUInt64(payload["last_activity_at"]) ?? 0,
            reportedAtMs: parseCoordinatorUInt64(payload["reported_at"]),
            lastSeenAtMs: parseCoordinatorUInt64(payload["last_seen_at"]),
            closedAtMs: parseCoordinatorUInt64(payload["closed_at"]),
            closeReason: payload["close_reason"] as? String,
            productIds: (payload["product_ids"] as? [Any] ?? []).compactMap { $0 as? String },
            links: links,
            awaitingOwnerReply: payload["awaiting_owner_reply"] as? Bool ?? false
        )
    }

    func parseCoordinatorChatItemThreadTags(_ value: Any?) -> [CoordinatorChatItemThreadTags] {
        (value as? [[String: Any]] ?? []).compactMap { entry in
            guard let itemUid = entry["item_uid"] as? String, !itemUid.isEmpty else { return nil }
            let threadIds = (entry["thread_ids"] as? [Any] ?? []).compactMap { $0 as? String }
            return CoordinatorChatItemThreadTags(itemUid: itemUid, threadIds: threadIds)
        }
    }

    func parseCoordinatorChatOutcome(_ payload: [String: Any]) -> CoordinatorChatOutcome? {
        guard let type = payload["type"] as? String else { return nil }
        switch type {
        case "backend_not_running":
            guard let reason = payload["reason"] as? String else { return nil }
            return .backendNotRunning(reason: reason)
        case "sent":
            guard let clientMessageId = payload["client_message_id"] as? String else { return nil }
            return .sent(clientMessageId: clientMessageId)
        case "message_withdrawal":
            guard let generation = payload["generation"] as? String,
                  let id = payload["client_message_id"] as? String,
                  let rawStatus = payload["status"] as? String,
                  let status = CoordinatorChatWithdrawalStatus(rawValue: rawStatus) else { return nil }
            return .messageWithdrawal(generation: generation, clientMessageId: id, status: status)
        case "attachments_rejected":
            guard let clientMessageId = payload["client_message_id"] as? String else { return nil }
            let rawRejections = payload["rejections"] as? [[String: Any]] ?? []
            let rejections = rawRejections.compactMap(parseCoordinatorChatAttachmentRejection)
            return .attachmentsRejected(clientMessageId: clientMessageId, rejections: rejections)
        case "cancelled":
            let rawDrafts = payload["returned_to_composer"] as? [[String: Any]] ?? []
            let drafts = rawDrafts.compactMap { entry -> CoordinatorChatReturnedDraft? in
                guard let text = entry["text"] as? String else { return nil }
                return CoordinatorChatReturnedDraft(
                    clientMessageId: entry["client_message_id"] as? String,
                    text: text,
                    images: parseCoordinatorChatMessageImages(entry["images"])
                )
            }
            return .cancelled(returnedToComposer: drafts)
        case "permission_answered":
            guard let requestId = payload["request_id"] as? String else { return nil }
            return .permissionAnswered(requestId: requestId)
        case "fetch":
            guard let generation = payload["generation"] as? String,
                  let lastSeq = parseCoordinatorUInt64(payload["last_seq"]),
                  let statePayload = payload["state"] as? [String: Any],
                  let state = parseCoordinatorChatConnectionState(statePayload)
            else { return nil }
            let rawItems = payload["items"] as? [[String: Any]] ?? []
            let items = rawItems.compactMap(parseCoordinatorChatItem)
            let inProgress = (payload["in_progress"] as? [String: Any]).flatMap(parseCoordinatorChatInProgressMessage)
            return .fetch(CoordinatorChatFetchOutcome(
                generation: generation,
                items: items,
                lastSeq: lastSeq,
                state: state,
                inProgress: inProgress,
                messageQueue: (payload["message_queue"] as? [String: Any]).map { queue in
                    CoordinatorChatMessageQueue(
                        withdrawalEnabled: queue["withdrawal_enabled"] as? Bool ?? false,
                        queuedClientMessageIds: queue["queued_client_message_ids"] as? [String] ?? [],
                        withdrawnClientMessageIds: queue["withdrawn_client_message_ids"] as? [String] ?? []
                    )
                },
                threads: parseCoordinatorThreadSummaries(payload["threads"]),
                itemThreads: parseCoordinatorChatItemThreadTags(payload["item_threads"]),
                clear: parseCoordinatorChatClearState(payload["clear"])
            ))
        case "clear_state":
            return parseCoordinatorChatClearState(payload).map { .clearState($0) }
        case "history":
            return .history(parseCoordinatorChatHistoryPage(payload))
        case "threads":
            return .threads(
                threads: parseCoordinatorThreadSummaries(payload["threads"]),
                threadsEnabled: payload["threads_enabled"] as? Bool ?? true
            )
        default:
            return nil
        }
    }

    func parseCoordinatorChatHistoryPage(_ payload: [String: Any]) -> CoordinatorChatHistoryPage {
        let rawItems = payload["items"] as? [[String: Any]] ?? []
        let items = rawItems.compactMap(parseCoordinatorChatHistoricalItem)
        let rawDividers = payload["session_dividers"] as? [[String: Any]] ?? []
        let dividers = rawDividers.compactMap(parseCoordinatorChatSessionDivider)
        let rawCursor = payload["next_cursor"] as? String
        let nextCursor = rawCursor.flatMap { $0.isEmpty ? nil : $0 }
        return CoordinatorChatHistoryPage(
            items: items,
            sessionDividers: dividers,
            nextCursor: nextCursor,
            itemThreads: parseCoordinatorChatItemThreadTags(payload["item_threads"])
        )
    }

    func parseCoordinatorChatHistoricalItem(_ payload: [String: Any]) -> CoordinatorChatHistoricalItem? {
        guard let itemUid = payload["item_uid"] as? String,
              !itemUid.isEmpty,
              let sessionId = payload["session_id"] as? String,
              !sessionId.isEmpty,
              let turnUid = payload["turn_uid"] as? String,
              let createdAtMs = parseCoordinatorUInt64(payload["created_at_ms"]),
              let itemPayload = payload["item"] as? [String: Any],
              let item = parseCoordinatorChatItem(itemPayload),
              let itemSeq = parseCoordinatorUInt64(payload["item_seq"])
        else { return nil }
        let productIds = (payload["product_ids"] as? [Any] ?? []).compactMap { entry -> String? in
            guard let id = entry as? String, !id.isEmpty else { return nil }
            return id
        }
        let primaryProductId = (payload["primary_product_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        return CoordinatorChatHistoricalItem(
            itemUid: itemUid,
            sessionId: sessionId,
            turnUid: turnUid,
            compactionBefore: payload["compaction_before"] as? Bool ?? false,
            createdAtMs: createdAtMs,
            item: item,
            itemSeq: itemSeq,
            productIds: productIds,
            primaryProductId: primaryProductId
        )
    }

    func parseCoordinatorChatSessionDivider(_ payload: [String: Any]) -> CoordinatorChatSessionDivider? {
        guard let sessionId = payload["session_id"] as? String,
              !sessionId.isEmpty,
              let driver = payload["driver"] as? String,
              let sourceKind = payload["source_kind"] as? String,
              let startedAtMs = parseCoordinatorUInt64(payload["started_at_ms"])
        else { return nil }
        return CoordinatorChatSessionDivider(
            sessionId: sessionId,
            driver: driver,
            sourceKind: sourceKind,
            startedAtMs: startedAtMs,
            endedAtMs: parseCoordinatorUInt64(payload["ended_at_ms"]),
            generationId: (payload["generation_id"] as? String).flatMap { $0.isEmpty ? nil : $0 },
            handoffWriteId: (payload["handoff_write_id"] as? String).flatMap { $0.isEmpty ? nil : $0 },
            spawnToken: (payload["spawn_token"] as? String).flatMap { $0.isEmpty ? nil : $0 },
            startReason: (payload["start_reason"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        )
    }

    func parseCoordinatorChatConnectionState(_ payload: [String: Any]) -> CoordinatorChatConnectionState? {
        let phase: CoordinatorChatConnectionPhase
        if let phasePayload = payload["phase"] as? [String: Any],
           let phaseName = phasePayload["phase"] as? String {
            switch phaseName {
            case "starting": phase = .starting
            case "initializing": phase = .initializing
            case "idle": phase = .idle
            case "working": phase = .working
            case "waiting_for_permission": phase = .waitingForPermission
            case "failed":
                phase = .failed(reason: phasePayload["reason"] as? String ?? "Coordinator chat failed")
            default:
                phase = .unknown
            }
        } else {
            phase = .starting
        }
        let usage = (payload["usage"] as? [String: Any]).flatMap(parseCoordinatorChatUsage)
        return CoordinatorChatConnectionState(
            authState: CoordinatorChatAuthState(wire: payload["auth_state"] as? String),
            cancelRequested: payload["cancel_requested"] as? Bool ?? false,
            lastSeq: parseCoordinatorUInt64(payload["last_seq"]) ?? 0,
            phase: phase,
            supportsAsyncTasks: payload["supports_async_tasks"] as? Bool ?? false,
            supportsBackgroundSubagents: payload["supports_background_subagents"] as? Bool ?? false,
            agentName: payload["agent_name"] as? String,
            agentVersion: payload["agent_version"] as? String,
            mode: payload["mode"] as? String,
            model: payload["model"] as? String,
            sessionId: payload["session_id"] as? String,
            usage: usage,
            apiRetry: (payload["api_retry"] as? [String: Any]).flatMap { retry in
                guard let attempt = parseCoordinatorUInt64(retry["attempt"]),
                      let maxRetries = parseCoordinatorUInt64(retry["max_retries"]),
                      let delay = parseCoordinatorUInt64(retry["retry_delay_ms"]),
                      let message = retry["message"] as? String else { return nil }
                return CoordinatorChatApiRetry(
                    attempt: attempt, maxRetries: maxRetries, retryDelayMs: delay, message: message
                )
            }
        )
    }

    func parseCoordinatorChatUsage(_ payload: [String: Any]) -> CoordinatorChatUsage? {
        guard let size = parseCoordinatorUInt64(payload["size"]),
              let used = parseCoordinatorUInt64(payload["used"])
        else { return nil }
        return CoordinatorChatUsage(
            size: size,
            used: used,
            limitKind: (payload["limit_kind"] as? String).map(CoordinatorChatContextLimitKind.init(wire:)),
            costAmount: parseCoordinatorDouble(payload["cost_amount"]),
            costCurrency: payload["cost_currency"] as? String,
            model: payload["model"] as? String
        )
    }

    func parseCoordinatorChatInProgressMessage(_ payload: [String: Any]) -> CoordinatorChatInProgressMessage? {
        guard let itemId = payload["item_id"] as? String,
              let startedSeq = parseCoordinatorUInt64(payload["started_seq"]),
              let updatedSeq = parseCoordinatorUInt64(payload["updated_seq"]),
              let text = payload["text"] as? String
        else { return nil }
        return CoordinatorChatInProgressMessage(
            itemId: itemId,
            startedSeq: startedSeq,
            updatedSeq: updatedSeq,
            role: CoordinatorChatMessageRole(wire: payload["role"] as? String),
            text: text
        )
    }

    func parseCoordinatorChatDelta(_ payload: [String: Any]) -> CoordinatorChatMessageDelta? {
        guard let itemId = payload["item_id"] as? String,
              let seq = parseCoordinatorUInt64(payload["seq"]),
              let offset = parseCoordinatorInt(payload["offset"]),
              offset >= 0,
              let text = payload["text"] as? String
        else { return nil }
        return CoordinatorChatMessageDelta(itemId: itemId, seq: seq, offset: offset, text: text)
    }

    func parseCoordinatorChatItem(_ payload: [String: Any]) -> CoordinatorChatItem? {
        guard let id = payload["id"] as? String,
              let seq = parseCoordinatorUInt64(payload["seq"]),
              let updatedSeq = parseCoordinatorUInt64(payload["updated_seq"]),
              let tsMs = parseCoordinatorUInt64(payload["ts_ms"]),
              let kindPayload = payload["kind"] as? [String: Any],
              let kind = parseCoordinatorChatItemKind(kindPayload)
        else { return nil }
        return CoordinatorChatItem(id: id, seq: seq, updatedSeq: updatedSeq, tsMs: tsMs, kind: kind)
    }

    func parseCoordinatorChatItemKind(_ payload: [String: Any]) -> CoordinatorChatItemKind? {
        guard let type = payload["type"] as? String else { return nil }
        switch type {
        case "message":
            guard let text = payload["text"] as? String else { return nil }
            return .message(CoordinatorChatMessageItem(
                role: CoordinatorChatMessageRole(wire: payload["role"] as? String),
                text: text,
                clientMessageId: payload["client_message_id"] as? String,
                messageId: payload["message_id"] as? String,
                sender: payload["sender"] as? String,
                images: parseCoordinatorChatMessageImages(payload["images"]),
                hiddenFromChat: payload["hidden_from_chat"] as? Bool ?? false
            ))
        case "thought":
            guard let text = payload["text"] as? String else { return nil }
            return .thought(CoordinatorChatThoughtItem(text: text))
        case "agent":
            guard let sessionId = payload["session_id"] as? String,
                  let name = payload["name"] as? String else { return nil }
            return .agent(CoordinatorChatAgentItem(
                sessionId: sessionId, name: name,
                status: CoordinatorChatAgentStatus(rawValue: payload["status"] as? String ?? "") ?? .unknown,
                parentSessionId: payload["parent_session_id"] as? String,
                endedTsMs: parseCoordinatorUInt64(payload["ended_ts_ms"]),
                latestActivity: payload["latest_activity"] as? String,
                launchMode: CoordinatorChatAgentLaunchMode(rawValue: payload["launch_mode"] as? String ?? "") ?? .unknown,
                durationMs: parseCoordinatorUInt64(payload["duration_ms"])
            ))
        case "tool_call":
            guard let toolCallId = payload["tool_call_id"] as? String,
                  let title = payload["title"] as? String
            else { return nil }
            return .toolCall(CoordinatorChatToolCallItem(
                toolCallId: toolCallId,
                blockedByAutoMode: payload["blocked_by_auto_mode"] as? Bool ?? false,
                status: CoordinatorChatToolStatus(wire: payload["status"] as? String),
                title: title,
                toolKind: CoordinatorChatToolKind(wire: payload["tool_kind"] as? String),
                input: payload["input"] as? String,
                nonExecutionKind: payload["non_execution_kind"] as? String,
                output: payload["output"] as? String,
                parentToolCallId: payload["parent_tool_call_id"] as? String,
                toolName: payload["tool_name"] as? String,
                agentSessionId: payload["agent_session_id"] as? String
            ))
        case "permission_request":
            guard let requestId = payload["request_id"] as? String,
                  let title = payload["title"] as? String
            else { return nil }
            let rawOptions = payload["options"] as? [[String: Any]] ?? []
            let options = rawOptions.compactMap { entry -> CoordinatorChatPermissionOption? in
                guard let optionId = entry["option_id"] as? String,
                      let name = entry["name"] as? String
                else { return nil }
                return CoordinatorChatPermissionOption(
                    optionId: optionId,
                    optionKind: CoordinatorChatPermissionOptionKind(wire: entry["option_kind"] as? String),
                    name: name
                )
            }
            let resolution: CoordinatorChatPermissionResolution
            if let resPayload = payload["resolution"] as? [String: Any],
               let status = resPayload["status"] as? String {
                switch status {
                case "pending":
                    resolution = .pending
                case "selected":
                    resolution = .selected(
                        optionId: resPayload["option_id"] as? String ?? "",
                        optionName: resPayload["option_name"] as? String
                    )
                case "cancelled":
                    resolution = .cancelled(withdrawn: resPayload["withdrawn"] as? Bool ?? false)
                default:
                    resolution = .unknown
                }
            } else {
                resolution = .pending
            }
            return .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: requestId,
                options: options,
                resolution: resolution,
                title: title,
                toolKind: CoordinatorChatToolKind(wire: payload["tool_kind"] as? String),
                input: payload["input"] as? String,
                toolCallId: payload["tool_call_id"] as? String
            ))
        case "turn_boundary":
            let origin = (payload["origin"] as? String).map { CoordinatorChatTurnOrigin(wire: $0) }
            return .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: payload["agent_initiated"] as? Bool ?? false,
                error: payload["error"] as? String,
                origin: origin,
                stopReason: payload["stop_reason"] as? String,
                originDetail: payload["origin_detail"] as? String
            ))
        case "notice":
            guard let text = payload["text"] as? String else { return nil }
            return .notice(CoordinatorChatNoticeItem(
                noticeKind: CoordinatorChatNoticeKind(wire: payload["notice_kind"] as? String),
                text: text,
                postTokens: parseCoordinatorUInt64(payload["post_tokens"]),
                preTokens: parseCoordinatorUInt64(payload["pre_tokens"]),
                trigger: payload["trigger"] as? String
            ))
        case "usage":
            guard let usage = parseCoordinatorChatUsage(payload) else { return nil }
            return .usage(usage)
        default:
            return .unknown(rawType: type)
        }
    }

    func parseCoordinatorChatMessageImages(_ value: Any?) -> [CoordinatorChatMessageImage] {
        let raw = value as? [[String: Any]] ?? []
        return raw.compactMap(parseCoordinatorChatMessageImage)
    }

    func parseCoordinatorChatMessageImage(_ payload: [String: Any]) -> CoordinatorChatMessageImage? {
        guard let path = payload["path"] as? String,
              !path.isEmpty,
              let mimeType = payload["mime_type"] as? String,
              !mimeType.isEmpty,
              let byteLen = parseCoordinatorUInt64(payload["byte_len"])
        else { return nil }
        return CoordinatorChatMessageImage(
            path: path,
            mimeType: mimeType,
            filename: payload["filename"] as? String,
            byteLen: byteLen,
            pixelWidth: parseCoordinatorInt(payload["pixel_width"]).flatMap { $0 >= 0 ? $0 : nil },
            pixelHeight: parseCoordinatorInt(payload["pixel_height"]).flatMap { $0 >= 0 ? $0 : nil }
        )
    }

    func parseCoordinatorChatAttachmentRejection(_ payload: [String: Any]) -> CoordinatorChatAttachmentRejection? {
        guard let index = parseCoordinatorInt(payload["attachment_index"]),
              index >= 0,
              let reasonPayload = payload["reason"] as? [String: Any]
        else { return nil }
        let reason = parseCoordinatorChatAttachmentRejectionReason(reasonPayload) ?? .unknown
        return CoordinatorChatAttachmentRejection(attachmentIndex: index, reason: reason)
    }

    func parseCoordinatorChatAttachmentRejectionReason(
        _ payload: [String: Any]
    ) -> CoordinatorChatAttachmentRejectionReason? {
        guard let type = payload["type"] as? String else { return nil }
        switch type {
        case "too_many_attachments":
            guard let maxAttachments = parseCoordinatorInt(payload["max_attachments"]), maxAttachments >= 0 else {
                return nil
            }
            return .tooManyAttachments(maxAttachments: maxAttachments)
        case "total_too_large":
            guard let maxBytes = parseCoordinatorUInt64(payload["max_bytes"]) else { return nil }
            return .totalTooLarge(maxBytes: maxBytes)
        case "file_access":
            return .fileAccess
        case "not_regular_file":
            return .notRegularFile
        case "unsupported_format":
            return .unsupportedFormat
        case "too_large":
            guard let maxBytes = parseCoordinatorUInt64(payload["max_bytes"]) else { return nil }
            return .tooLarge(maxBytes: maxBytes)
        case "invalid_dimensions":
            guard let maxDimension = parseCoordinatorInt(payload["max_dimension"]), maxDimension >= 0 else {
                return nil
            }
            return .invalidDimensions(maxDimension: maxDimension)
        default:
            return .unknown
        }
    }

    // MARK: - Gatekeeper digest parsers

    func parseGatekeeperDigest(_ payload: [String: Any]) -> GatekeeperDigest? {
        guard let rawEvents = payload["events"] as? [[String: Any]] else {
            return nil
        }
        let events = rawEvents.compactMap(parseGatekeeperEventDetail)
        let notes = payload["notes"] as? String ?? ""
        let ownerPendingCount = parseCoordinatorInt(payload["owner_pending_count"]) ?? 0
        return GatekeeperDigest(events: events, notes: notes, ownerPendingCount: ownerPendingCount)
    }

    func parseGatekeeperEventDetail(_ payload: [String: Any]) -> GatekeeperEventDetail? {
        guard let rawEvent = payload["event"] as? [String: Any],
              let event = parseGatekeeperEvent(rawEvent)
        else {
            return nil
        }
        let rawActions = payload["actions"] as? [[String: Any]] ?? []
        let actions = rawActions.compactMap(parseGatekeeperAction)
        return GatekeeperEventDetail(event: event, actions: actions)
    }

    func parseGatekeeperEvent(_ payload: [String: Any]) -> GatekeeperEvent? {
        guard let id = payload["id"] as? String,
              let workItemID = payload["work_item_id"] as? String,
              let productID = payload["product_id"] as? String,
              let executionID = payload["execution_id"] as? String,
              let createdAt = payload["created_at"] as? String,
              let originalPayloadJSON = payload["original_payload_json"] as? String,
              let stateRaw = payload["state"] as? String,
              let taskDescriptionSHA256 = payload["task_description_sha256"] as? String,
              let taskSnapshotUpdatedAt = payload["task_snapshot_updated_at"] as? String,
              let triggerKindRaw = payload["trigger_kind"] as? String
        else {
            return nil
        }
        let disposition = (payload["disposition"] as? String).map(GatekeeperDisposition.init(rawValue:))
        return GatekeeperEvent(
            id: id,
            workItemID: workItemID,
            productID: productID,
            executionID: executionID,
            createdAt: createdAt,
            originalPayloadJSON: originalPayloadJSON,
            state: GatekeeperEventState(rawValue: stateRaw),
            taskDescriptionSHA256: taskDescriptionSHA256,
            taskSnapshotUpdatedAt: taskSnapshotUpdatedAt,
            triggerKind: GatekeeperTriggerKind(rawValue: triggerKindRaw),
            decisionSummary: payload["decision_summary"] as? String,
            disposition: disposition,
            operatorQuestionID: payload["operator_question_id"] as? String,
            proposalID: payload["proposal_id"] as? String,
            resolvedAt: payload["resolved_at"] as? String,
            resultQuestionID: payload["result_question_id"] as? String,
            startedAt: payload["started_at"] as? String,
            statusLabel: payload["status_label"] as? String,
            subject: (payload["subject"] as? [String: Any]).flatMap { subject in
                guard let slug = subject["product_slug"] as? String,
                      let shortID = subject["short_id"] as? Int,
                      let name = subject["name"] as? String else { return nil }
                return GatekeeperSubject(productSlug: slug, shortID: shortID, name: name)
            }
        )
    }

    func parseGatekeeperAction(_ payload: [String: Any]) -> GatekeeperAction? {
        guard let id = payload["id"] as? String,
              let eventID = payload["gatekeeper_event_id"] as? String,
              let actionKindRaw = payload["action_kind"] as? String,
              let createdAt = payload["created_at"] as? String,
              let detailJSON = payload["detail_json"] as? String,
              let targetID = payload["target_id"] as? String
        else {
            return nil
        }
        return GatekeeperAction(
            id: id,
            gatekeeperEventID: eventID,
            actionKind: GatekeeperActionKind(rawValue: actionKindRaw),
            createdAt: createdAt,
            detailJSON: detailJSON,
            targetID: targetID
        )
    }
}
