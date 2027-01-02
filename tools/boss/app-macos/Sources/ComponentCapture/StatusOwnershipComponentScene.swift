import SwiftUI

/// Real status popovers with unrelated reviewer activity and combined repair evidence.
@MainActor
enum StatusOwnershipComponentScene {
    static let scene = ComponentCaptureScene(
        name: "status-ownership",
        summary: "Owner actions during background review and a single repair Details disclosure",
        defaultSize: CGSize(width: 1380, height: 820),
        states: ["queued", "evaluating", "held", "repair-collapsed", "repair-expanded"],
        makeView: { context in AnyView(makeView(state: context.state ?? "queued")) }
    )

    private static func task() -> WorkTask {
        WorkTask(id: "status-ownership", productID: "fixture", projectID: nil, kind: "chore",
                 name: "Improve keyboard routing", description: "", status: "in_review", priority: "medium",
                 ordinal: nil, prURL: "https://github.com/example/repo/pull/42",
                 deletedAt: nil, createdAt: "", updatedAt: "")
    }

    private static func panel(_ status: WorkCardStatus, task: WorkTask, expanded: Bool = false) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let row = WorkBoardCardStatusRow.forNavigator(statuses: [status], task: task, model: model)
        return WorkCardStatusPopoverContent(
            status: status, detailsExpanded: expanded, onFocusAgent: row.onFocusAgent,
            onRevealFindings: row.onRevealFindings, onRevealRevision: row.onRevealRevision,
            onGrantCiFixAttempt: row.onGrantCiFixAttempt, onStartAIReview: row.onStartAIReview,
            mergeActions: row.mergeActions
        )
        .background(.background)
        .border(.separator)
    }

    private static func makeView(state: String) -> some View {
        var card = task()
        if state == "held" {
            card.status = "blocked"
            card.blockedReason = "awaiting_gatekeeper"
        } else {
            card.backgroundReviewState = state == "evaluating" ? "evaluating" : "queued"
        }
        card.ciRequiredState = "fail"
        card.reviewBlockedCategory = "ci_fix_exhausted"
        card.aiReviewState = "review_not_required"
        card.hasInProgressRevision = true
        card.inProgressRevisionStatus = StatusReasonSummary(
            tone: "attention", summary: "Revision needs your decision", detail: "Choose how the revision should proceed.",
            nextActor: "human"
        )
        let live = WorkerLiveState(name: "Spock", slotId: 1, runId: "fixture-worker", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .waitingForInput,
            liveStatus: "Waiting for your input", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
        let statuses = WorkCardStatus.build(task: card, context: .init(column: .review, liveState: live))
        let fixture = card
        return VStack(alignment: .leading, spacing: 18) {
            if state.hasPrefix("repair") {
                HStack(alignment: .top, spacing: 16) {
                    ForEach([0, 1, 3], id: \.self) { count in
                        let review = WorkMergeRepairReview(
                            summary: "Inspect the automatic repair before merging.",
                            items: (0..<count).map { .init(file: "Sources/Feature\($0).swift", description: "Adjusted keyboard handling.") },
                            detail: "The repair changes keyboard routing."
                        )
                        let status = WorkCardStatus(id: .merge, tone: .attention, symbol: "exclamationmark.triangle",
                            summary: "Merge: review needed", detail: "Review the automatic fix, then request the merge again.",
                            findingDetails: ["The earlier merge request ended while the revision was running."],
                            repairReview: review, link: URL(string: fixture.prURL!),
                            nextStep: "Waiting on you.", waitsOnPerson: true, mergeAction: .requestMerge)
                        panel(status, task: fixture, expanded: state == "repair-expanded")
                    }
                }
            } else {
                HStack(alignment: .top, spacing: 16) {
                    ForEach(statuses.filter { [.ci, .aiReview, .revision].contains($0.id) }) { status in
                        panel(status, task: fixture)
                    }
                }
                HStack(alignment: .top, spacing: 16) {
                    ForEach(statuses.filter { $0.id == .worker }) { status in panel(status, task: fixture) }
                    let idle = WorkCardStatus.build(task: fixture, context: .init(column: .review))
                    ForEach(idle.filter { $0.id == .worker }) { status in panel(status, task: fixture) }
                    let workers = WorkCardStatus.build(task: fixture, context: .init(column: .review, attachedWorkers: [live,
                        WorkerLiveState(name: "Kirk", slotId: 2, runId: "second-worker", model: "gpt-6",
                            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
                            liveStatus: "Updating tests", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)]))
                    ForEach(workers.filter { $0.id == .worker }) { status in panel(status, task: fixture) }
                }
            }
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
