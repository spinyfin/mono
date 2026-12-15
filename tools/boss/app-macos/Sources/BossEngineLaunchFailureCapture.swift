import AppKit
import SwiftUI
import UpdateCore

/// Quiet real-window fixture for the engine launch failure / recovery state:
/// `--capture-reveal-state=engine-launch-failure --capture-to <png>`
/// (or `engine-launch-gave-up`).
@MainActor
enum BossEngineLaunchFailureCapture {
    private static var window: NSWindow?

    static func start(path: String, gaveUp: Bool, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.isConnected = false
        model.setNavigationMode(.work)

        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1060, height: 680),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(
            rootView: ContentView()
                .environmentObject(model)
                .environmentObject(updateModel)
        )
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()

        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            let lockError = "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
            if gaveUp {
                model.setEngineSupervisionStateForTest(.gaveUp(attempts: 6, lastError: lockError))
            } else {
                model.setEngineSupervisionStateForTest(.restartFailed(attempt: nil, message: lockError, willRetry: true))
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                captureWindow.contentView?.layoutSubtreeIfNeeded()
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("engine launch failure capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }
}
