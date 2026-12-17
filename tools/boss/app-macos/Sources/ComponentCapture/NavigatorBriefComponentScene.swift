import SwiftUI

/// The Navigator's two brief views over a description that carries
/// engine-written instants.
@MainActor
enum NavigatorBriefComponentScene {
    private static let brief = """
    Retry uploads that fail with a transient error.

    ## Recorded answer (2026-12-19T06:51:17Z)

    Proceed with exponential backoff.
    """

    static let scene = ComponentCaptureScene(
        name: "navigator-brief",
        summary: "Navigator brief preview and fallback detail with engine-written instants",
        defaultSize: CGSize(width: 640, height: 480),
        states: ["preview", "fallback"],
        makeView: { context in
            let root = task(id: "capture-root", description: brief)
            let ask = task(id: "capture-ask", description: "Address the review notes from 2026-12-19T08:05:00Z.")
            return AnyView(Group {
                if context.state == "fallback" {
                    NavigatorFallbackDetail(
                        slot: .activity,
                        context: NavigatorDetailContext(
                            model: ChatViewModel(socketPath: "/tmp/boss-capture-unused.sock"),
                            root: root, ask: ask, isReadOnly: true))
                } else {
                    WorkItemBriefEditor(documentID: root.id, title: "Brief", source: brief,
                        draft: .constant(brief), isEditing: false, remoteChanged: false, readOnly: false,
                        onEdit: {}, onCancel: {}, onSave: {}, onReload: {})
                }
            }
            .padding(16)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    private static func task(id: String, description: String) -> WorkTask {
        WorkTask(id: id, productID: "fixture", projectID: nil, kind: "task", name: "Retry failed uploads",
                 description: description, status: "active", priority: "medium", ordinal: 1,
                 prURL: nil, deletedAt: nil, createdAt: "1797460000", updatedAt: "1797460000")
    }
}
