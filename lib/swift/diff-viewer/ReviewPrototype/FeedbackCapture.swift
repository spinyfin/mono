import AppKit
import SwiftUI

/// One headless batch for the prose/code comparison, at original point scale.
@MainActor
enum FeedbackCapture {
    static func run(samples: [ReviewSample], output: URL) async throws {
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        var attachments: [String] = []
        for design in ReviewDesign.allCases {
            for appearance in ["Light", "Dark"] {
                let widths: [CGFloat] = design == .follow || design == .demand ? [1280, 1440, 1950] : [1440]
                var entries: [(String, NSBitmapImageRep)] = []
                for width in widths {
                    let state = ReviewState(samples: samples)
                    state.design = design
                    state.appearance = appearance
                    state.open(0)
                    state.depth = .keyLines
                    let label = "Medium, passage 1, Key lines, \(Int(width))pt"
                    entries.append((label, try await PrototypeCapture.render(state, size: NSSize(width: width, height: 1000))))
                }
                if design == .baseline || design == .margin {
                    for depth in [DetailDepth.fullDiff, .context] {
                        let state = ReviewState(samples: samples)
                        state.design = design
                        state.appearance = appearance
                        state.open(0)
                        state.depth = depth
                        entries.append((depth.title, try await PrototypeCapture.render(state, size: NSSize(width: 1440, height: 1000))))
                    }
                }
                try save(entries, title: "\(design.rawValue), \(appearance)", output: output, attachments: &attachments)
            }
        }
        for appearance in ["Light", "Dark"] {
            var entries: [(String, NSBitmapImageRep)] = []
            for sample in [0, 2] {
                let state = ReviewState(samples: samples)
                state.chooseSample(sample)
                state.design = .follow
                state.appearance = appearance
                state.open(0)
                state.depth = .keyLines
                entries.append(("\(state.sample.fixture.size), passage 1, Key lines", try await PrototypeCapture.render(state, size: NSSize(width: 1440, height: 1000))))
            }
            try save(entries, title: "Other samples, Follow along, \(appearance)", output: output, attachments: &attachments)
            var proof: [(String, NSBitmapImageRep)] = []
            for scene in ["Test assertions", "Policy defaults", "Explanation conversation", "Code conversation"] {
                let state = ReviewState(samples: samples)
                state.design = .follow
                state.appearance = appearance
                state.open(scene == "Test assertions" ? 3 : scene == "Policy defaults" ? 1 : 0)
                if scene == "Explanation conversation" {
                    state.comment(on: "Narrative · \(state.passage.title)")
                } else if scene == "Code conversation" {
                    let document = state.keyDocument
                    guard let line = document.files.flatMap(\.hunks).flatMap(\.lines).first(where: {
                        $0.kind == .addition && document.text(in: $0.byteRange)?.contains(state.passage.key) == true
                    }), let number = line.newLineNumber else { throw PrototypeError("Missing comment anchor") }
                    state.comment(onCode: state.passage.path, side: .new, line: number,
                                  text: document.text(in: line.byteRange) ?? "")
                }
                if state.feedbackAnchor != nil {
                    state.draft = state.passage.question
                    state.submit()
                }
                proof.append((scene, try await PrototypeCapture.render(state, size: NSSize(width: 1440, height: 1000))))
            }
            try save(proof, title: "Evidence and conversations, Follow along, \(appearance)", output: output, attachments: &attachments)
        }
        try (attachments.joined(separator: "\n") + "\n").write(to: output.appendingPathComponent("attachments.tsv"), atomically: true, encoding: .utf8)
        print("Captured \(attachments.count) comparison sheets in never-presented windows.")
    }

    private static func save(_ entries: [(String, NSBitmapImageRep)], title: String, output: URL, attachments: inout [String]) throws {
        let width = Int(entries.map { $0.1.size.width }.max() ?? 1440)
        let height = entries.count * 1036
        guard let bitmap = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: width, pixelsHigh: height,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
            bytesPerRow: 0, bitsPerPixel: 0), let context = NSGraphicsContext(bitmapImageRep: bitmap) else {
            throw PrototypeError("Cannot allocate comparison sheet")
        }
        bitmap.size = NSSize(width: width, height: height)
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current = context
        NSColor.windowBackgroundColor.setFill()
        NSRect(origin: .zero, size: bitmap.size).fill()
        for (index, entry) in entries.enumerated() {
            let y = CGFloat(entries.count - index - 1) * 1036
            ("\(title) / \(entry.0)" as NSString).draw(at: NSPoint(x: 14, y: y + 1008),
                withAttributes: [.font: NSFont.systemFont(ofSize: 16), .foregroundColor: NSColor.labelColor])
            entry.1.draw(in: NSRect(x: 0, y: y, width: entry.1.size.width, height: entry.1.size.height))
        }
        let path = output.appendingPathComponent("\(title).png")
        try PrototypeCapture.write(bitmap, to: path)
        attachments.append("\(path.path)\t\(title): \(entries.map(\.0).joined(separator: "; ")). Real prototype and DiffViewer, never-presented windows, original point scale.")
    }
}
