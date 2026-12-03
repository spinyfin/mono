import AppKit
import SwiftUI

/// Quiet fixture of the confirmation and actual board error path.
@MainActor
enum BossMergeRecoveryCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        var task = WorkTask(id: "merge-card", productID: "product", projectID: nil,
                            kind: "chore", name: "Merge reviewed changes", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        task.reviewSection = .ready
        task.ciRequiredState = "success"
        model.choresByProductID = ["product": [task]]
        model.mergeWhenReady(for: task) // Disconnected send exercises the real error path.
        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Merge confirmation").font(.headline)
            MergeWhenReadyControl(onConfirm: {}, showConfirmation: true)
            Text("Ready review card after a failed send").font(.headline)
            WorkBoardObservedCard(id: task.id, column: .review, style: .classic, model: model)
        }.padding(24).frame(width: 420)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 400),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("merge recovery capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
