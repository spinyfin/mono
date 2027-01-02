import AppKit
import DiffViewer
import SwiftUI

@MainActor
enum PrototypeCapture {
    static func run(samples: [ReviewSample], output: URL) async throws {
        guard output.path.hasPrefix("/") else { throw PrototypeError("Capture needs an absolute output directory") }
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        NSApplication.shared.setActivationPolicy(.prohibited)
        var attachments: [String] = []
        var screenCount = 0
        for (designIndex, design) in ReviewDesign.allCases.enumerated() {
            var commentCaptures: [(String, NSBitmapImageRep)] = []
            for appearance in ["Light", "Dark"] {
                var captures: [(String, NSBitmapImageRep)] = []
                for scene in ["first-open", "mid-depth", "full-depth", "answered", "revision", "large",
                              "narrow", "narrow-first-open", "mid-width", "large-key-lines",
                              "large-freshness-key-lines", "all-changes"] {
                    let state = ReviewState(samples: samples)
                    state.design = design
                    state.appearance = appearance
                    configure(state, scene: scene)
                    let width: CGFloat = (scene == "narrow" || scene == "narrow-first-open") ? 760
                        : scene == "mid-width" ? 1_100 : 1_440
                    let size = NSSize(width: width, height: 1_000)
                    let bitmap: NSBitmapImageRep
                    do {
                        bitmap = try await render(state, size: size)
                    } catch {
                        throw PrototypeError("\(design.rawValue) / \(appearance) / \(scene): \(error)")
                    }
                    let stem = "\(designIndex)-\(appearance.lowercased())-\(scene)"
                    try write(bitmap, to: output.appendingPathComponent("\(stem).png"))
                    screenCount += 1
                    captures.append((scene, bitmap))
                }
                for group in 0..<(captures.count / 4) {
                    let entries = Array(captures[(group * 4)..<(group * 4 + 4)])
                    let caption = "\(design.rawValue), \(appearance.lowercased()): \(entries.map(\.0).joined(separator: ", ")). Real prototype, never-presented window; original-size panels."
                    let filename = "\(designIndex)-\(appearance.lowercased())-sheet-\(group + 1).png"
                    try write(try sheet(entries, title: "\(design.rawValue) · \(appearance)"), to: output.appendingPathComponent(filename))
                    attachments.append("\(output.appendingPathComponent(filename).path)\t\(caption)")
                }
                print("Captured \(design.rawValue), \(appearance): \(captures.count) states")
                for scene in ["code-answer", "narrative-revision"] {
                    let state = ReviewState(samples: samples)
                    state.design = design
                    state.appearance = appearance
                    state.open(0)
                    state.depth = .keyLines
                    if scene == "code-answer" {
                        let document = state.sample.keyLines[state.passage.id]!
                        guard let line = document.files.flatMap(\.hunks).flatMap(\.lines).first(where: {
                            $0.kind == .addition && document.text(in: $0.byteRange)?.contains(state.passage.key) == true
                        }), let number = line.newLineNumber else { throw PrototypeError("Missing comment anchor") }
                        state.comment(onCode: state.passage.path, side: .new, line: number,
                                      text: document.text(in: line.byteRange) ?? "")
                    } else {
                        state.comment(on: "Narrative · \(state.passage.title)")
                    }
                    state.requestChange = scene == "narrative-revision"
                    state.draft = state.requestChange ? state.passage.request : state.passage.question
                    state.submit()
                    let bitmap = try await render(state, size: NSSize(width: 1_440, height: 1_000))
                    try write(bitmap, to: output.appendingPathComponent("\(designIndex)-\(appearance.lowercased())-\(scene).png"))
                    screenCount += 1
                    commentCaptures.append(("\(appearance) · \(scene)", bitmap))
                }
            }
            let commentFile = output.appendingPathComponent("\(designIndex)-comments.png")
            try write(try sheet(commentCaptures, title: design.rawValue), to: commentFile)
            attachments.append("\(commentFile.path)\t\(design.rawValue): exact code-line answer and narrative revision, light and dark. Real prototype in never-presented windows; canned outcomes.")
        }
        try (attachments.joined(separator: "\n") + "\n").write(
            to: output.appendingPathComponent("attachments.tsv"), atomically: true, encoding: .utf8)
        print("\(screenCount) screens and \(attachments.count) contact sheets written to \(output.path)")
    }

    /// The first screen of each sample PR in Open on demand, before any passage is opened.
    static func runOpenings(samples: [ReviewSample], output: URL) async throws {
        guard output.path.hasPrefix("/") else { throw PrototypeError("Capture needs an absolute output directory") }
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        NSApplication.shared.setActivationPolicy(.prohibited)
        var attachments: [String] = []
        for appearance in ["Light", "Dark"] {
            for sample in samples.indices {
                let state = ReviewState(samples: samples)
                state.chooseSample(sample)
                state.design = .demand
                state.appearance = appearance
                let bitmap = try await PrototypeCapture.render(state, size: NSSize(width: 1_440, height: 1_000))
                let fixture = state.sample.fixture
                let path = output.appendingPathComponent("opening-\(fixture.number)-\(appearance.lowercased()).png")
                try PrototypeCapture.write(bitmap, to: path)
                attachments.append("\(path.path)\tOpen on demand, \(appearance.lowercased()): opening view of the \(fixture.size.lowercased()) sample, PR #\(fixture.number). Real prototype in a never-presented 1440×1000 window.")
            }
        }
        try (attachments.joined(separator: "\n") + "\n").write(
            to: output.appendingPathComponent("attachments.tsv"), atomically: true, encoding: .utf8)
        print("\(attachments.count) opening views written to \(output.path)")
    }

