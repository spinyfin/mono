import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer
import SwiftUI

/// Updates one mounted hierarchy, rather than rebuilding a screenshot per case.
@MainActor
enum LiveViewVerification {
    private static let referenceHighlighter = DiffHighlighter()
    static func run(samples: [ReviewSample]) async throws {
        let state = ReviewState(samples: samples)
        let window = PrototypeDelegate.makeWindow(
            state: state, available: NSRect(x: 0, y: 0, width: 1920, height: 1200))
        defer { window.contentView = nil; window.close() }
        guard let host = window.contentView else { throw PrototypeError("Missing live host") }
        try await settle(host)
        guard abs(host.bounds.width - 1440) < 1 else {
            throw PrototypeError("Initial window lost the side-by-side width: \(host.bounds.width)")
        }
        let small = PrototypeDelegate.makeWindow(
            state: ReviewState(samples: samples), available: NSRect(x: 0, y: 0, width: 900, height: 850))
        defer { small.contentView = nil; small.close() }
        guard small.frame.width <= 900, small.frame.height <= 850 else {
            throw PrototypeError("Window exceeds the available screen")
        }
        var checked = 0
        var coloured = 0
        for design in ReviewDesign.allCases {
            state.design = design
            try await settle(host)
            for appearance in ["Light", "Dark"] {
                state.appearance = appearance
                for sampleIndex in samples.indices {
                    state.chooseSample(sampleIndex)
                    for passageIndex in state.sample.fixture.passages.indices {
                        state.open(passageIndex)
                        for depth in DetailDepth.allCases {
                            state.depth = depth
                            try await settle(host)
                            let label = "\(design.id) / \(appearance) / \(state.sample.id) / \(state.passage.id) / \(depth.title)"
                            if depth == .explanation {
                                guard LiveDiffVerification.diffs(host).isEmpty else {
                                    throw PrototypeError("Why depth retained a stale diff: \(label)")
                                }
                            } else {
                                let expected = depth == .keyLines
                                    ? state.sample.keyLines[state.passage.id]! : state.fileDocument
                                if try await check(host, document: expected, dark: appearance == "Dark", label: label) { coloured += 1 }
                                checked += 1
                            }
                        }
                    }
                    state.openInventory(onlyUncovered: false)
                    for path in state.sample.paths where path.hasSuffix(".swift") || path.hasSuffix(".rs") {
                        state.filePath = path
                        try await settle(host)
                        if try await check(host, document: state.fileDocument, dark: appearance == "Dark", label: path) { coloured += 1 }
                        checked += 1
                    }
                    state.inventoryOpen = false
                }
            }
        }
        guard coloured > 0 else { throw PrototypeError("No coloured spans reached any live diff") }
        print("PASS: \(checked) mounted diff updates (\(coloured) coloured, \(checked - coloured) conservative plain-hunk results) across all designs, appearances, depths, passages, code files, and sample PRs")
        print("PASS: initial width=\(host.bounds.width)pt; small screen window=\(small.frame.size); body=\(ReviewStyle.bodySize)pt heading=\(ReviewStyle.headingSize)pt leading=\(ReviewStyle.leading)pt measure=\(ReviewStyle.proseWidth)pt")
    }

    private static func check(_ host: NSView, document: DiffDocument, dark: Bool, label: String) async throws -> Bool {
        let expected = document.snapshotID
        let file = document.files[0]
        let path = file.id.newPath ?? file.id.oldPath ?? ""
        // The shared parser deliberately leaves ambiguous partial hunks plain.
        // Derive that result from its public contract, without a path allowlist;
        // the live renderer must receive colour whenever the parser produces it.
        let highlights = try await referenceHighlighter.highlights(
            document: document, file: file.id,
            oldContents: document.fullContent(for: file, side: .old),
            newContents: document.fullContent(for: file, side: .new),
            language: URL(fileURLWithPath: path).pathExtension)
        let expectsColour = highlights.lines.values.contains { !$0.isEmpty }
        let deadline = ContinuousClock.now + .seconds(10)
        while true {
            let diffs = LiveDiffVerification.diffs(host)
            if let diff = diffs.last, diff.document?.snapshotID == expected,
               (diff.syntaxSpanBytes > 0) == expectsColour, diff.theme == (dark ? .dark : .light), diff.isSettled {
                // Draw the updated live snapshot, including the received colours.
                _ = diff.bitmap(scale: 1)
                return expectsColour
            }
            guard ContinuousClock.now < deadline else {
                let details = diffs.map { "snapshot=\(String(describing: $0.document?.snapshotID)) expected=\(expected) spans=\($0.syntaxSpanBytes) expectsColour=\(expectsColour) settled=\($0.isSettled) themeMatches=\($0.theme == (dark ? .dark : .light)) size=\($0.bounds.size)" }.joined(separator: "; ")
                throw PrototypeError("Live diff did not receive coloured spans: \(label); \(details)")
            }
            try await settle(host)
        }
    }

    private static func settle(_ host: NSView) async throws {
        try await Task.sleep(for: .milliseconds(80))
        host.layoutSubtreeIfNeeded()
        for diff in LiveDiffVerification.diffs(host) { _ = diff.bitmap(scale: 1) }
    }
}
