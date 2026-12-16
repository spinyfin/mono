import AppKit
import SwiftUI

/// Full-app capture adapter for the work-item history tab.
///
/// The view and fixture construction live in `WorkHistoryComponentScene` so
/// the headless component harness (`//tools/boss/app-macos:component_capture`)
/// and full-app `--capture-reveal-state=history-*` plans render identical UI.
@MainActor
enum BossHistoryCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let size = BossCaptureArgs.shared.captureSize ?? WorkHistoryComponentScene.defaultSize
        let view = WorkHistoryComponentScene.makeView(state: state, size: size)
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "History [isolated capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("history capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
