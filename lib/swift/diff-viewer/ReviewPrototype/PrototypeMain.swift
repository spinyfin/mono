import AppKit
import Combine
import SwiftUI

@main
struct PrototypeMain {
    @MainActor
    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        // AppKit owns the main thread outside a Swift concurrency job. Running
        // its blocking event loop inside async main starves main-actor work.
        Task { await start() }
        app.run()
    }

    @MainActor
    private static func start() async {
        do {
            let arguments = Array(CommandLine.arguments.dropFirst())
            let directory = try fixtureDirectory()
            let samples = try await Task.detached { try ReviewSample.load(from: directory) }.value
            let state = ReviewState(samples: samples)
            if arguments == ["--live-probe"] {
                LiveDiffVerification.start(state: state)
                return
            }
            if arguments == ["--verify-live"] {
                try await LiveViewVerification.run(samples: samples)
                exit(0)
            }
            if arguments == ["--verify"] {
                try PrototypeVerification.run(state)
                try await ReadingPositionVerification.run(samples: samples)
                try await HeadingVerification.run(samples: samples)
                exit(0)
            }
            if arguments == ["--verify-names"] {
                try await AnnotationVerification.run(samples: samples)
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture-names" {
                try await AnnotationCapture.run(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture-feedback" {
                try await FeedbackCapture.run(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture-revision" {
                try await RevisionCapture.run(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture-openings" {
                try await PrototypeCapture.runOpenings(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            if arguments.count == 2, arguments[0] == "--capture" {
                try await PrototypeCapture.run(samples: samples, output: URL(fileURLWithPath: arguments[1]))
                exit(0)
            }
            guard arguments.isEmpty else {
                throw PrototypeError("Usage: review_prototype [--verify | --verify-names | --verify-live | --live-probe | --capture DIR | --capture-revision DIR | --capture-feedback DIR | --capture-names DIR | --capture-openings DIR]")
            }
            let app = NSApplication.shared
            app.setActivationPolicy(.regular)
            let delegate = PrototypeDelegate(state: state)
            app.delegate = delegate
            delegate.openWindow()
            app.activate(ignoringOtherApps: true)
            self.delegate = delegate
        } catch {
            FileHandle.standardError.write(Data("review_prototype: \(error)\n".utf8))
            exit(1)
        }
    }

    @MainActor private static var delegate: PrototypeDelegate?

    private static func fixtureDirectory() throws -> URL {
        let relative = "lib/swift/diff-viewer/ReviewPrototype/Fixtures"
        let environment = ProcessInfo.processInfo.environment
        let executable = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        let roots = [
            executable.path + ".runfiles/_main",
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
private final class PrototypeWindow: NSWindow {
    var appearanceObservation: AnyCancellable?
}

@MainActor
final class PrototypeDelegate: NSObject, NSApplicationDelegate {
    let state: ReviewState
    var window: NSWindow?
    init(state: ReviewState) { self.state = state }

    /// Native overlays are siblings of the SwiftUI reader. A hosting view owns
    /// its own rendering hierarchy and must not also own manually added cards.
    static func contentRoot<V: View>(_ view: V, size: NSSize) -> NSView {
        let root = NSView(frame: NSRect(origin: .zero, size: size))
        let host = NSHostingView(rootView: view)
        host.sizingOptions = []
        host.frame = root.bounds
        host.autoresizingMask = [.width, .height]
        root.addSubview(host)
        return root
    }

    static func makeWindow(state: ReviewState, available: NSRect? = nil) -> NSWindow {
        let window = PrototypeWindow(contentRect: NSRect(x: 0, y: 0, width: 1_440, height: 1_000),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.title = "Review Lab — local interactive prototype"
        window.minSize = NSSize(width: 680, height: 740)
        window.contentView = contentRoot(ReviewScreen(state: state), size: NSSize(width: 1440, height: 1000))
        // ReviewState publishes synchronously on the main actor. A native root
        // needs an explicit window appearance for both SwiftUI and its cards.
        window.appearanceObservation = state.$appearance.sink { [weak window] value in
            MainActor.assumeIsolated {
                window?.appearance = NSAppearance(named: value == "Dark" ? .darkAqua : .aqua)
            }
        }
        let screen = available ?? window.screen?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 1028)
        let content = window.contentRect(forFrameRect: screen).size
        window.setContentSize(NSSize(width: min(1440, content.width), height: min(1000, content.height)))
        window.center()
        window.isReleasedWhenClosed = false
        return window
    }

    func openWindow() {
        let window = Self.makeWindow(state: state)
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
