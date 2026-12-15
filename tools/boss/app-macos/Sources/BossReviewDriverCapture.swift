import AppKit
import SwiftUI

/// Renders production cards and popovers with the engine's recovery states.
@MainActor
enum BossReviewDriverCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let before = CommandLine.arguments.contains("--capture-review-driver-before")
        let raw = "waiting for reviewer driver: agy: E1215 10:55:51.081146 errorreport.go:287 generating and executing: transport error (ResourceExhausted, HTTP 429): Individual quota reached. Resets in 103h10m7s.; quota reset or retry pending"
        let waits = [
            "Reviewer moved from agy to claude: agy quota exhausted, resets in ~4 days",
            "Reviewer moved from agy to codex: agy quota exhausted, resets in ~4 days",
            "waiting for reviewer driver: agy: quota exhausted, resets in ~4 days; codex: quota exhausted, resets in ~4 days; quota reset or retry pending",
            "Reviewer dropped (agy): quota exhausted, resets in ~4 days; review finished with completed members",
            "waiting for reviewer driver: agy: credentials unavailable, reset unknown; quota reset or retry pending",
            "waiting for reviewer driver: agy: quota exhausted, resets in ~2 hours; quota reset or retry pending"
        ]
        let names = ["Unused reviewer available", "Only the used reviewer available", "All held; no reports yet",
                     "All held; one clean report", "Credentials unavailable", "Short hold stays assigned"]
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("Review driver recovery — \(before ? "before" : "after")").font(.title2.bold())
            ForEach(0..<2, id: \.self) { row in
                HStack(alignment: .top, spacing: 18) {
                    ForEach(0..<3, id: \.self) { column in
                        let index = row * 3 + column
                        let oldLabel = index == 4
                            ? "waiting for reviewer driver: agy: credentials unavailable: agy credentials missing or invalid: login expired; quota reset or retry pending"
                            : index == 5 ? raw.replacingOccurrences(of: "103h10m7s", with: "2h10m7s") : raw
                        let snapshot = snapshot(name: names[index], label: before ? oldLabel : waits[index],
                                                before: before, completed: !before && index == 3,
                                                moved: !before && index < 2)
                        VStack(alignment: .leading, spacing: 12) {
                            WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {})
                            if let status = snapshot.statuses.first(where: { $0.id == .aiReview }) {
                                WorkCardStatusPopoverContent(status: status)
                            }
                        }.frame(width: 340)
                    }
                }
            }
        }.padding(24).frame(width: 1104).background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: view)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1104, height: 1400),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.contentView = host
        window = captureWindow
        host.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("review driver capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func snapshot(name: String, label: String, before: Bool, completed: Bool, moved: Bool) -> WorkCardSnapshot {
        var task = WorkTask(id: name, productID: "fixture", projectID: nil, kind: "chore",
                            name: name, description: "", status: "in_review", priority: "medium", ordinal: 1,
                            prURL: "https://github.com/spinyfin/mono/pull/5019", deletedAt: nil,
                            createdAt: "2026-12-15T12:00:00Z", updatedAt: "2026-12-15T12:00:00Z")
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        task.aiReviewState = completed ? "reviewed_all_clear" : "review_queued"
        task.reviewSection = .pending
        task.reviewSectionReported = true
        task.aiReviewBadge = AIReviewBadgePresentation(
            label: completed ? "AI review: clean" : "AI review queued", systemImage: completed ? "checkmark.seal" : "clock",
            tooltip: before ? "Waiting for a review-pool slot.\nNo reviewed commit is recorded." : label)
        var runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: completed ? "completed" : "ready", runStatus: nil,
                                      executionID: "capture-review", dispatchRetryAt: nil,
                                      dispatchWaitReason: completed ? nil : moved ? "review_batch" : "driver_quota", dispatchWaitSince: nil,
                                      dispatchWaitLabel: completed ? nil : label)
        if !completed { runtime.queuedDisplay = QueuedDisplay(["text": label]) }
        return WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
            column: .review, projectName: "Boss", runtime: runtime,
            liveStatus: WorkCardLiveStatus.resolve(task: task, column: .review, runtime: runtime, liveState: nil),
            showsTerminalButton: true))
    }
}
