import AppKit
import DiffModel
import DiffViewer

@main
struct DiffViewerDemo {
    @MainActor
    static func main() {
        do {
            // `bazel run` starts in the runfiles tree; paths are the caller's.
            let directory = ProcessInfo.processInfo.environment["BUILD_WORKING_DIRECTORY"]
                ?? FileManager.default.currentDirectoryPath
            try capture(DemoOptions(arguments: Array(CommandLine.arguments.dropFirst()),
                                    relativeTo: URL(fileURLWithPath: directory, isDirectory: true)))
        } catch {
            let failure = error as? DemoError ?? DemoError(message: error.localizedDescription)
            FileHandle.standardError.write(Data("diff_viewer_demo: \(failure.message)\n".utf8))
            exit(failure.exitCode)
        }
    }

    @MainActor
    private static func capture(_ options: DemoOptions) throws {
        let document = DiffDocument(patch: try Data(contentsOf: options.patch))
        guard !document.files.isEmpty else { throw DemoError(message: "no files in \(options.patch.path)") }

        func file(_ path: String) throws -> DiffFileID {
            guard let file = document.files.first(where: { $0.id.newPath == path || $0.id.oldPath == path }) else {
                throw DemoError(message: "no file '\(path)' in the patch")
            }
            return file.id
        }

        NSApplication.shared.setActivationPolicy(.prohibited)
        let appearance = NSAppearance(named: options.appearance.name)
        NSApplication.shared.appearance = appearance
        let frame = NSRect(origin: .zero, size: options.size)
        // Never ordered front, so nothing appears on screen.
        let window = NSWindow(contentRect: frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = appearance
        let view = DiffNSView(frame: frame, theme: options.appearance.theme)
        window.contentView = view
        // Whether scroll bars show depends on this machine's settings.
        view.scrollView.hasVerticalScroller = false
        view.scrollView.hasHorizontalScroller = false
        view.document = document
        view.layoutSubtreeIfNeeded()
        for path in options.collapse { view.setCollapsed(true, file: try file(path)) }
        if let path = options.scrollTo { view.scroll(to: try file(path)) }

        // Drawing asks for changed words and reports wide lines; both are
        // answered on later turns of the run loop.
        func drawAndSettle() throws {
            _ = view.bitmap(scale: options.scale)
            let deadline = Date(timeIntervalSinceNow: 30)
            repeat {
                guard Date() < deadline else { throw DemoError(message: "timed out preparing the view") }
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
            } while !view.isSettled
        }
        try drawAndSettle()
        // Scrolling sideways needs the line widths found above.
        view.scroll(by: options.scrollBy)
        try drawAndSettle()
        if let select = options.select {
            func position(_ point: CGPoint) throws -> DiffTextPosition {
                guard let position = view.canvas.position(at: view.canvas.convert(point, from: view)) else {
                    throw DemoError(message: "nothing to select")
                }
                return position
            }
            view.canvas.selection = DiffSelection(anchor: try position(select.from), head: try position(select.to))
        }
        guard let png = view.bitmap(scale: options.scale)?.representation(using: .png, properties: [:]) else {
            throw DemoError(message: "could not render the view")
        }
        try png.write(to: options.output)
        print(options.output.path)
    }
}
