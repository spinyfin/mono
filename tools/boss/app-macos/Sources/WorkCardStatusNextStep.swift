import Foundation

extension WorkCardStatus {
    /// Exhaustive over the status kinds: a new kind must choose its next actor.
    /// Free-form evidence stays separate from these state-derived sentences.
    func withNextStep(task: WorkTask, context: WorkCardSnapshotContext) -> Self {
        var result = self
        switch id {
        case .merge:
            if nextStep == nil && task.mergePopoverStatus == nil {
                result.nextStep = requestMerge ? "Waiting on you. Request the merge when ready."
                    : tone == .progress ? "Waiting on Boss to check the merge."
                    : link != nil ? "Open the pull request to inspect its merge status."
                    : "No merge is pending."
            }
        case .ci:
            if grantCiFixWorkItemID != nil && grantCiFixDisabledReason == nil {
                result.waitsOnPerson = !grantCiFixPending
                result.nextStep = grantCiFixPending ? "Waiting on Boss to start another repair."
                    : "Waiting on you. Try again to allow one more automatic repair."
            } else if task.hasInProgressCiFixRevision || tone == .progress || tone == .pending {
                result.nextStep = "Waiting on Boss and the build service. Nothing is needed from you."
            } else if tone == .attention && link != nil {
                result.waitsOnPerson = true
                result.nextStep = "Waiting on you. Open checks and builds to inspect the failure."
            } else {
                result.nextStep = tone == .good ? "No CI action is needed." : "No CI run is pending."
            }
        case .aiReview:
            if startAIReviewTarget != nil {
                result.waitsOnPerson = !startAIReviewPending
                result.nextStep = startAIReviewPending ? "Waiting on Boss to start the review."
                    : "Waiting on you. Start review to review this pull request."
            } else if context.runtime?.dispatchWaitReason == "dispatch_paused" && tone != .good {
                result.waitsOnPerson = true
                result.mergeAction = .resumeDispatch
                result.nextStep = "Waiting on you. Resume dispatch to let the review start."
            } else if context.runtime?.nextActor == "external" && tone != .good {
                result.nextStep = "Waiting on the review provider. Boss resumes when the hold clears."
            } else if tone == .progress || task.hasInProgressRevision {
                result.nextStep = "Waiting on Boss to finish the review and any revisions."
            } else if task.aiReviewState == "reviewed_with_findings" {
                result.waitsOnPerson = true
                result.nextStep = "Waiting on you. Read findings to inspect the review."
            } else if tone == .pending {
                result.nextStep = "Waiting on Boss to start the review when the hold clears."
            } else if tone == .attention && link != nil {
                result.waitsOnPerson = true
                result.nextStep = "Waiting on you. Open the pull request to inspect the review status."
            } else {
                result.nextStep = tone == .good ? "No review action is needed." : "No AI review is running."
            }
        case .worker:
            if tone == .attention && workerRunID != nil {
                result.waitsOnPerson = true
                result.nextStep = "Waiting on you. View agent to inspect the worker."
            } else if tone != .neutral {
                result.nextStep = "Waiting on the worker. Nothing is needed from you."
            } else {
                result.nextStep = "No worker is running."
            }
        case .revision:
            result.waitsOnPerson = task.inProgressRevisionStatus?.nextActor == "human"
                || (task.inProgressRevisionStatus?.nextActor == nil && tone == .attention)
            // A blocked revision's explanation can contain a worker's prose.
            if !detail.isEmpty {
                result.findingDetails.append(detail)
                result.detail = ""
            }
            result.nextStep = tone == .neutral ? "No revision is pending."
                : result.waitsOnPerson ? "Waiting on you. Show revisions to inspect the blocked revision."
                : task.inProgressRevisionStatus?.nextActor == "external"
                    ? "Waiting on an external dependency. Boss continues when it clears."
                    : "Waiting on Boss to continue the revision."
        }
        let reviewerActive = !["done", "cancelled", "archived"].contains(task.status)
            && (task.blockedReason == "awaiting_gatekeeper"
                || ["queued", "evaluating"].contains(task.backgroundReviewState ?? ""))
        if reviewerActive {
            result.nextStep = "The background reviewer is evaluating. Nothing is needed from you."
            result.waitsOnPerson = false
            result.requestMerge = false
            result.mergeAction = nil
            result.startAIReviewTarget = nil
            if id == .worker && attachedWorkers.isEmpty {
                result.summary = "Worker: background reviewer"
                result.tone = .progress
            }
        }
        return result
    }
}
