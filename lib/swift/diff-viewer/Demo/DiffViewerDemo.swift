import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer
import SwiftUI

/// A small conversation card, the example the demo can insert below a line.
struct DemoInlineCard: View {
    let index: Int
    @State private var reply = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "bubble.left")
                    .foregroundStyle(.secondary)
                Text(index == 0 ? "Reviewer" : "Reviewer \(index + 1)")
                    .font(.caption)
                    .bold()
            }
            Text(index == 0
                 ? "Could this be called with an empty collection?"
                 : "A second thought on this line.")
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 6) {
                TextField("Reply", text: $reply)
                    .textFieldStyle(.roundedBorder)
                Button("Send") {}
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 8)
            .fill(Color(nsColor: .controlBackgroundColor)))
        .overlay(RoundedRectangle(cornerRadius: 8)
            .stroke(Color(nsColor: .separatorColor)))
    }
}

@main
struct DiffViewerDemo {
    @MainActor
    static func main() {
        do {
            // `bazel run` starts in the runfiles tree; paths are the caller's.
            let directory = ProcessInfo.processInfo.environment["BUILD_WORKING_DIRECTORY"]
                ?? FileManager.default.currentDirectoryPath
            let options = try DemoOptions(arguments: Array(CommandLine.arguments.dropFirst()),
                                          relativeTo: URL(fileURLWithPath: directory, isDirectory: true))
            switch options.command {
            case .capture: try capture(options)
            case .bench: try Benchmark(options).run()
            case .time: try time(options)
            case .context: try ContextEvaluation.run(options)
            }
        } catch {
            let failure = error as? DemoError ?? DemoError(message: error.localizedDescription)
            FileHandle.standardError.write(Data("diff_viewer_demo: \(failure.message)\n".utf8))
            exit(failure.exitCode)
        }
    }

