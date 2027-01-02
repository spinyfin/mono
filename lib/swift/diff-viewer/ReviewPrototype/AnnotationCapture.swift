import AppKit
import DiffViewer
import SwiftUI

/// The same real screens before and after supplying names and complete files.
@MainActor
enum AnnotationCapture {
    static func run(samples: [ReviewSample], output: URL) async throws {
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        var attachments: [String] = []
        for appearance in ["Light", "Dark"] {
            for sideBySide in [false, true] {
                let mode = sideBySide ? "Side by side" : "Unified"
                var entries: [(String, NSBitmapImageRep)] = []
                for sample in samples.indices {
                    let state = ReviewState(samples: samples)
                    state.chooseSample(sample)
                    state.design = .demand
                    state.appearance = appearance
                    state.diffMode = sideBySide ? .sideBySide : .unified
                    state.open(sample == 0 ? 0 : 1)
                    let label = "\(state.sample.fixture.size), key lines"
                    entries.append((label, try await render(state, sideBySide: sideBySide)))
                }
                let state = ReviewState(samples: samples)
                state.design = .demand
                state.appearance = appearance
                state.diffMode = sideBySide ? .sideBySide : .unified
                state.open(1)
                entries.append(("Medium, name card", try await render(state, sideBySide: sideBySide, openName: true)))
                let path = output.appendingPathComponent("\(appearance)-\(mode).png")
                try PrototypeCapture.write(try PrototypeCapture.sheet(entries, title: "Open on demand · \(appearance) · \(mode)"), to: path)
                attachments.append("\(path.path)\tOpen on demand, \(appearance), \(mode): small, medium and large key lines; medium name card. Real prototype and DiffViewer in never-presented windows, original point scale.")
            }
        }
        try (attachments.joined(separator: "\n") + "\n").write(to: output.appendingPathComponent("attachments.tsv"), atomically: true, encoding: .utf8)
    }

    private static func render(_ state: ReviewState, sideBySide: Bool, openName: Bool = false) async throws -> NSBitmapImageRep {
        try await PrototypeCapture.render(ReviewScreen(state: state), size: NSSize(width: 1440, height: 1000),
                                          dark: state.appearance == "Dark") { host in
            guard let diff = LiveDiffVerification.diffs(host).first else { throw PrototypeError("No capture diff") }
            diff.mode = sideBySide ? .sideBySide : .unified
            if openName {
                guard let names = AnnotationVerification.hosts(host).first else { throw PrototypeError("No name card host") }
                _ = try AnnotationVerification.activate("consecutiveFailureThreshold", in: names)
                try await Task.sleep(for: .milliseconds(600))
                host.layoutSubtreeIfNeeded()
                guard let card = names.card, card.superview === host else {
                    throw PrototypeError("Pinned capture card disappeared after layout")
                }
            }
        }
    }
}
