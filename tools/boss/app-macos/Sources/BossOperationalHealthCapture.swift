import AppKit
import SwiftUI

/// Quiet capture of the operational-health surfaces. Requires an isolated
/// socket and `--capture-fixture-conditions` plus one of:
/// `--capture-operational-health`, `--capture-ci-card-notice`,
/// `--capture-ci-owner-banner`.
@MainActor
enum BossOperationalHealthCapture {
    private static var window: NSWindow?

    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode && (
            CommandLine.arguments.contains("--capture-operational-health")
                || CommandLine.arguments.contains("--capture-ci-card-notice")
                || CommandLine.arguments.contains("--capture-ci-owner-banner")
        )
    }

    static func schedule(to path: String, after delay: TimeInterval) {
        guard BossEnginePaths.isIsolatedInstance else {
            fputs("operational health capture requires an isolated socket\n", stderr)
            exit(1)
        }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.engineConditionsEnabled = true
        model.engineConditions = OperationalHealthFixture.conditions()
        model.engineHealthIssues = [OperationalHealthFixture.ownerHealthIssue()]

        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1_060, height: 640),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Operational Health [agent capture]"
        if CommandLine.arguments.contains("--capture-ci-card-notice") {
            let row = WorkCardCiOperationalNoticeRow(notice: OperationalHealthFixture.cardNotice())
                .padding(16)
                .frame(width: 520, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(Color(nsColor: .windowBackgroundColor))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                        )
                )
                .padding(24)
            captureWindow.contentView = NSHostingView(rootView: row)
        } else if CommandLine.arguments.contains("--capture-ci-owner-banner") {
            let banner = EngineHealthBanner(
                issues: [OperationalHealthFixture.ownerHealthIssue()],
                onUnpauseDispatch: {}
            )
            .frame(width: 1_060, alignment: .leading)
            captureWindow.contentView = NSHostingView(rootView: banner)
        } else {
            captureWindow.contentView = NSHostingView(
                rootView: OperationalHealthView().environmentObject(model)
            )
        }
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                print("operational health capture written to \(path)")
                NSApp.terminate(nil)
            } catch {
                fputs("operational health capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}