    private static func configure(_ state: ReviewState, scene: String) {
        if scene == "large" || scene.hasPrefix("large-") { state.chooseSample(2) }
        switch scene {
        case "first-open", "narrow-first-open", "large", "all-changes":
            break
        case "large-key-lines":
            state.open(1)
            state.depth = .keyLines
            state.revealRequest = RevealRequest(passage: state.passage.id)
        case "large-freshness-key-lines":
            state.open(4)
            state.depth = .keyLines
            state.revealRequest = RevealRequest(passage: state.passage.id)
        default:
            state.open(0)
            state.depth = scene == "full-depth" ? .context : .keyLines
        }
        if scene == "answered" || scene == "revision" {
            state.comment(on: scene == "answered" ? "PR chat · \(state.passage.title)" : "Guide · \(state.passage.title)")
            state.requestChange = scene == "revision"
            state.draft = state.requestChange ? state.passage.request : state.passage.question
            state.submit()
        }
        if scene == "all-changes" {
            state.openInventory(onlyUncovered: true)
        }
    }

    static func render(_ state: ReviewState, size: NSSize) async throws -> NSBitmapImageRep {
        try await render(ReviewScreen(state: state), size: size, dark: state.appearance == "Dark",
                         extraSettle: state.revealRequest != nil)
    }

    static func render<V: View>(_ view: V, size: NSSize, dark: Bool, extraSettle: Bool = false,
                                prepare: ((NSView) async throws -> Void)? = nil) async throws -> NSBitmapImageRep {
        let appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        NSApplication.shared.appearance = appearance
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = appearance
        let host = PrototypeDelegate.contentRoot(view, size: size)
        window.contentView = host
        defer { window.contentView = nil; window.close() }
        // Keep this real NSWindow unordered. SwiftUI and the diff view still
        // receive their normal layout, scroll geometry and drawing appearance.
        let deadline = Date().addingTimeInterval(20)
        var quietPasses = 0
        while quietPasses < 4 {
            guard Date() < deadline else { throw PrototypeError("Capture did not settle") }
            try await Task.sleep(for: .milliseconds(100))
            host.layoutSubtreeIfNeeded()
            let bitmap = try bitmap(size: size)
            appearance?.performAsCurrentDrawingAppearance { host.cacheDisplay(in: host.bounds, to: bitmap) }
            quietPasses = diffViews(host).allSatisfy(\.isSettled) ? quietPasses + 1 : 0
        }
        if extraSettle {
            for _ in 0..<6 {
                try await Task.sleep(for: .milliseconds(80))
                host.layoutSubtreeIfNeeded()
            }
        }
        try await prepare?(host)
        if prepare != nil {
            try await Task.sleep(for: .milliseconds(500))
            host.layoutSubtreeIfNeeded()
        }
        let result = try bitmap(size: size)
        appearance?.performAsCurrentDrawingAppearance { host.cacheDisplay(in: host.bounds, to: result) }
        return result
    }

    private static func diffViews(_ view: NSView) -> [DiffNSView] {
        (view as? DiffNSView).map { [$0] } ?? view.subviews.flatMap(diffViews)
    }

    private static func bitmap(size: NSSize) throws -> NSBitmapImageRep {
        guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size.width), pixelsHigh: Int(size.height),
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
            bytesPerRow: 0, bitsPerPixel: 0) else { throw PrototypeError("Bitmap allocation failed") }
        rep.size = size
        return rep
    }

    static func sheet(_ entries: [(String, NSBitmapImageRep)], title: String) throws -> NSBitmapImageRep {
        let size = NSSize(width: 2_880, height: 2_072)
        let rep = try bitmap(size: size)
        guard let context = NSGraphicsContext(bitmapImageRep: rep) else { throw PrototypeError("No graphics context") }
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current = context
        NSColor(calibratedWhite: 0.92, alpha: 1).setFill()
        NSRect(origin: .zero, size: size).fill()
        for (index, entry) in entries.enumerated() {
            let x = CGFloat(index % 2) * 1_440
            let y = CGFloat(1 - index / 2) * 1_036
            let attributes: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 16, weight: .semibold), .foregroundColor: NSColor.black]
            ("\(title) / \(entry.0)" as NSString).draw(at: NSPoint(x: x + 14, y: y + 1_008), withAttributes: attributes)
            entry.1.draw(in: NSRect(x: x + (1_440 - entry.1.size.width) / 2, y: y,
                                   width: entry.1.size.width, height: entry.1.size.height))
        }
        return rep
    }

    static func write(_ rep: NSBitmapImageRep, to output: URL) throws {
        guard let png = rep.representation(using: .png, properties: [:]) else { throw PrototypeError("PNG encoding failed") }
        try png.write(to: output)
    }
}
