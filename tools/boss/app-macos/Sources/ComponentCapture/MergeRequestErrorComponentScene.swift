import SwiftUI

/// Render engine merge refusals on the production button and review header.
@MainActor
enum MergeRequestErrorComponentScene {
    private struct Fixture: Decodable {
        let message: String
        let acceptedAction: String?
    }

    static let scene = ComponentCaptureScene(
        name: "merge-request-error",
        summary: "Merge error feedback from a supplied engine reply",
        defaultSize: CGSize(width: 720, height: 300),
        states: ["reply"],
        makeView: { context in
            guard let path = context.fixtureFile else { throw CocoaError(.fileNoSuchFile) }
            let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: URL(fileURLWithPath: path)))
            let model = ComponentCaptureContext.makeDisconnectedModel()
            model.isConnected = true
            let task = WorkTask(
                id: "merge-error", productID: "fixture", projectID: nil, kind: "chore",
                name: "Improve keyboard routing", description: "", status: "in_review", priority: "medium",
                ordinal: nil, prURL: "https://github.com/example/repo/pull/1", deletedAt: nil,
                createdAt: "", updatedAt: ""
            )
            model.taskIndexByID = [task.id: task]
            model.mergeRequestIDsByTaskID[task.id] = "merge-request"
            if let action = fixture.acceptedAction {
                model.applyEventForTest(.mergeWhenReadyAccepted(
                    workItemID: task.id, requestID: "merge-request", prURL: task.prURL!, action: action
                ))
            } else {
                model.applyEventForTest(.workError(message: fixture.message, requestId: "merge-request"))
            }
            return AnyView(VStack(alignment: .leading, spacing: 20) {
                Text(task.name).font(.headline)
                WorkItemMergeAction(model: model, task: task, surface: "capture", showsFeedback: true)
                Divider()
                ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: nil,
                    inlineGuide: InlineReviewGuideHeader(versionID: nil, comparisonID: nil, artifact: nil,
                                                        openVersion: { _ in }))
            }
            .padding(20)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading))
        }
    )
}
