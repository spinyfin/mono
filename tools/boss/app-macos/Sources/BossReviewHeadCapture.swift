import AppKit
import SwiftUI

/// Representative review wire states rendered by the real card and popover.
@MainActor
enum BossReviewHeadCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        let items = ["No findings", "One non-blocking finding", "Four non-blocking findings",
                     "Cycle limit reached", "Review skipped", "No review scheduled"]
        let snapshots = items.enumerated().map { index, name in
            var task = WorkTask(
                id: "review-head-\(index)", productID: "fixture", projectID: "project", kind: "task",
                name: name, description: "", status: "in_review", priority: "medium", ordinal: index,
                prURL: "https://github.com/spinyfin/mono/pull/4381", deletedAt: nil,
                createdAt: "2026-12-12T12:00:00Z", updatedAt: "2026-12-12T12:00:00Z"
            )
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = index < 3 ? "reviewed_all_clear" : "review_not_required"
            let count = index == 1 ? 1 : index == 2 ? 4 : 0
            let skip = index == 3 ? "skipped_cycle_cap" : index == 4 ? "skipped_noop" : nil
            let label = count > 0 ? "AI review: \(count) non-blocking finding\(count == 1 ? "" : "s")" : index < 3 ? "AI review: clean" : index == 3
                ? "AI review: cycle limit reached" : index == 4 ? "AI review: not verified clean" : "No AI review scheduled"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: label, systemImage: "checkmark.shield", tooltip: label,
                findingCount: count, skipGateOutcome: skip
            )
            return WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        }
        let view = VStack(alignment: .leading, spacing: 16) {
            Text("Review head and verdict states").font(.title2.bold())
            ForEach(Array(snapshots.enumerated()), id: \.offset) { _, snapshot in
                HStack(alignment: .top, spacing: 20) {
                    WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {}).frame(width: 340)
                    WorkCardStatusPopoverContent(status: snapshot.statuses.first { $0.id == .aiReview }!)
                }
            }
        }
        .padding(24)
        .frame(width: 1080, height: 1500, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let capture = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1080, height: 1500),
                               styleMask: [.titled], backing: .buffered, defer: false)
        capture.contentView = NSHostingView(rootView: view)
        window = capture
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(capture, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Review head capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
