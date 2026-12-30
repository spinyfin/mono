import AppKit
import SwiftUI

@main
struct PrototypeMain {
    @MainActor
    static func main() async {
        do {
            let arguments = Array(CommandLine.arguments.dropFirst())
            let directory = try fixtureDirectory()
            let samples = try await Task.detached { try ReviewSample.load(from: directory) }.value
            let state = ReviewState(samples: samples)
            if arguments == ["--verify"] {
                try PrototypeVerification.run(state)
                try await ReadingPositionVerification.run(samples: samples)
                return
            }
            if arguments.count == 2, arguments[0] == "--capture" {
                try await PrototypeCapture.run(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                return
            }
            guard arguments.isEmpty else {
                throw PrototypeError("Usage: review_prototype [--verify | --capture /absolute/output/directory]")
            }
            let app = NSApplication.shared
            app.setActivationPolicy(.regular)
            let delegate = PrototypeDelegate(state: state)
            app.delegate = delegate
            delegate.openWindow()
            app.activate(ignoringOtherApps: true)
            app.run()
            withExtendedLifetime(delegate) {}
        } catch {
            FileHandle.standardError.write(Data("review_prototype: \(error)\n".utf8))
            exit(1)
        }
    }

    private static func fixtureDirectory() throws -> URL {
        let relative = "lib/swift/diff-viewer/ReviewPrototype/Fixtures"
        let environment = ProcessInfo.processInfo.environment
        let roots = [
            environment["BUILD_WORKSPACE_DIRECTORY"],
            environment["RUNFILES_DIR"].map { $0 + "/_main" },
            environment["TEST_SRCDIR"].map { $0 + "/_main" },
            FileManager.default.currentDirectoryPath,
        ].compactMap { $0 }
        guard let directory = roots.map({ URL(fileURLWithPath: $0).appendingPathComponent(relative) })
            .first(where: { FileManager.default.fileExists(atPath: $0.appendingPathComponent("2886.json").path) }) else {
            throw PrototypeError("Local fixture runfiles are missing")
        }
        return directory
    }
}

@MainActor
final class PrototypeDelegate: NSObject, NSApplicationDelegate {
    let state: ReviewState
    var window: NSWindow?
    init(state: ReviewState) { self.state = state }

    func openWindow() {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1_440, height: 1_000),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.title = "Review Lab — local interactive prototype"
        window.minSize = NSSize(width: 680, height: 740)
        window.contentView = NSHostingView(rootView: ReviewScreen(state: state))
        window.center()
        window.makeKeyAndOrderFront(nil)
        self.window = window
        let menu = NSMenu()
        let appItem = NSMenuItem()
        menu.addItem(appItem)
        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Quit Review Lab", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appItem.submenu = appMenu
        let editItem = NSMenuItem()
        menu.addItem(editItem)
        let edit = NSMenu(title: "Edit")
        edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        editItem.submenu = edit
        NSApplication.shared.mainMenu = menu
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}
