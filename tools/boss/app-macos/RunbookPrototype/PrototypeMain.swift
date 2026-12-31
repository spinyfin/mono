import AppKit
import Darwin
import Foundation

@main
struct PrototypeMain {
    @MainActor private static var delegate: PrototypeAppDelegate?

    @MainActor
    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        // Keep NSApplication.run() outside Swift concurrency so main-actor timers and UI updates never starve.
        Task { await start() }
        app.run()
    }

    @MainActor
    private static func start() async {
        do {
            let arguments = Array(CommandLine.arguments.dropFirst())
            if arguments == ["--verify"] {
                try await PrototypeVerification.run()
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture" {
                try await PrototypeCapture.run(output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            guard arguments.isEmpty else {
                throw PrototypeError("Usage: runbook_prototype [--verify | --capture /abs/output/dir]")
            }

            let store = RunbookStore(
                persistence: RunbookPersistence(backend: .defaultInteractiveBackend()),
                delayScale: 1.0,
                autoAdvanceInitialAgent: true,
                liveTerminalEnabled: true
            )
            let app = NSApplication.shared
            app.setActivationPolicy(.regular)
            let appDelegate = PrototypeAppDelegate(store: store)
            app.delegate = appDelegate
            appDelegate.openWindow()
            app.activate(ignoringOtherApps: true)
            self.delegate = appDelegate
        } catch {
            fputs("runbook_prototype: \(error)\n", stderr)
            exit(1)
        }
    }
}
