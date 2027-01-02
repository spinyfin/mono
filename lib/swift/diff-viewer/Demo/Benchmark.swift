import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer
import SwiftUI

/// Opens a patch in a window that is never presented, then scrolls and jumps
/// through it on a fixed script.
///
/// The view is hidden too, so AppKit draws nothing of its own accord and every
/// draw is one the script asks for and times. Left visible in an unpresented
/// window, each scroll also redraws the whole viewport into a layer, which a
/// window on screen does not do.
@MainActor
struct Benchmark {
    private static let scrollRuns = 8
    private static let stepsPerRun = 50

    private let options: DemoOptions
    private let view: DiffNSView
    private let window: NSWindow
    /// A scroll step exposes an eighth of the viewport.
    private let step: CGFloat
    /// `cacheDisplay` draws as much of a view as fits the bitmap it is given,
    /// whatever rectangle it is asked for, so each size of draw needs its own.
    /// Both are allocated before the memory baseline.
    private let screen: NSBitmapImageRep
    private let strip: NSBitmapImageRep
    private let watch = MainThreadWatch()

    init(_ options: DemoOptions) throws {
        self.options = options
        NSApplication.shared.setActivationPolicy(.prohibited)
        let appearance = NSAppearance(named: options.appearance.name)
        NSApplication.shared.appearance = appearance
        let frame = NSRect(origin: .zero, size: options.size)
        window = NSWindow(contentRect: frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = appearance
        view = DiffNSView(frame: frame, theme: options.appearance.theme, mode: options.mode,
                          highlighter: options.highlight ? DiffHighlighter() : nil)
        view.showsMoves = options.showsMoves
        view.wrapsLines = options.wrapsLines
        view.contextPolicy = options.contextPolicy
        window.contentView = view
        view.scrollView.hasVerticalScroller = false
        view.scrollView.hasHorizontalScroller = false
        view.isHidden = true
        view.layoutSubtreeIfNeeded()
        step = (options.size.height / 8).rounded()
        screen = try Self.bitmap(size: options.size, scale: options.scale)
        strip = try Self.bitmap(size: NSSize(width: options.size.width, height: step), scale: options.scale)
    }

    func run() throws {
        var load = [0.0]
        getloadavg(&load, 1)
        // Touches the bitmaps, and lets AppKit finish starting up, as it has in
        // an app that is about to show a diff.
        let visible = view.scrollView.documentVisibleRect
        draw(view.canvas, visible, into: screen)
        draw(view.canvas, NSRect(x: 0, y: 0, width: visible.width, height: step), into: strip)
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 1))
        let baseline = try Footprint.current()

        SyntaxProfile.start()

        // Opening.
        let patch = options.inputs[0]
        var data: Data? = try Data(contentsOf: patch)
        let bytes = data?.count ?? 0
        let start = ContinuousClock.now
        let (document, parse) = try parse(&data)
        guard !document.files.isEmpty else { throw DemoError(message: "no files in \(patch.path)") }
        let contents = try DemoContents.provider(options, for: document).map(ArrivalContents.init)
        view.contents = contents
        if options.inlineCount > 0 {
            view.inlineContent = Self.inlineContent(count: options.inlineCount, document: document)
        }
        let laidOut = view.canvas.laidOutLines
        var rows = 0
        let openTurn = time {
            view.document = document
            view.layoutSubtreeIfNeeded()
            rows = drawViewport()
        }
        let firstFrame = milliseconds(since: start)
        let linesAtOpen = view.canvas.laidOutLines - laidOut
        var longestBlock = openTurn
        let settled = try settle()
        longestBlock = max(longestBlock, settled.longest, settled.redraw)
        // Everything asked for near the top of the document is drawn by now.
        let coloured = options.highlight ? contents?.arrived.map { milliseconds(since: $0) } : nil
        let opened = try Footprint.current()
        let syntaxPhases = SyntaxProfile.milliseconds

        let scroll = try scrollSteps()
        let jumps = try jumps(through: document)
        let after = try Footprint.current()
        let shown = try footprintWithLayers()

