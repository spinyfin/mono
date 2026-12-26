import SwiftUI

/// Hand-written status-summary fixtures rendered by the real blocked card.
@MainActor
enum CiRepairStatusComponentScene {
    static let scene = ComponentCaptureScene(
        name: "ci-repair-status",
        summary: "Blocked CI card with queued, retried, exhausted or missing repair",
        defaultSize: CGSize(width: 440, height: 300),
        states: [
            "queued", "retried", "exhausted", "missing", "ended", "waiting-human",
            "retry-failed", "retry-overdue", "suppressed", "maintenance", "opt-out",
        ],
        makeView: { context in
            let state = context.state ?? "missing"
            let phrase: String
            switch state {
            case "queued": phrase = "CI failure repair in progress"
            case "retried": phrase = "Waiting for CI after a retry; no repair running"
            case "exhausted": phrase = "CI repair attempts used up (3/3)"
            case "ended": phrase = "No CI repair running: previous repair ended without a push"
            case "waiting-human": phrase = "CI repair is waiting for you"
            case "retry-failed": phrase = "CI retry failed; no repair queued"
            case "retry-overdue": phrase = "CI retry result is overdue; check CI before continuing"
            case "suppressed": phrase = "No CI repair running: automatic repair was paused for this commit"
            case "maintenance": phrase = "No CI repair running: automatic PR maintenance is disabled"
            case "opt-out": phrase = "No CI repair running: the PR label disables automatic repair"
            default: phrase = "No CI repair running: no repair queued"
            }
            let model = ComponentCaptureContext.makeDisconnectedModel()
            var task = WorkTask(
                id: "ci-repair-fixture", productID: "fixture", projectID: nil, kind: "chore",
                name: "Fix flaky cache revalidation test", description: "",
                status: "blocked", priority: "medium", ordinal: 0,
                prURL: "https://github.com/spinyfin/mono/pull/5592",
                deletedAt: nil, createdAt: "1800000000", updatedAt: "1800000000",
                lastStatusActor: "engine", blockedReason: state == "exhausted" ? "ci_failure_exhausted" : "ci_failure"
            )
            task.blockedStatusSummary = StatusReasonSummary(
                tone: state == "queued" || state == "retried" ? "pending" : "attention",
                summary: "Blocked: \(phrase)"
            )
            model.choresByProductID["fixture"] = [task]
            let snapshot = model.workCardSnapshot(
                for: task, column: task.boardColumn, isSelected: false,
                isFrontierHighlighted: false, boardStyle: .productDefault, liveState: nil
            )
            return AnyView(WorkBoardCardView(snapshot: snapshot)
                .frame(width: 380)
                .padding(24)
                .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
