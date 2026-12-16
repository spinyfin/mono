import AppKit
import SwiftUI

/// Render the engine's owner-question regression outputs through the real
/// board membership, section builders and cards, without an engine connection.
@MainActor
enum BossOwnerQuestionsCapture {
    private static var window: NSWindow?

    static func start(path: String, fixture: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        do {
            let data = try Data(contentsOf: URL(fileURLWithPath: fixture))
            let payload = try JSONSerialization.jsonObject(with: data) as? [String: Any]
            let parser = EngineClient(socketPath: BossEnginePaths.production().socketPath)
            guard let rows = payload?["tasks"] as? [[String: Any]],
                  let rootJSON = payload?["root"] as? [String: Any],
                  let root = parser.parseTask(rootJSON), let projection = root.navigator?.root,
                  let navigatorSection = projection.knownSection else {
                throw CocoaError(.fileReadCorruptFile)
            }
            let tasks = rows.compactMap(parser.parseTask)
            guard tasks.count == rows.count else { throw CocoaError(.fileReadCorruptFile) }
            let view = VStack(alignment: .leading, spacing: 24) {
                Text("Navigator · \(navigatorSection.title)").font(.headline)
                WorkNavigatorRow(
                    row: NavigatorRow(task: root, projection: projection,
                                      matchingAskID: nil, section: navigatorSection),
                    project: nil, width: 784, isSelected: false, isWorkerActive: false
                )
                Divider()
                HStack(alignment: .top, spacing: 24) {
                    ForEach([WorkBoardColumnKey.backlog, .review], id: \.self) { column in
                        let rows = tasks.filter { !$0.isFoldedRevision && $0.boardColumn == column }
                        let sections = column == .review
                            ? ChatViewModel.reviewSections(items: rows)
                            : [WorkBoardSection(id: column.rawValue, title: column.title, items: rows)]
                        VStack(alignment: .leading, spacing: 12) {
                            Text(column.title).font(.title2.bold())
                            if rows.isEmpty {
                                Text("No cards").foregroundStyle(.secondary)
                            }
                            ForEach(sections) { section in
                                if !section.items.isEmpty {
                                    Text(section.title).font(.headline)
                                    ForEach(section.items) { task in
                                        WorkBoardCardView(
                                            snapshot: WorkCardSnapshot.build(task: task,
                                                context: WorkCardSnapshotContext(column: column)),
                                            onOpenTerminal: {}
                                        )
                                    }
                                }
                            }
                        }.frame(width: 380, alignment: .topLeading)
                    }
                }
            }.padding(24)
                .frame(width: 832, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: view)
            let captureWindow = NSWindow(
                contentRect: NSRect(origin: .zero, size: host.fittingSize),
                styleMask: [.titled], backing: .buffered, defer: false
            )
            captureWindow.contentView = host
            BossCaptureWindowConfiguration.prepare(captureWindow)
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
                do {
                    captureWindow.contentView?.layoutSubtreeIfNeeded()
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("Owner question capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        } catch {
            fputs("Owner question fixture failed: \(error)\n", stderr)
            exit(1)
        }
    }
}
