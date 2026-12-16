import AppKit
import SwiftUI
import UpdateCore

/// Exercises registration and the real Ghostty pane against an isolated engine.
/// A capture plan can compare two engines in one quiet app launch.
@MainActor
enum BossCoordinatorStartupCapture {
    static func start(path: String, updateModel: UpdateModel) {
        func argument(_ name: String) -> String? {
            CaptureInvocation.arguments.first { $0.hasPrefix(name + "=") }
                .map { String($0.dropFirst(name.count + 1)) }
        }
        guard BossEnginePaths.isIsolatedInstance,
              ProcessInfo.processInfo.environment["BOSS_ENGINE_AUTOSTART"] == "0",
              let socket = argument("--capture-startup-socket"), socket.hasPrefix("/"),
              !BossEnginePaths.isProductionPath(socket),
              let expected = argument("--capture-startup-expect"), ["waiting", "visible"].contains(expected)
        else {
            fputs("coordinator startup capture requires an isolated socket and waiting/visible expectation\n", stderr)
            exit(1)
        }
        let stem = URL(fileURLWithPath: socket).deletingPathExtension().path
        let model = ChatViewModel(paths: BossEnginePaths(socketPath: socket, pidPath: stem + ".pid",
                                                       controlTokenPath: stem + ".control-token"))
        model.setNavigationMode(.work)
        model.isBossPanelCollapsed = false
        model.bossPanelWidth = 520
        let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 1100, height: 720)
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.title = "Boss [coordinator startup capture]"
        window.contentView = NSHostingView(rootView: ContentView()
            .environmentObject(model).environmentObject(updateModel))
        BossCaptureWindowConfiguration.prepare(window, ephemeral: true)
        window.contentView?.layoutSubtreeIfNeeded()
        let started = ProcessInfo.processInfo.systemUptime
        Task { @MainActor in
            do {
                try await wait { model.isAppSessionRegistered }
                let registeredMs = Int((ProcessInfo.processInfo.systemUptime - started) * 1000)
                if expected == "visible" {
                    try await wait {
                        terminal(in: window.contentView)?.containsVisibleText("Coordinator conversation restored") == true
                    }
                    if let host = terminal(in: window.contentView) {
                        CoordinatorStartupTrace.mark("viewport_output_observed", session: host.session.id)
                    }
                } else {
                    try await Task.sleep(for: .seconds(BossCaptureArgs.shared.captureAfter))
                    guard terminal(in: window.contentView) == nil else {
                        throw Failure("expected attachment to wait for history import")
                    }
                }
                let observedMs = Int((ProcessInfo.processInfo.systemUptime - started) * 1000)
                if expected == "visible" {
                    // Viewport text arrives before the asynchronous renderer presents it.
                    // Keep the observation timing separate from screenshot settling.
                    try await Task.sleep(for: .seconds(BossCaptureArgs.shared.captureAfter))
                }
                try BossWindowCapture.captureWindow(window, to: path)
                let trace: [String: Any] = ["expected": expected, "registered_ms": registeredMs,
                                          "observed_ms": observedMs,
                                          "captured_ms": Int((ProcessInfo.processInfo.systemUptime - started) * 1000),
                                          "has_output": terminal(in: window.contentView)?.hasVisibleOutput == true]
                try JSONSerialization.data(withJSONObject: trace, options: [.prettyPrinted, .sortedKeys])
                    .write(to: URL(fileURLWithPath: path + ".json"))
                model.engine.stop()
                NSApp.terminate(nil)
            } catch {
                model.engine.stop()
                fputs("coordinator startup capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func terminal(in view: NSView?) -> GhosttyTerminalHostView? {
        guard let view else { return nil }
        if let host = view as? GhosttyTerminalHostView, host.session.role == .boss { return host }
        for child in view.subviews {
            if let host = terminal(in: child) { return host }
        }
        return nil
    }

    private static func wait(_ ready: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(30)
        while !ready() {
            guard ContinuousClock.now < deadline else { throw Failure("startup did not reach the expected stage") }
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    private struct Failure: Error { let message: String; init(_ message: String) { self.message = message } }
}
