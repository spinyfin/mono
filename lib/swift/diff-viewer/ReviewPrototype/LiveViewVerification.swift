import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer
import SwiftUI

/// Updates one mounted hierarchy, rather than rebuilding a screenshot per case.
@MainActor
enum LiveViewVerification {
    static func run(samples: [ReviewSample]) async throws {
        let audit = HighlightAudit()
        let state = ReviewState(samples: samples, highlighter: audit)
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
                            let expected = depth == .keyLines ? state.keyDocument : state.fileDocument
                            try await check(host, document: expected, audit: audit, dark: appearance == "Dark", label: label)
                            coloured += 1
                            checked += 1
                        }
                    }
                    state.openInventory(onlyUncovered: false)
                    for path in state.sample.paths where HighlightLanguage(name: URL(fileURLWithPath: path).pathExtension) != nil {
                        state.filePath = path
                        try await settle(host)
                        try await check(host, document: state.fileDocument, audit: audit, dark: appearance == "Dark", label: path)
                        coloured += 1
                        checked += 1
                    }
                    state.inventoryOpen = false
                }
            }
        }
        guard coloured > 0 else { throw PrototypeError("No coloured spans reached any live diff") }
        print("PASS: \(checked) mounted diff updates with verified whole-file highlighting across all designs, appearances, depths, passages, supported files, and sample PRs")
        print("PASS: initial width=\(host.bounds.width)pt; small screen window=\(small.frame.size); body=\(ReviewStyle.bodySize)pt heading=\(ReviewStyle.headingSize)pt leading=\(ReviewStyle.leading)pt measure=\(ReviewStyle.proseWidth)pt")
    }

    private static func check(_ host: NSView, document: DiffDocument, audit: HighlightAudit, dark: Bool, label: String) async throws {
        let expected = document.snapshotID
        let deadline = ContinuousClock.now + .seconds(10)
        while true {
            let diffs = LiveDiffVerification.diffs(host)
            if let diff = diffs.last, diff.document?.snapshotID == expected,
               diff.contents is OriginalFiles, diff.syntaxSpanBytes > 0,
               diff.theme == (dark ? .dark : .light), diff.isSettled,
               await audit.complete(document) {
                guard let model = diff.model,
                      (0..<model.fileCount).allSatisfy({ model.headerNote(ofFile: $0) != .mismatch }) else {
                    throw PrototypeError("Verified source was rejected by the live viewer: \(label)")
                }
                // Draw the updated live snapshot, including the received colours.
                _ = diff.bitmap(scale: 1)
                return
            }
            guard ContinuousClock.now < deadline else {
                let details = diffs.map { "snapshot=\(String(describing: $0.document?.snapshotID)) expected=\(expected) spans=\($0.syntaxSpanBytes) settled=\($0.isSettled) themeMatches=\($0.theme == (dark ? .dark : .light)) size=\($0.bounds.size)" }.joined(separator: "; ")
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
