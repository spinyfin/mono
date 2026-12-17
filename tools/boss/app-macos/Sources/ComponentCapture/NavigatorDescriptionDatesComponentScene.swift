import SwiftUI

/// The two Navigator surfaces that show a work-item description: the brief
/// preview and the fallback detail, with engine audit stamps in the text.
@MainActor
enum NavigatorDescriptionDatesComponentScene {
    static let scene = ComponentCaptureScene(
        name: "navigator-description-dates",
        summary: "Navigator brief preview and fallback detail with engine audit stamps",
        defaultSize: CGSize(width: 700, height: 460),
        states: ["brief-preview", "fallback-detail"],
        makeView: { context in
            let description = """
            Keep keyboard navigation consistent across the detail pane.

            [parking] epoch 1797300000: waiting for design review.

            [engine-reconcile] epoch 1797386400: requeued after `2026-12-15 19:16 UTC`, last seen 2026-12-15 19:16 UTC.
            """
            if context.state == "fallback-detail" {
                return AnyView(fallback(description: description).padding(16))
            }
            return AnyView(WorkItemBriefEditor(
                documentID: "fixture", title: "Original brief", source: description,
                draft: .constant(description), isEditing: false, remoteChanged: false, readOnly: false,
                onEdit: {}, onCancel: {}, onSave: {}, onReload: {}
            ).padding(16))
        }
    )

    private static func fallback(description: String) -> NavigatorFallbackDetail {
        func task(_ id: String, name: String) -> WorkTask {
            WorkTask(
                id: id, productID: "fixture", projectID: nil, kind: "chore", name: name,
                description: description, status: "in_review", priority: "medium", ordinal: 0,
                prURL: nil, deletedAt: nil,
                createdAt: "2026-12-13T16:00:00Z", updatedAt: "2026-12-14T17:30:00Z"
            )
        }
        return NavigatorFallbackDetail(slot: .activity, context: NavigatorDetailContext(
            model: ComponentCaptureContext.makeDisconnectedModel(),
            root: task("root", name: "Improve keyboard routing"),
            ask: task("ask", name: "Address review feedback"),
            isReadOnly: false
        ))
    }
}
