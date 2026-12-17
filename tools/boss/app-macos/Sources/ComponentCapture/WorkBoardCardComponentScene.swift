import SwiftUI

/// Real `WorkBoardCardItem` (the card with its board-level modifiers) for a
/// Review and a Done card carrying recorded provenance.
@MainActor
enum WorkBoardCardComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-board-card",
        summary: "Kanban work card as mounted on the board",
        defaultSize: CGSize(width: 360, height: 220),
        states: ["review", "done"],
        makeView: { context in AnyView(makeView(isDone: context.state == "done")) }
    )

    private static func makeView(isDone: Bool) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        var task = WorkTask(
            id: "card-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "",
            status: isDone ? "done" : "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 42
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
