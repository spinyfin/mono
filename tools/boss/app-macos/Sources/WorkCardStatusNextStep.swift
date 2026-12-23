import Foundation

extension WorkCardStatus {
    /// Exhaustive over the status kinds: a new kind must choose its next actor.
    /// Free-form evidence stays separate from these state-derived sentences.
    func withNextStep(task: WorkTask, context: WorkCardSnapshotContext) -> Self {
        var result = self
        switch id {
        case .merge:
            // The engine owns the merge next step; the app renders only what it sends.
            break
        case .ci:
            if grantCiFixWorkItemID != nil && grantCiFixDisabledReason == nil {
                result.waitsOnPerson = !grantCiFixPending
                result.nextStep = grantCiFixPending ? "Waiting on Boss to start another repair."
                    : "Waiting on you. Try again to allow one more automatic repair."
            } else if task.hasInProgressCiFixRevision && result.applyRevisionActor(task) {
                // The repair is blocked on someone other than Boss.
            } else if task.hasInProgressCiFixRevision || tone == .progress || tone == .pending {
                result.nextStep = "Waiting on Boss and the build service. Nothing is needed from you."
            } else if tone == .attention && link != nil {
                result.waitsOnPerson = true
                result.nextStep = "Waiting on you. Open checks and builds to inspect the failure."
            } else {
                result.nextStep = tone == .good ? "No CI action is needed." : "No CI run is pending."
            }
        case .aiReview:
            // Holds only matter while a review of the current head is still pending.
            let holdApplies = link != nil
                && !["done", "cancelled", "archived"].contains(task.status)
                && !["reviewed_all_clear", "reviewed_clean_pending", "reviewed_with_findings"]
                    .contains(task.aiReviewState ?? "")
                && task.reviewBlockedCategory != "review_gave_up"
                && Self.isWaitingForCurrentHeadAIReview(task)
            if startAIReviewTarget != nil {
                result.waitsOnPerson = !startAIReviewPending
                result.nextStep = startAIReviewPending ? "Waiting on Boss to start the review."
                    : "Waiting on you. Start review to review this pull request."
            } else if context.runtime?.dispatchWaitReason == "dispatch_paused" && holdApplies {
                result.waitsOnPerson = true
                result.mergeAction = .resumeDispatch
                result.nextStep = "Waiting on you. Resume dispatch to let the review start."
            } else if context.runtime?.nextActor == "external" && holdApplies {
                result.nextStep = "Waiting on the review provider. Boss resumes when the hold clears."
            } else if task.hasInProgressRevision && tone != .progress && result.applyRevisionActor(task) {
                // The revision is blocked on someone other than Boss.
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
            // The engine's answered-and-waiting line is not, and stays visible.
            let lines = detail.split(separator: "\n").map(String.init)
            let isAnsweredLine = { (line: String) in line.hasPrefix(WorkBlockedBadge.answeredWaitingPrefix) }
            result.detail = lines.filter(isAnsweredLine).joined(separator: "\n")
            let evidence = lines.filter { !isAnsweredLine($0) }.joined(separator: "\n")
            if !evidence.isEmpty {
                result.findingDetails.append(evidence)
            }
            // The engine's next step, when it sends one, names the action more precisely.
            result.nextStep = tone == .neutral ? "No revision is pending."
                : task.inProgressRevisionStatus?.nextStep ?? (result.waitsOnPerson ? "Waiting on you. Show revisions to inspect the blocked revision."
                : task.inProgressRevisionStatus?.nextActor == "external"
                    ? "Waiting on an external dependency. Boss continues when it clears."
                    : "Waiting on Boss to continue the revision.")
        }
        let reviewerActive = !["done", "cancelled", "archived"].contains(task.status)
            && (task.blockedReason == "awaiting_gatekeeper"
                || ["queued", "evaluating"].contains(task.backgroundReviewState ?? ""))
        if reviewerActive && !(id == .merge && task.mergePopoverStatus != nil) {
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

private extension WorkCardStatus {
    /// Names who a running revision waits on when that is not Boss. Returns
    /// false when Boss itself is the next actor, leaving the caller's wording.
    mutating func applyRevisionActor(_ task: WorkTask) -> Bool {
        switch task.inProgressRevisionStatus?.nextActor {
        case "human":
            waitsOnPerson = true
            mergeAction = .openRevision
            nextStep = "Waiting on you. Show revisions to inspect the blocked revision."
            return true
        case "external":
            nextStep = "Waiting on an external dependency. Boss continues when it clears."
            return true
        default:
            return false
        }
    }
}
