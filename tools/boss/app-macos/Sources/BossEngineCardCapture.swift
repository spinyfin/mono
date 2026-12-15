import AppKit
import SwiftUI

/// Render engine regression-test output through the real card and popover.
@MainActor
enum BossEngineCardCapture {
    private static var window: NSWindow?

    static func start(path: String, fixture: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        do {
            let data = try Data(contentsOf: URL(fileURLWithPath: fixture))
            let payload = try JSONSerialization.jsonObject(with: data) as? [String: Any]
            let parser = EngineClient(socketPath: BossEnginePaths.production().socketPath)
            guard let raw = payload?["task"] as? [String: Any], let task = parser.parseTask(raw) else {
                throw CocoaError(.fileReadCorruptFile)
            }
            let revisions = (payload?["revisions"] as? [[String: Any]] ?? [])
                .compactMap(parser.parseTask)
                .map { WorkCardRevisionRollup(revision: $0) }
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                column: .review, inReviewRevisions: revisions, showsMergeWhenReady: true
            ))
            let questions = (payload?["questions"] as? [[String: Any]] ?? []).compactMap(parser.parseTask)
            let actions = MergeRepairReviewActions(workItemID: task.id, presentConfirmation: {}, merge: {}, requestRevision: {})
            let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 780, height: 540)
            let view = VStack(alignment: .leading, spacing: 16) {
                Text(payload?["caption"] as? String ?? "Engine card").font(.headline)
                if CommandLine.arguments.contains("--capture-ended-details"),
                   let status = task.mergePopoverStatus, let note = status.endedRequest {
                    MergeRequestEndedDetails(summary: status.summary, note: note,
                        prURL: task.prURL.flatMap(URL.init(string:)), actions: actions,
                        showComparison: CommandLine.arguments.contains("--capture-ended-diff"))
                } else {
                    HStack(alignment: .top, spacing: 20) {
                        VStack(alignment: .leading) {
                            Text("Review · \(task.reviewSection?.title ?? "Pending")").font(.caption.bold())
                            WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {}, onMergeWhenReady: {}, repairReviewActions: actions)
                                .frame(width: 340)
                        }
                        if !questions.isEmpty {
                            VStack(alignment: .leading) {
                                Text("Needs Attention").font(.caption.bold())
                                ForEach(questions) { question in
                                    WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: question,
                                        context: WorkCardSnapshotContext(column: .review)), onOpenTerminal: {})
                                        .frame(width: 390)
                                }
                            }
                        } else if let merge = snapshot.statuses.first(where: { $0.id == .merge }) {
                            WorkCardStatusPopoverContent(status: merge,
                                mergeActions: WorkMergeActionHandlers(startReview: {}, requestMerge: {}))
                        }
                    }
                }
                Spacer(minLength: 0)
            }.padding(24).frame(width: size.width, height: size.height, alignment: .topLeading)
            let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.contentView = NSHostingView(rootView: view)
            BossCaptureWindowConfiguration.prepare(captureWindow)
            window = captureWindow
            DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("Engine card capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        } catch {
            fputs("Engine card fixture failed: \(error)\n", stderr)
            exit(1)
        }
    }
}
