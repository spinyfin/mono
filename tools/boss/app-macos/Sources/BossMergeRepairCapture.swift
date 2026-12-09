import AppKit
import SwiftUI

/// Quiet rendering of the engine payload path, including oversized input.
@MainActor
enum BossMergeRepairCapture {
    private static var window: NSWindow?

    static func review(count: Int, oversized: Bool = false) -> WorkMergeRepairReview {
        WorkMergeRepairReview(
            summary: "The conflict fix changed behavior in \(count) \(count == 1 ? "file" : "files") and needs your review before merging.",
            items: (0..<count).map { index in
                .init(file: oversized ? String(repeating: "long_path/", count: 100) + "file.rs" : "tools/boss/engine/work-db/src/feature_\(index).rs",
                      description: oversized ? String(repeating: "Changed which requests can resume. ", count: 100) : "Allows previously rejected requests to resume")
            },
            detail: "Full review evidence stays in the detail view. " + String(repeating: "Additional comparison evidence. ", count: 100)
        )
    }

    static func status(count: Int, oversized: Bool = false) -> WorkCardStatus {
        var task = WorkTask(id: "repair", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Review the conflict fix", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        let review = review(count: count, oversized: oversized)
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: review, summary: "Merge: review needed", detail: review.summary + "\nReview these changes, then request the merge again.", tone: "attention"
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let view = VStack(alignment: .leading, spacing: 16) {
            Text("Conflict fix review popovers").font(.title2.bold())
            HStack(alignment: .top, spacing: 16) {
                ForEach([1, 5, 20], id: \.self) { count in
                    VStack(alignment: .leading) {
                        Text("\(count) \(count == 1 ? "file" : "files")").font(.headline)
                        WorkCardStatusPopoverContent(status: status(count: count))
                    }
                }
                VStack(alignment: .leading) {
                    Text("Oversized single item").font(.headline)
                    WorkCardStatusPopoverContent(status: status(count: 1, oversized: true))
                }
            }
        }.padding(20)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 520),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("merge repair capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
