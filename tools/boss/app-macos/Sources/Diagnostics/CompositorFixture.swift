import SwiftUI

/// Even an indirect AppKit focus request cannot reveal this test window.
final class CompositorTestWindow: NSWindow {
    override func order(_ place: NSWindow.OrderingMode, relativeTo otherWin: Int) {
        guard place == .out else { return }
        super.order(place, relativeTo: otherWin)
    }

    override func orderFront(_ sender: Any?) {}
    override func orderFrontRegardless() {}
    override func makeKeyAndOrderFront(_ sender: Any?) {}
}

@MainActor
enum CompositorFixtureData {
    static func seed(_ model: ChatViewModel) {
        // A simulated engine does not answer the Designs request. Seed the
        // settled list so that surface does not introduce a fixture-only spinner.
        model.applyProductDesignDocsList(productID: "idle-product", state: .loaded(tree: DesignDocTree(
            repoRemoteURL: "https://example.invalid/fixture/workspace", ownerRepo: "fixture/workspace",
            branch: "main", gitRef: "fixture",
            entries: (0..<10).map { DesignDocEntry(path: "docs/design-\($0).md", size: 100) },
            fetchedAt: "2026-12-28T00:00:00Z")))
        let store = model.workerConversations
        let item = CoordinatorChatItem(id: "compositor-tool", seq: 1, updatedSeq: 1, tsMs: 0,
            kind: .toolCall(CoordinatorChatToolCallItem(toolCallId: "compositor-tool", blockedByAutoMode: false,
                status: .inProgress, title: "Inspecting project files", toolKind: .read,
                input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: nil)))
        let snapshot = WorkerConversationSnapshot(items: [item], runStatus: "running")
        store.model(runId: "idle-run-0").receiveUpdate(snapshot)
        store.transport = WorkerConversationTransport(requestPage: { [weak store] runID, _ in
            let requestID = UUID().uuidString
            DispatchQueue.main.async {
                store?.model(runId: runID).receivePage(snapshot, requestId: requestID)
            }
            return requestID
        })
    }
}
