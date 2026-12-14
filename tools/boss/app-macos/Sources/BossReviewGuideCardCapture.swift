import AppKit
import SwiftUI

/// Captures real Review cards for each guide lifecycle, without an engine.
@MainActor
enum BossReviewGuideCardCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let states: [(String, String?, String?, Bool)] = [
            ("No guide yet", nil, nil, false),
            ("Automatically skipped: design document", nil, nil, false),
            ("Generating first guide", "generating", nil, false),
            ("Current guide ready", "ready", "version", false),
            ("Older head: regenerate", "ready", "version", true),
            ("Refreshing older guide", "generating", "version", true),
            ("Generation failed: retry", "failed", nil, false),
            ("Refresh failed: retry", "failed", "version", true),
        ]
        let tasks = states.enumerated().map { index, state in
            var task = WorkTask(
                id: "guide-card-\(index)", productID: "fixture", projectID: nil,
                kind: index == 1 ? "design" : "chore", name: state.0,
                description: "", status: "in_review", priority: "medium", ordinal: index,
                prURL: "https://github.com/spinyfin/mono/pull/4900", deletedAt: nil,
                createdAt: "2026-12-14T12:00:00Z", updatedAt: "2026-12-14T12:00:00Z"
            )
            task.reviewGuideEligible = index != 1
            task.reviewGuideSkipReason = index == 1 ? "Automatic guides are skipped for design and investigation documents." : nil
            task.reviewGuideLifecycle = state.1
            task.reviewGuideReadableVersionId = state.2
            task.reviewGuideStaleSource = state.3
            task.reviewGuideError = state.1 == "failed" ? "Source access refused" : nil
            task.ciRequiredState = "success"
            task.reviewSection = .ready
            return task
        }
        model.choresByProductID = ["fixture": tasks]
        model.taskIndexByID = Dictionary(uniqueKeysWithValues: tasks.map { ($0.id, $0) })
        let view = HStack(alignment: .top, spacing: 20) {
            ForEach(0..<2) { column in
                VStack(alignment: .leading, spacing: 12) {
                    ForEach(Array(tasks[(column * 4)..<(column * 4 + 4)])) { task in
                        WorkBoardSectionItemsView(items: [task], column: .review,
                                                  boardStyle: .productDefault, model: model)
                    }
                }.frame(width: 440)
            }
        }.padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 948, height: 820),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("review guide card capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
