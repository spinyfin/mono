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
            detail: "Compare the changed request handling with the original approval.",
            primaryConcern: "The conflict fix allows requests that the approved changes rejected."
        )
    }

    static func status(count: Int, oversized: Bool = false) -> WorkCardStatus {
        var task = WorkTask(id: "repair", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Review the conflict fix", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        let review = review(count: count, oversized: oversized)
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: review, summary: "Merge: review needed", detail: (review.primaryConcern ?? review.summary) + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.", tone: "attention"
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        if CommandLine.arguments.contains("--capture-merge-review-details") {
            let detailWindow = MergeRepairReviewWindow.makeWindow(
                review: reportedReview, prURL: URL(string: "https://github.com/spinyfin/mono/pull/4502"),
                actions: MergeRepairReviewActions(workItemID: "fixture", presentConfirmation: {}, merge: {}, requestRevision: {})
            )
            capture(detailWindow, path: path)
            return
        }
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
        capture(captureWindow, path: path)
    }

    static var reportedReview: WorkMergeRepairReview {
        let paths = ["tools/boss/protocol/src/types/task.rs", "tools/boss/app-macos/Sources/Models.swift",
                     "tools/boss/app-macos/Sources/WorkCardStatus.swift", "tools/boss/engine/work-db/src/merge_popover.rs",
                     "tools/boss/engine/work-db/src/merge_popover_tests.rs", "tools/boss/engine/merge-intent-review/src/omitted_patch_tests.rs"]
        let descriptions = ["Retains `repair_review` on `MergePopoverStatus`",
                            "Keeps decoding the structured repair-review payload",
                            "Keeps structured review presentation on merge icons",
                            "Keeps populating structured repair-review details",
                            "Retains coverage for structured review payloads",
                            "Retains tests that expect structured repair reviews"]
        return WorkMergeRepairReview(
            summary: "The conflict fix retained structured repair reviews.",
            items: zip(paths, descriptions).map { .init(file: $0.0, description: $0.1) },
            detail: "Check whether retaining this field and its rendering is intended before accepting the conflict fix.",
            primaryConcern: "The conflict fix kept main’s repair review field and rendering, which this PR removed."
        )
    }

    private static func capture(_ captureWindow: NSWindow, path: String) {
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
