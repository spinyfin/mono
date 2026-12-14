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
        let retryState = CommandLine.arguments.first { $0.hasPrefix("--capture-merge-retry=") }
            .map { String($0.dropFirst("--capture-merge-retry=".count)) }
        if retryState == "after" || retryState == "network" || retryState == "stale-retry" {
            let reason = retryState == "network" ? "GitHub temporarily unavailable" : "GitHub rate limit"
            let detail = "\(reason); Boss will retry at 21:02 UTC"
            if retryState == "stale-retry" {
                task.ciRequiredState = "in_progress"
            }
            task.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "abcdef123456",
                                               reason: "waiting_for_checks", detail: detail)
            task.mergePopoverStatus = WorkMergePopoverStatus(summary: retryState == "network" ? "Merge: GitHub unavailable" : "Merge: GitHub rate limit",
                                                            detail: detail, tone: "progress")
        }
        if retryState == "waiting-ci" {
            task.ciRequiredState = "in_progress"
            task.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "abcdef123456",
                                               reason: "waiting_for_checks", detail: nil)
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: waiting for checks",
                detail: "Required checks are running. The merge will continue when its requirements are met.",
                tone: "progress")
        }
        if retryState == "exhausted" {
            let detail = "GitHub rate limit after six attempts. Merge again to retry."
            task.mergeIntent = WorkMergeIntent(status: "needs_review", reason: "github_retry_exhausted", detail: detail)
            task.mergePopoverStatus = WorkMergePopoverStatus(summary: "Merge: retry limit reached",
                                                            detail: detail, tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge")
        }
        model.choresByProductID = ["product": [task]]
        if retryState == "before" {
            model.mergeErrorNoticesByTaskID[task.id] = "This PR could not be merged; check it on GitHub and try again."
        } else if retryState == "unanswered" {
            model.mergeErrorNoticesByTaskID[task.id] = "GitHub is rate-limiting this merge; try again shortly."
        } else if retryState == nil {
            model.mergeWhenReady(for: task) // Disconnected send exercises the real error path.
        }
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
            column: .review, showsMergeWhenReady: true
        ))
        let view = VStack(alignment: .leading, spacing: 20) {
            Text((retryState == nil || retryState == "before" || retryState == "unanswered")
                 ? "Ready review card after a failed send"
                 : "Merge after a temporary GitHub failure").font(.headline)
            WorkBoardObservedCard(id: task.id, column: .review, style: .classic, model: model)
            if retryState == "after" || retryState == "network" || retryState == "exhausted"
                || retryState == "stale-retry" || retryState == "waiting-ci",
               let status = snapshot.statuses.first(where: { $0.id == .merge }) {
                WorkCardStatusPopoverContent(status: status)
            }
        }.padding(24).frame(width: 420)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 520),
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
