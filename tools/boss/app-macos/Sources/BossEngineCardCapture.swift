import AppKit
import SwiftUI

/// Render engine regression-test output through the real card and popover.
@MainActor
enum BossEngineCardCapture {
    private static var window: NSWindow?

    private static func boardColumn(_ title: String, key: WorkBoardColumnKey, model: ChatViewModel) -> some View {
        let items = model.workItems(in: key)
        return VStack(alignment: .leading, spacing: 8) {
            Text(title).font(.title3).bold()
            if items.isEmpty {
                Text("No cards").font(.caption).foregroundStyle(.secondary)
            } else {
                ForEach(items) { item in
                    let revisions = model.inReviewRevisions(forParentTaskID: item.id)
                        .map { WorkCardRevisionRollup(revision: $0) }
                    let snapshot = WorkCardSnapshot.build(task: item, context: WorkCardSnapshotContext(
                        column: key, inReviewRevisions: revisions, showsMergeWhenReady: true
                    ))
                    WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {}, onMergeWhenReady: {})
                }
            }
        }.frame(width: items.isEmpty ? 100 : 340, alignment: .topLeading)
    }

    static func start(path: String, fixture: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        do {
            let data = try Data(contentsOf: URL(fileURLWithPath: fixture))
            let payload = try JSONSerialization.jsonObject(with: data) as? [String: Any]
            let parser = EngineClient(socketPath: BossEnginePaths.production().socketPath)
            guard let raw = payload?["task"] as? [String: Any], let task = parser.parseTask(raw) else {
                throw CocoaError(.fileReadCorruptFile)
            }
            let revisionTasks = (payload?["revisions"] as? [[String: Any]] ?? []).compactMap(parser.parseTask)
            let revisions = revisionTasks.filter(\.isFoldedRevision).map { WorkCardRevisionRollup(revision: $0) }
            let showBoard = payload?["board"] as? Bool ?? false
            let model = ChatViewModel(paths: BossEnginePaths.production())
            model.choresByProductID = [task.productID: [task]]
            model.productLevelRevisionsByProductID = [task.productID: revisionTasks]
            model.selectedWorkProductID = task.productID
            model.navigator.mode = .kanban
            model.includeChores = true
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                column: task.boardColumn, inReviewRevisions: revisions, showsMergeWhenReady: true
            ))
            let boardWidth = [WorkBoardColumnKey.doing, .review, .done].reduce(CGFloat(508)) {
                $0 + (model.workItems(in: $1).isEmpty ? 100 : 340)
            }
            let requestedSize = BossCaptureArgs.shared.captureSize
            let width = requestedSize?.width ?? (showBoard ? boardWidth : 780)
            let view = VStack(alignment: .leading, spacing: 16) {
                Text(payload?["caption"] as? String ?? "Engine card").font(.headline)
                HStack(alignment: .top, spacing: 20) {
                    if showBoard {
                        boardColumn("Doing", key: .doing, model: model)
                        boardColumn("Review", key: .review, model: model)
                        boardColumn("Merging", key: .done, model: model)
                    } else {
                        WorkBoardCardView(snapshot: snapshot, onOpenTerminal: {}, onMergeWhenReady: {})
                            .frame(width: 340)
                    }
                    if let merge = snapshot.statuses.first(where: { $0.id == .merge }) {
                        WorkCardStatusPopoverContent(status: merge,
                            mergeActions: WorkMergeActionHandlers(startReview: {}, requestMerge: {}, openRunningRevision: {}))
                            .frame(width: 400, alignment: .topLeading)
                    }
                }
            }.padding(24).frame(width: width, alignment: .topLeading)
                .fixedSize(horizontal: false, vertical: true)
                .frame(minHeight: requestedSize?.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: view)
            let size = requestedSize ?? host.fittingSize
            let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.contentView = host
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            BossCaptureWindowConfiguration.prepare(captureWindow)
            window = captureWindow
            DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    // Preserve the rejected render for diagnosis without treating it as evidence.
                    if let (_, bitmap) = try? BossWindowCapture.windowBitmap(captureWindow),
                       let data = bitmap.representation(using: .png, properties: [:]) {
                        try? data.write(to: URL(fileURLWithPath: path + ".failed.png"))
                    }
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
