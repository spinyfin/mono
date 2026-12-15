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
            let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 780, height: 540)
            let view = VStack(alignment: .leading, spacing: 16) {
                Text(payload?["caption"] as? String ?? "Engine card").font(.headline)
                HStack(alignment: .top, spacing: 20) {
                    WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {}, onMergeWhenReady: {})
                        .frame(width: 340)
                    if let merge = snapshot.statuses.first(where: { $0.id == .merge }) {
                        WorkCardStatusPopoverContent(status: merge,
                            mergeActions: WorkMergeActionHandlers(startReview: {}, requestMerge: {}))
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
