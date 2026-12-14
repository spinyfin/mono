import AppKit
import SwiftUI

@MainActor
enum BossMergeReviewWordingCapture {
    private static var window: NSWindow?

    /// Renders representative engine payloads in the real popover and detail views.
    static func start(path: String) {
        let prior = CommandLine.arguments.contains("--capture-prior-review-wording")
        let raw = "no complete text patch for packages/contracts/src/lesson-plan.ts"
        let concern = "GitHub did not provide the full change to packages/contracts/src/lesson-plan.ts, so Boss could not compare it."
        let review = WorkMergeRepairReview(
            summary: "The latest changes need your review before merging.", items: [],
            detail: raw, primaryConcern: prior ? raw : concern
        )
        let lead = "Boss could not confirm that the automatic fix kept the changes you approved.\n"
        let view = VStack(alignment: .leading, spacing: 16) {
            Text("Merge review wording").font(.title2.bold())
            HStack(alignment: .top, spacing: 16) {
                MergeRepairReviewDetail(review: review, close: {})
                VStack(alignment: .leading, spacing: 16) {
                    Text("Unclassified branch change").font(.headline)
                    WorkCardStatusPopoverContent(status: WorkCardStatus(
                        id: .merge, tone: .attention, symbol: "arrow.triangle.branch",
                        summary: "Merge: review needed",
                        detail: (prior ? lead : "") + "The branch changed outside the automatic repair.\nCompare the conflict-fix commits with the approved changes. Accept the fix and request the merge, or request a revision."
                    ))
                    Text("Review-finding fix").font(.headline)
                    WorkCardStatusPopoverContent(status: WorkCardStatus(
                        id: .merge, tone: .attention, symbol: "arrow.triangle.branch",
                        summary: "Merge: review needed",
                        detail: (prior ? lead : "") + "The updated changes need attention.\nCompare the updated commits with the approved changes. Accept the fix and request the merge, or request a revision."
                    ))
                }
            }
        }
        .padding(20)
        .background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: view)
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: host.fittingSize),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = host
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Merge review wording capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