        let report = BenchmarkReport(
            syntaxPhasesMS: syntaxPhases.mapValues(rounded), syntaxSpanBytes: view.syntaxSpanBytes,
            environment: .init(processor: Self.processor, system: ProcessInfo.processInfo.operatingSystemVersionString,
                               optimised: !_isDebugAssertConfiguration(), loadAverage: rounded(load[0])),
            viewport: .init(width: Int(options.size.width), height: Int(options.size.height), scale: options.scale,
                            mode: options.mode == .unified ? "unified" : "side-by-side",
                            highlight: options.highlight, inlineContent: options.inlineCount),
            patch: .init(name: patch.lastPathComponent, bytes: bytes, files: document.files.count),
            open: .init(parseMS: rounded(parse), firstFrameMS: rounded(firstFrame),
                        longestMainThreadBlockMS: rounded(longestBlock), rowsDrawn: rows, linesLaidOut: linesAtOpen,
                        contentsColouredMS: coloured.map(rounded),
                        moveDetectionMS: view.lastMoveDetectionMS.map(rounded),
                        overlayApplyMS: view.lastOverlayApplyMS.map(rounded),
                        showsMoves: options.showsMoves),
            scrollStep: scroll,
            jump: jumps,
            memory: .init(baselineMB: rounded(baseline.current), openedMB: rounded(opened.current - baseline.current),
                          addedMB: rounded(after.current - baseline.current),
                          peakAddedMB: rounded(after.peak - baseline.current),
                          addedWithLayersMB: rounded(shown.current - baseline.current)))

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        let json = try encoder.encode(report) + Data("\n".utf8)
        if let output = options.output {
            try json.write(to: output)
        } else {
            FileHandle.standardOutput.write(json)
        }
    }

    // MARK: The script

    /// `count` example conversations spread over the document's lines.
    private static func inlineContent(count: Int, document: DiffDocument) -> [DiffInlineContent] {
        var addresses: [DiffLineAddress] = []
        for file in document.files {
            for hunk in file.hunks {
                for line in hunk.lines {
                    if let address = line.address(in: file.id, side: .new) { addresses.append(address) }
                }
            }
        }
        guard !addresses.isEmpty else { return [] }
        return (0..<count).map { index in
            let address = addresses[min(addresses.count - 1, index * addresses.count / count)]
            return DiffInlineContent(id: "bench-inline-\(index)", address: address) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Comment \(index + 1)")
                        .font(.system(size: 11, weight: .semibold))
                    Text("Benchmark inline content")
                        .font(.system(size: 11))
                }
                .padding(6)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 4)
                    .fill(Color(nsColor: .controlBackgroundColor)))
            }
        }
    }

    /// Parses on another thread, as a host does, and takes the bytes so that
    /// only the document holds them afterwards.
    private func parse(_ data: inout Data?) throws -> (DiffDocument, Double) {
        var result: (DiffDocument, Double)?
        if let bytes = data {
            data = nil
            Task {
                result = await Task.detached(priority: .userInitiated) {
                    let start = ContinuousClock.now
                    let document = DiffDocument(patch: bytes)
                    return (document, milliseconds(since: start))
                }.value
            }
        }
        try wait { result != nil }
        guard let result else { throw DemoError(message: "could not parse the patch") }
        return result
    }

    /// Runs of steps down the document, spread over its whole length.
    private func scrollSteps() throws -> BenchmarkReport.Timings {
        var samples = Samples()
        for run in 0..<Self.scrollRuns {
            let clip = view.scrollView.contentView.bounds
            let end = max(0, view.canvas.frame.height - clip.height)
            let origin = (end * CGFloat(run) / CGFloat(Self.scrollRuns)).rounded()
            view.scroll(by: CGPoint(x: 0, y: origin - clip.minY))
            _ = drawViewport()
            _ = try settle()

            for _ in 0..<Self.stepsPerRun {
                let top = view.scrollView.contentView.bounds.minY
                let laidOut = view.canvas.laidOutLines
                var rows = 0
                var moved: CGFloat = 0
                var elapsed = time {
                    view.scroll(by: CGPoint(x: 0, y: step))
                    let visible = view.scrollView.documentVisibleRect
                    moved = visible.minY - top
                    guard moved > 0 else { return }
                    // The strip the step brought into view. The last step of
                    // the document may move less, and redraws a little more.
                    draw(view.canvas, NSRect(x: visible.minX, y: visible.maxY - step,
                                             width: visible.width, height: step), into: strip)
                    rows = view.canvas.paintedRows
                    drawStickyHeader()
                }
                // The end of the document.
                guard moved > 0 else { break }
                let settled = try settle()
                elapsed += settled.busy + settled.redraw
                samples.add(elapsed, rows: rows, lines: view.canvas.laidOutLines - laidOut)
            }
        }
        return samples.timings
    }

    /// Visits every file, alternating between the two ends so that each jump
    /// lands far from the last.
    private func jumps(through document: DiffDocument) throws -> BenchmarkReport.Timings {
        var samples = Samples()
        let count = document.files.count
        for turn in 0..<count {
            let index = turn.isMultiple(of: 2) ? count - 1 - turn / 2 : turn / 2
            let laidOut = view.canvas.laidOutLines
            var rows = 0
            let elapsed = time {
                view.scroll(to: document.files[index].id)
                rows = drawViewport()
            }
            samples.add(elapsed, rows: rows, lines: view.canvas.laidOutLines - laidOut)
            _ = try settle()
        }
        return samples.timings
    }

    /// Lets AppKit draw the view itself, and waits for the drawables it used
    /// on the way to be released.
    private func footprintWithLayers() throws -> Footprint {
        view.isHidden = false
        view.needsDisplay = true
        view.canvas.needsDisplay = true
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 5))
        return try Footprint.current()
    }

    // MARK: Drawing

    private func drawViewport() -> Int {
        draw(view.canvas, view.scrollView.documentVisibleRect, into: screen)
        let rows = view.canvas.paintedRows
        drawStickyHeader()
        return rows
    }

    private func drawStickyHeader() {
        if !view.stickyHeader.isHidden { draw(view.stickyHeader, view.stickyHeader.bounds, into: strip) }
    }

    /// Draws `rect` of a view at the top left of a bitmap.
    private func draw(_ target: NSView, _ rect: NSRect, into bitmap: NSBitmapImageRep) {
        view.effectiveAppearance.performAsCurrentDrawingAppearance {
            target.cacheDisplay(in: rect, to: bitmap)
        }
    }

    private static func bitmap(size: NSSize, scale: Int) throws -> NSBitmapImageRep {
        guard let blank = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: Int(size.width) * scale, pixelsHigh: Int(size.height) * scale,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
            let bitmap = blank.retagging(with: .sRGB)
        else { throw DemoError(message: "could not make a bitmap") }
        bitmap.size = size
        return bitmap
    }

    // MARK: Waiting and timing

    private func wait(until done: () -> Bool) throws {
        let deadline = Date(timeIntervalSinceNow: 60)
        while !done() {
            guard Date() < deadline else { throw DemoError(message: "timed out preparing the view") }
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.001))
        }
    }

    /// Waits for work done off the main thread and draws what it changed: changed
    /// words and colour.
    /// `busy` is the main thread's time taking the results, without `redraw`.
    private func settle() throws -> (busy: Double, longest: Double, redraw: Double) {
        watch.reset()
        // At least one turn, for resizing asked for during a draw.
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.001))
        try wait { view.isSettled }
        let (busy, longest) = (watch.total, watch.longest)
        let damage = view.canvas.takeArrivedArea().intersection(view.scrollView.documentVisibleRect).integral
        var redraw = 0.0
        if !damage.isEmpty {
            try autoreleasepool {
                let bitmap = try Self.bitmap(size: damage.size, scale: options.scale)
                redraw = time { draw(view.canvas, damage, into: bitmap) }
            }
        }
        return (busy, longest, redraw)
    }

    private func time(_ work: () -> Void) -> Double {
        let start = ContinuousClock.now
        work()
        return milliseconds(since: start)
    }

    private static var processor: String {
        var size = 0
        sysctlbyname("machdep.cpu.brand_string", nil, &size, nil, 0)
        var name = [UInt8](repeating: 0, count: size)
        sysctlbyname("machdep.cpu.brand_string", &name, &size, nil, 0)
        return String(decoding: name.prefix { $0 != 0 }, as: UTF8.self)
    }
}
