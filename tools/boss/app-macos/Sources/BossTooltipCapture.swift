import AppKit
import SwiftUI
import UpdateCore

/// Quiet, isolated invalidation probe: --capture-reveal-state=tooltip-churn.
/// Measures app scene evaluations, a mounted card, and exposed tracking areas.
/// A hidden capture cannot measure the system tooltip's visible duration.
@MainActor
enum BossTooltipCapture {
    static var enabled: Bool { BossRevealCapture.state == "tooltip-churn" }
    static let model = ChatViewModel(paths: BossEnginePaths.production())
    private static var sceneBodies = 0

    static func recordSceneBody() {
        if enabled { sceneBodies += 1 }
    }

    static func start(path: String, updateModel: UpdateModel) {
        guard enabled else { return }
        Task { @MainActor in
            do {
                model.engine.stop()
                seedBoard()
                // Fixture captures own their window: command-line launches can
                // have no WindowGroup window on macOS 26 (FB21087054).
                let content = NSHostingView(rootView: ContentView()
                    .environmentObject(model).environmentObject(updateModel))
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1600, height: 800),
                    styleMask: [.titled], backing: .buffered, defer: false)
                window.contentView = content
                try await Task.sleep(for: .seconds(1))
                content.layoutSubtreeIfNeeded()
                guard model.boardDiagnostics.viewport(for: "stationary-card") != nil else {
                    throw BossWindowCapture.CaptureError.emptyBounds
                }
                for updates in [false, true] {
                    try await measure(content: content, updates: updates)
                }
                try BossWindowCapture.captureWindow(window, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("tooltip capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func seedBoard() {
        let product = WorkProduct(id: "tooltip-product", name: "Tooltip tracking", slug: "tooltip-tracking",
            description: "", repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")
        model.products = [product]
        model.selectedWorkProductID = product.id
        model.navigationMode = .work
        model.navigator.mode = .kanban
        model.boardLoad.noteSnapshot(product.id)
        model.isBossPanelCollapsed = true
        model.choresByProductID = [product.id: [card("stationary-card", "Stationary card", ordinal: 0),
                                               card("changing-card", "Updated card", ordinal: 1)]]
        model.presentationUpdates.flush()
    }

    private static func card(_ id: String, _ name: String, ordinal: Int) -> WorkTask {
        var task = WorkTask(id: id, productID: "tooltip-product", projectID: nil, kind: "chore",
            name: name, description: "", status: "todo", priority: "high", ordinal: ordinal,
            prURL: nil, deletedAt: nil, createdAt: "", updatedAt: "")
        task.effortLevel = "medium"
        return task
    }

    private static func views(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap { views($0) }
    }

    private static func measure(content: NSView, updates: Bool) async throws {
        let start = ProcessInfo.processInfo.systemUptime
        let initialScenes = sceneBodies
        let initialSequence = model.boardDiagnostics.entries.last?.sequence ?? 0
        let cardID = model.boardDiagnostics.token("stationary-card")
        var areas = views(content).flatMap(\.trackingAreas)
        print("TOOLTIP_TRACKING initial_areas=\(areas.count)")
        var trackingAdditions = 0
        var trackingRemovals = 0
        for tick in 0..<6 {
            if updates { model.choresByProductID["tooltip-product"]?[1].name = "Updated card \(tick)" }
            model.presentationUpdates.flush()
            try await Task.sleep(for: .seconds(1))
            content.layoutSubtreeIfNeeded()
            let nextAreas = views(content).flatMap(\.trackingAreas)
            let oldIDs = Set(areas.map(ObjectIdentifier.init))
            let newIDs = Set(nextAreas.map(ObjectIdentifier.init))
            trackingAdditions += newIDs.subtracting(oldIDs).count
            trackingRemovals += oldIDs.subtracting(newIDs).count
            areas = nextAreas
        }
        let seconds = ProcessInfo.processInfo.systemUptime - start
        let cardReplacements = model.boardDiagnostics.entries.filter {
            $0.sequence > initialSequence && $0.event == "card-viewport-mounted" && $0.fields["id"] == cardID
        }.count
        print("TOOLTIP_CHURN phase=\(updates ? "updates" : "idle") seconds=\(seconds) scene_evaluations=\(sceneBodies - initialScenes) card_replacements=\(cardReplacements) tracking_additions=\(trackingAdditions) tracking_removals=\(trackingRemovals)")
    }
}
