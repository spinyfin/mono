import SwiftUI

/// Real `WorkBoardCardItem` (the card with its board-level modifiers) for a
/// Review and a Done card carrying recorded provenance, and for Review cards
/// whose failing checks Boss is fixing with and without a queue rejection.
@MainActor
enum WorkBoardCardComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-board-card",
        summary: "Kanban work card as mounted on the board",
        defaultSize: CGSize(width: 360, height: 220),
        states: ["review", "done", "fixing-checks", "queue-rejected-checks"],
        makeView: { context in AnyView(makeView(state: context.state)) }
    )

    private static func blockingState(for state: String?) -> WorkMergeBlockingState? {
        let kind: String
        let label: String
        switch state {
        case "fixing-checks": (kind, label) = (MergeBlockingKind.repairingChecks, "Fixing checks")
        case "queue-rejected-checks": (kind, label) = (MergeBlockingKind.queueRejectedCi, "Queue rejected: CI")
        default: return nil
        }
        return WorkMergeBlockingState(
            kind: kind, badgeLabel: label, statusLine: "Boss is repairing the failing checks",
            tooltip: "Boss is repairing the failing checks. Your merge request stands.", nextActor: "boss"
        )
    }

    private static func makeView(state: String?) -> some View {
        let isDone = state == "done"
        let model = ComponentCaptureContext.makeDisconnectedModel()
        var task = WorkTask(
            id: "card-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "",
            status: isDone ? "done" : "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 42
        task.mergeBlockingState = blockingState(for: state)
        if task.mergeBlockingState != nil {
            task.ciRequiredState = "fail"
        }
        task.provenance = WorkProvenance.parse([
            "creator_kind": "review", "creator_label": "Review", "created_at": task.createdAt,
            "summary": "Created from PR #4870 post-merge PR review (2 findings)",
        ])
        let column: WorkBoardColumnKey = isDone ? .done : .review
        let snapshot = WorkCardSnapshot.build(
            task: task, context: WorkCardSnapshotContext(column: column, projectName: "Boss")
        )
        return WorkBoardCardItem(
            task: task, column: column, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
    }
}