    @MainActor
    private static func capture(_ options: DemoOptions) throws {
        let example = options.comments.map { DemoCommentExample($0) }
        let (document, contents): (DiffDocument, DemoContents?) =
            try example == nil ? DemoContents.open(options) : (DemoCommentExample.document, nil)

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
        let view = DiffNSView(frame: frame, theme: options.appearance.theme, mode: options.mode,
                              highlighter: DiffHighlighter(), contents: contents)
        view.showsMoves = options.showsMoves
        view.wrapsLines = options.wrapsLines
        view.contextPolicy = options.contextPolicy
        view.linePickingEnabled = options.pick != nil || options.hover != nil || !options.keys.isEmpty
        view.marks = try options.marks.enumerated().map { index, mark in
            DiffLineMark(id: "mark-\(index)",
                         address: DiffLineAddress(file: try file(mark.path), side: mark.side,
                                                  lineNumber: mark.line),
                         symbol: mark.symbol, accessibilityLabel: "Mark \(index + 1)", count: mark.count)
        }
        view.inlineContent = try options.inlineContent.enumerated().map { index, spec in
            let file = try file(spec.path)
            if spec.first == spec.last {
                return DiffInlineContent(
                    id: "demo-inline-\(index)",
                    address: DiffLineAddress(file: file, side: spec.side, lineNumber: spec.first)) {
                    DemoInlineCard(index: index)
                }
            }
            let range = try inlineRange(
                first: DiffLineAddress(file: file, side: spec.side, lineNumber: spec.first),
                last: DiffLineAddress(file: file, side: spec.side, lineNumber: spec.last))
            return DiffInlineContent(id: "demo-inline-\(index)", range: range) {
                DemoInlineCard(index: index)
            }
        }
        if let pick = options.pick {
            let file = try file(pick.path)
            view.pickedRange = DiffLineRange(
                first: DiffLineAddress(file: file, side: pick.side, lineNumber: pick.first),
                last: DiffLineAddress(file: file, side: pick.side, lineNumber: pick.last))
        }
        window.contentView = view
        // Whether scroll bars show depends on this machine's settings.
        view.scrollView.hasVerticalScroller = false
        view.scrollView.hasHorizontalScroller = false
        view.document = document
        view.layoutSubtreeIfNeeded()
        if let example {
            view.commentDrafts = example.drafts
            view.commenting = example.backend
            if let pick = example.pick { view.pickedRange = pick }
        }
        if let hover = options.hover {
            let file = try file(hover.path)
            view.canvas.showAddButton(at: DiffLineAddress(file: file, side: hover.side,
                                                          lineNumber: hover.first))
        }
        for path in options.collapse { view.setCollapsed(true, file: try file(path)) }
        if let path = options.scrollTo { view.scroll(to: try file(path)) }

        // Changed words, wide lines, colour and computed diffs are all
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
        if let example {
            // What the backend publishes, and how a send ends, arrive on
            // later turns of the main actor.
            func wait(until done: () -> Bool) throws {
                let deadline = Date(timeIntervalSinceNow: 30)
                while !done() {
                    guard Date() < deadline else { throw DemoError(message: "timed out preparing the comments") }
                    RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
                }
                try drawAndSettle()
            }
            let expected = example.backend.count
            try wait { view.commentController?.conversations.count == expected }
            if example.sends, let composer = view.commentController?.activeComposer {
                composer.submit()
                try wait { composer.isSubmitting || composer.error != nil }
                if example.backend.behaviour == .failing { try wait { composer.error != nil } }
            }
            try drawAndSettle()
        }
        if let expand = options.expand {
            view.expandEveryGap(expand)
            try drawAndSettle()
        }
        // Scrolling sideways needs the line widths found above.
        view.scroll(by: options.scrollBy)
        try drawAndSettle()
        for key in options.keys {
            let text = String(key)
            guard let event = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                               timestamp: 0, windowNumber: window.windowNumber,
                                               context: nil, characters: text, charactersIgnoringModifiers: text,
                                               isARepeat: false, keyCode: 0) else {
                throw DemoError(message: "could not create capture key event")
            }
            view.keyDown(with: event)
        }
        if let select = options.select {
            func point(_ point: CGPoint) -> CGPoint { view.canvas.convert(point, from: view) }
            guard let selection = view.canvas.selection(from: point(select.from), to: point(select.to)) else {
                throw DemoError(message: "nothing to select")
            }
            view.canvas.selection = selection
        }
        guard let png = view.bitmap(scale: options.scale)?.representation(using: .png, properties: [:]) else {
            throw DemoError(message: "could not render the view")
        }
        guard let output = options.output else { throw DemoError.usage("capture needs --output") }
        try png.write(to: output)
        print(output.path)
    }

    private static func inlineRange(first: DiffLineAddress, last: DiffLineAddress) throws -> DiffLineRange {
        guard let range = DiffLineRange(first: first, last: last) else {
            throw DemoError(message: "inline content range must stay on one side of one file")
        }
        return range
    }

    /// Prints how long computing the diff of two files takes.
    private static func time(_ options: DemoOptions) throws {
        let old = try Data(contentsOf: options.inputs[0])
        let new = try Data(contentsOf: options.inputs[1])
        let name = options.inputs[1].lastPathComponent
        let input = DiffFileInput(oldPath: name, newPath: name, status: .modified,
                                  source: .contents(old: old, new: new))
        var computed: DiffDocument?
        let times = (0..<options.runs).map { _ in
            ContinuousClock().measure { computed = DiffDocument(files: [input]) }
        }.sorted()
        let changed = computed?.files[0].hunks.flatMap(\.lines).count { $0.kind != .context } ?? 0
        func milliseconds(_ duration: Duration) -> String {
            String(format: "%.1f ms", duration / .milliseconds(1))
        }
        func count(_ data: Data) -> Int { data.count { $0 == UInt8(ascii: "\n") } }
        print("""
        \(count(old)) old and \(count(new)) new lines, \(changed) changed lines in the diff
        \(options.runs) runs: median \(milliseconds(times[times.count / 2])), \
        fastest \(milliseconds(times[0])), slowest \(milliseconds(times[times.count - 1]))
        """)
    }
}
