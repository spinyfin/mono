import Foundation

extension WorkCardStatus {
    /// The builder and invariant fixtures both switch exhaustively over these
    /// states. Adding a presentation requires a deterministic behavior row.
    enum NextStepState: CaseIterable {
        case merge, ciRetry, ciRetryStarting, ciRepairHuman, ciRepairExternal
        case ciRunning, ciFailure, ciPassed, ciNone
        case reviewStart, reviewStarting, reviewDispatchPaused, reviewProvider
        case reviewRevisionHuman, reviewRevisionExternal, reviewRunning
        case reviewFindings, reviewPending, reviewFailure, reviewClean, reviewNone
        case workerHuman, workerRunning, workerNone, workerQuestionHeld
        case revisionHuman, revisionExternal, revisionRunning, revisionNone
    }

    func presentationState(task: WorkTask, context: WorkCardSnapshotContext) -> NextStepState {
        switch id {
        case .merge: return .merge
        case .ci:
            if grantCiFixWorkItemID != nil && grantCiFixDisabledReason == nil {
                return grantCiFixPending ? .ciRetryStarting : .ciRetry
            }
            if task.hasInProgressCiFixRevision {
                switch task.inProgressRevisionStatus?.nextActor {
                case "human": return .ciRepairHuman
                case "external": return .ciRepairExternal
                default: return .ciRunning
                }
            }
            if tone == .progress || tone == .pending { return .ciRunning }
            if tone == .attention && link != nil { return .ciFailure }
            return tone == .good ? .ciPassed : .ciNone
        case .aiReview:
            let holdApplies = link != nil
                && !["done", "cancelled", "archived"].contains(task.status)
                && !["reviewed_all_clear", "reviewed_clean_pending", "reviewed_with_findings"]
                    .contains(task.aiReviewState ?? "")
                && task.reviewBlockedCategory != "review_gave_up"
                && Self.isWaitingForCurrentHeadAIReview(task)
            if startAIReviewTarget != nil { return startAIReviewPending ? .reviewStarting : .reviewStart }
            if context.runtime?.dispatchWaitReason == "dispatch_paused" && holdApplies { return .reviewDispatchPaused }
            if context.runtime?.nextActor == "external" && holdApplies { return .reviewProvider }
            if task.hasInProgressRevision && tone != .progress {
                switch task.inProgressRevisionStatus?.nextActor {
                case "human": return .reviewRevisionHuman
                case "external": return .reviewRevisionExternal
                default: break
                }
            }
            if tone == .progress || task.hasInProgressRevision { return .reviewRunning }
            if task.aiReviewState == "reviewed_with_findings" { return .reviewFindings }
            if tone == .pending { return .reviewPending }
            if tone == .attention && link != nil { return .reviewFailure }
            return tone == .good ? .reviewClean : .reviewNone
        case .worker:
            if tone == .attention && workerRunID != nil { return .workerHuman }
            // A held worker question belongs to this status only. Review of
            // follow-ups never holds the origin; attached workers retain their
            // activity and controls while a different question is evaluated.
            if task.blockedReason == "awaiting_gatekeeper", attachedWorkers.isEmpty,
               workerRunID == nil, !["done", "cancelled", "archived"].contains(task.status) {
                return .workerQuestionHeld
            }
            return tone == .neutral ? .workerNone : .workerRunning
        case .revision:
            if tone == .neutral { return .revisionNone }
            if task.inProgressRevisionStatus?.nextActor == "human"
                || (task.inProgressRevisionStatus?.nextActor == nil && tone == .attention) { return .revisionHuman }
            return task.inProgressRevisionStatus?.nextActor == "external" ? .revisionExternal : .revisionRunning
        }
    }

    func withNextStep(task: WorkTask, context: WorkCardSnapshotContext) -> Self {
        var result = self
        let state = presentationState(task: task, context: context)
        switch state {
        case .merge: break // The engine owns the complete merge presentation.
        case .ciRetry:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. Try again to allow one more automatic repair."
        case .ciRetryStarting: result.nextStep = "Waiting on Boss to start another repair."
        case .ciRepairHuman, .reviewRevisionHuman:
            result.waitsOnPerson = true
            result.mergeAction = .openRevision
            result.nextStep = "Waiting on you. Show revisions to inspect the blocked revision."
        case .ciRepairExternal, .reviewRevisionExternal:
            result.nextStep = "Waiting on an external dependency. Boss continues when it clears."
        case .ciRunning: result.nextStep = "Waiting on Boss and the build service. Nothing is needed from you."
        case .ciFailure:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. Open checks and builds to inspect the failure."
        case .ciPassed: result.nextStep = "No CI action is needed."
        case .ciNone: result.nextStep = "No CI run is pending."
        case .reviewStart:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. Start review to review this pull request."
        case .reviewStarting: result.nextStep = "Waiting on Boss to start the review."
        case .reviewDispatchPaused:
            result.waitsOnPerson = true
            result.mergeAction = .resumeDispatch
            result.nextStep = "Waiting on you. Resume dispatch to let the review start."
        case .reviewProvider: result.nextStep = "Waiting on the review provider. Boss resumes when the hold clears."
        case .reviewRunning: result.nextStep = "Waiting on Boss to finish the review and any revisions."
        case .reviewFindings:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. Read findings to inspect the review."
        case .reviewPending: result.nextStep = "Waiting on Boss to start the review when the hold clears."
        case .reviewFailure:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. Open the pull request to inspect the review status."
        case .reviewClean: result.nextStep = "No review action is needed."
        case .reviewNone: result.nextStep = "No AI review is running."
        case .workerHuman:
            result.waitsOnPerson = true
            result.nextStep = "Waiting on you. View agent to inspect the worker."
        case .workerRunning: result.nextStep = "Waiting on the worker. Nothing is needed from you."
        case .workerNone: result.nextStep = "No worker is running."
        case .workerQuestionHeld:
            result.summary = "Worker: background reviewer"
            result.tone = .progress
            result.nextStep = "The background reviewer is evaluating why this work stopped. Nothing is needed from you."
        case .revisionHuman:
            result.waitsOnPerson = true
            result.nextStep = task.inProgressRevisionStatus?.nextStep
                ?? "Waiting on you. Show revisions to inspect the blocked revision."
        case .revisionExternal:
            result.nextStep = task.inProgressRevisionStatus?.nextStep
                ?? "Waiting on an external dependency. Boss continues when it clears."
        case .revisionRunning:
            result.nextStep = task.inProgressRevisionStatus?.nextStep ?? "Waiting on Boss to continue the revision."
        case .revisionNone: result.nextStep = "No revision is pending."
        }
        if id == .revision {
            let lines = detail.split(separator: "\n").map(String.init)
            let isAnsweredLine = { (line: String) in line.hasPrefix(WorkBlockedBadge.answeredWaitingPrefix) }
            result.detail = lines.filter(isAnsweredLine).joined(separator: "\n")
            let evidence = lines.filter { !isAnsweredLine($0) }.joined(separator: "\n")
            if !evidence.isEmpty { result.findingDetails.append(evidence) }
        }
        return result
    }
}
