import AppKit
import SwiftUI

/// Real card views with deterministic wire-state fixtures, isolated from live work.
@MainActor
enum BossCardStatusCapture {
    private static var window: NSWindow?

    static func snapshot(_ index: Int, liveStatus: String = "Running the app tests") -> WorkCardSnapshot {
        let names = ["No PR yet", "CI running", "CI failed", "AI findings",
                     "Conflict deferred", "Conflict needs attention", "Worker active", "Revision in flight", "In merge queue", "Merge requested waiting", "Dequeued"]
        var task = WorkTask(
            id: "card-status-\(index)", productID: "fixture", projectID: "project", kind: "task",
            name: names[index], description: "", status: index == 0 ? "todo" : "in_review",
            priority: "medium", ordinal: index,
            prURL: index == 0 ? nil : "https://github.com/spinyfin/mono/pull/\(4160 + index)",
            deletedAt: nil, createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 40 + index
        if index > 0 {
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = "reviewed_all_clear"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: clean", systemImage: "checkmark.shield", tooltip: "Current head reviewed clean"
            )
        }
        if index == 1 { task.ciRequiredState = "in_progress" }
        if index == 2 {
            task.blockedReason = "ci_failure_exhausted"
            task.ciRequiredState = "fail"
            task.ciRequiredDetail = #"[{"name":"mac-app-build","conclusion":"FAILURE"}]"#
        }
        if index == 3 {
            task.aiReviewState = "reviewed_with_findings"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: findings", systemImage: "exclamationmark.bubble",
                tooltip: "Review found issues in the current head", findingsMarkdown: "Check the error handling."
            )
        }
        if index == 4 || index == 5 {
            task.prMergeableState = "conflicting"
            task.conflictResolutionDeferred = index == 4
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                statusLine: index == 4 ? "Resolution waits for a merge request" : "Automatic conflict resolution failed",
                tooltip: index == 4 ? "Conflicts resolve when merge is requested" : "Conflict needs attention"
            )
        }
        if index == 8 {
            task.mergeQueueState = "queued"
            task.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS"}"#
        }
        if index == 9 { task.mergeIntent = WorkMergeIntent(status: "active", detail: "Waiting for review") }
        if index == 10 {
            task.mergeBlockingState = WorkMergeBlockingState(kind: MergeBlockingKind.queueRejected,
                badgeLabel: "Rejected", statusLine: "Removed by queue policy", tooltip: "Queue policy rejected the request")
        }
        if index == 7 { task.hasInProgressRevision = true }
        let worker: WorkerLiveState? = index == 6 ? WorkerLiveState(
            name: "Spock", slotId: 1, runId: "capture-worker", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: "bazel", lastToolEndedAt: nil,
            activity: .working, liveStatus: liveStatus, liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        ) : nil
        if index == 6 { task.status = "active" }
        var context = WorkCardSnapshotContext(
            column: index == 6 ? .doing : index == 0 ? .backlog : .review,
            projectName: "Boss", liveState: worker, liveStatus: worker?.liveStatus,
            showsTerminalButton: index > 0, showsMergeWhenReady: index > 0 && index != 6
        )
        if index == 10 {
            task.name = "Ready with every footer action"
            task.mergeBlockingState = nil
            task.hasAttachments = true
            task.reviewGuideLifecycle = "generating"
            task.reviewGuideReadableVersionId = "previous-guide"
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
            context.deferredScopeItems = [DeferredScopeAttention(
                item: WorkAttentionItem(
                    id: "attention", executionID: "fixture", workItemID: nil,
                    kind: "deferred_scope", status: "open", title: "Scope decision",
                    bodyMarkdown: "", createdAt: "", resolvedAt: nil, convertedTaskID: nil
                ), sourceWorkItemID: task.id
            )]
        }
        return WorkCardSnapshot.build(task: task, context: context)
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Kanban card states").font(.title2.bold())
            ForEach(0..<3) { row in
                HStack(alignment: .top, spacing: 16) {
                    ForEach(0..<4) { column in
                        if row * 4 + column < 11 {
                        WorkBoardCardView(snapshot: snapshot(row * 4 + column), onFocusAgent: {}, onOpenTerminal: {})
                            .frame(width: 280)
                        }
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1216, height: 900, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1216, height: 900),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Card status capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
