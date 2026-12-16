import AppKit
import SwiftUI

/// Quiet real-card and settings rendering for light-review quota routing.
@MainActor
enum BossLightReviewCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        if CommandLine.arguments.contains("--capture-review-driver-recovery") {
            BossReviewDriverCapture.start(path: path)
            return
        }
        let before = CommandLine.arguments.contains("--capture-light-review-before")
        let claude = "claude: Current week (all models) quota exhausted (100% used)"
        let reset = "; quota reset or retry at 2026-12-16T00:00:00Z"
        let waits = before ? [
            "waiting for reviewer driver: \(claude)\(reset)",
            "waiting for reviewer driver: \(claude)\(reset)",
            "waiting for reviewer driver: \(claude)\(reset)"
        ] : [
            "Light review queued with agy (gemini-4-hydrogen); Claude quota fallback",
            "waiting for reviewer driver: agy: quota exhausted (100% used); \(claude)\(reset)",
            "waiting for reviewer driver: agy: credentials unavailable: agy credentials missing or invalid: login expired; \(claude)\(reset)",
            "Light review queued with agy (gemini-4-hydrogen); Claude quota fallback; waiting for review-pool reservation"
        ]
        let names = ["Light review ready to dispatch", "Both drivers out of quota", "Fallback credentials unavailable", "Fallback waiting for pool space"]
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("Light review routing — \(before ? "before" : "after")").font(.title2.bold())
            HStack(alignment: .top, spacing: 16) {
                ForEach(waits.indices, id: \.self) { index in
                    let snapshot = snapshot(name: names[index], label: waits[index], reason: before ? "driver_quota" : index == 0 ? "review_batch" : index == 3 ? "review_reservation" : "driver_quota")
                    VStack(alignment: .leading, spacing: 12) {
                        WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {})
                        if let status = snapshot.statuses.first(where: { $0.id == .aiReview }) {
                            WorkCardStatusPopoverContent(status: status)
                        }
                    }.frame(width: 320)
                }
            }
            Form { CodeReviewDriversSection() }
                .formStyle(.grouped)
                .frame(height: 260)
                .environmentObject(model)
        }
        .padding(24)
        .frame(width: before ? 1040 : 1376)
        .background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: view)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: before ? 1040 : 1376, height: 900),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.contentView = host
        window = captureWindow
        host.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("light review capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func snapshot(name: String, label: String, reason: String) -> WorkCardSnapshot {
        var task = WorkTask(id: name, productID: "fixture", projectID: nil, kind: "chore",
                            name: name, description: "", status: "in_review", priority: "medium", ordinal: 1,
                            prURL: "https://github.com/spinyfin/mono/pull/42", deletedAt: nil,
                            createdAt: "2026-12-12T12:00:00Z", updatedAt: "2026-12-12T12:00:00Z")
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        task.aiReviewState = "review_queued"
        task.reviewSection = .pending
        task.reviewSectionReported = true
        var runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "ready", runStatus: nil,
                                      executionID: "capture-review", dispatchRetryAt: nil,
                                      dispatchWaitReason: reason, dispatchWaitSince: nil,
                                      dispatchWaitLabel: label)
        runtime.queuedDisplay = QueuedDisplay(["text": label])
        return WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
            column: .review, projectName: "Boss", runtime: runtime,
            liveStatus: WorkCardLiveStatus.resolve(task: task, column: .review, runtime: runtime, liveState: nil),
            showsTerminalButton: true))
    }
}
