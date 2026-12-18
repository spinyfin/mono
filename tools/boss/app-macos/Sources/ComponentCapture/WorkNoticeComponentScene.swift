import SwiftUI

/// Renders the real notice after a refusal overtakes an ordered board reply.
@MainActor
enum WorkNoticeComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-notice",
        summary: "Request refusal after a queued move confirmation or board snapshot",
        defaultSize: CGSize(width: 720, height: 130),
        states: ["confirmation", "tree", "dismissed", "merge-recording-failure"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            if context.state == "merge-recording-failure" {
                let path = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                try Data().write(to: path)
                defer { try? FileManager.default.removeItem(at: path) }
                MergeClickLedger.shared.reset(journal: MergeClickJournal(directory: path.path))
                defer { MergeClickLedger.shared.reset(journal: MergeClickJournal(directory: nil)) }
                MergeClickLedger.shared.recordBlockedPress(workItemID: "notice-card", surface: "navigator_header", reason: "Disconnected")
                return AnyView(VStack(alignment: .leading, spacing: 12) {
                    if let message = model.workErrorMessage {
                        WorkNoticeBanner(message: message, onDismiss: model.dismissWorkErrorMessage)
                    }
                    Text("Merge click recording").font(.callout).padding(.horizontal, 14)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor)))
            }
            let product = WorkProduct(
                id: "notice-product", name: "Example", slug: "example", description: "",
                repoRemoteURL: nil, status: "active",
                createdAt: "2026-12-17T12:00:00Z", updatedAt: "2026-12-17T12:00:00Z"
            )
            let task = WorkTask(
                id: "notice-card", productID: product.id, projectID: nil, kind: "chore",
                name: "Move this card", description: "", status: "done", priority: "medium",
                ordinal: nil, prURL: nil, deletedAt: nil,
                createdAt: "2026-12-17T12:00:00Z", updatedAt: "2026-12-17T12:00:00Z"
            )
            model.products = [product]
            model.selectedWorkProductID = product.id
            model.optimisticColumnByTaskID[task.id] = .done
            model.pendingMoveOriginByTaskID[task.id] = .backlog
            model.applyEventForTest(.workError(message: "Unrelated operation refused. Please try again.", requestId: "other-request"))
            if context.state == "tree" {
                model.applyEventForTest(.workTree(
                    product: product, projects: [], tasks: [], chores: [task],
                    taskRuntimes: [], dependencies: [], ideas: []
                ))
            } else {
                model.applyEventForTest(.workItemUpdated(item: .chore(task)))
            }
            if context.state == "dismissed" { model.dismissWorkErrorMessage() }
            return AnyView(VStack(alignment: .leading, spacing: 12) {
                if let message = model.workErrorMessage {
                    WorkNoticeBanner(message: message, onDismiss: model.dismissWorkErrorMessage)
                }
                Text(task.name + " · Done").font(.callout).padding(.horizontal, 14)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
