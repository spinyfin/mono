import AppKit
import SwiftUI
import UpdateCore

/// Quiet Automations-tab fixtures: `--capture-reveal-state=automations-sidebar`
/// (list visible) and `automations-sidebar-hidden` (list collapsed) with
/// `--capture-to`.
@MainActor
enum BossAutomationsCapture {
    private static var window: NSWindow?

    static func start(path: String, hidden: Bool, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let product = WorkProduct(
            id: "Boss", name: "Boss", slug: "boss", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: ""
        )
        model.products = [product]
        model.selectedWorkProductID = product.id
        model.automationsByProductID[product.id] = [
            AppAutomation(
                id: "auto-nightly", shortID: 12, productID: product.id,
                name: "Nightly triage", repoRemoteURL: nil,
                trigger: .schedule(cron: "0 0 * * *", timezone: "America/Los_Angeles"),
                standingInstruction: "Check for stale review threads.",
                openTaskLimit: 3, catchUpWindowSecs: 900, enabled: true,
                createdVia: "ui", createdAt: "", updatedAt: "",
                lastFiredAt: nil, lastOutcome: "skipped", nextDueAt: nil
            ),
            AppAutomation(
                id: "auto-weekday", shortID: 13, productID: product.id,
                name: "Weekday maintenance", repoRemoteURL: nil,
                trigger: .schedule(cron: "0 14 * * 1-5", timezone: "America/Los_Angeles"),
                standingInstruction: "Open chores for CI flakes.",
                openTaskLimit: 2, catchUpWindowSecs: 900, enabled: true,
                createdVia: "ui", createdAt: "", updatedAt: "",
                lastFiredAt: nil, lastOutcome: "produced_task", nextDueAt: nil
            ),
        ]
        model.automationsFetchStateByProductID[product.id] = .loaded
        model.selectedAutomationID = "auto-nightly"
        model.setNavigationMode(.automations, refreshWorkOnEntry: false)
        model.isAutomationsSidebarHidden = hidden
        model.defaults.set(300.0, forKey: "boss.automations.sidebarWidth")
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1500, height: 800),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(
            rootView: ContentView().environmentObject(model).environmentObject(updateModel)
        )
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
            } catch {
                preconditionFailure("Initial Automations render failed: \(error)")
            }
            let workFrames = splitColumnFrames(captureWindow.contentView!)
            precondition(!workFrames.isEmpty, "Mounted Work split must have measurable columns")
            let workHidden = model.isWorkSidebarHidden
            BossWorkSearchCapture.pressSidebarToggle(captureWindow)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) {
                captureWindow.contentView?.layoutSubtreeIfNeeded()
                precondition(model.isAutomationsSidebarHidden == !hidden)
                precondition(model.isWorkSidebarHidden == workHidden)
                precondition(splitColumnFrames(captureWindow.contentView!) == workFrames,
                             "Automations toggle resized a mounted Work split column")
                BossWorkSearchCapture.pressSidebarToggle(captureWindow)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) {
                    captureWindow.contentView?.layoutSubtreeIfNeeded()
                    precondition(model.isAutomationsSidebarHidden == hidden)
                    precondition(splitColumnFrames(captureWindow.contentView!) == workFrames)
                    fputs("Automations toolbar button clicked twice; mounted Work column frames stayed \(workFrames)\n", stderr)
                    BossWorkSearchCapture.verifyToolbar(captureWindow, mode: .automations)
                    do {
                        try BossWindowCapture.captureWindow(captureWindow, to: path)
                        NSApp.terminate(nil)
                    } catch {
                        fputs("automations capture failed: \(error)\n", stderr)
                        exit(1)
                    }
                }
            }
        }
    }

    private static func splitColumnFrames(_ view: NSView) -> [NSRect] {
        let own = (view as? NSSplitView)?.arrangedSubviews.map(\.frame) ?? []
        return own + view.subviews.flatMap { splitColumnFrames($0) }
    }
}
