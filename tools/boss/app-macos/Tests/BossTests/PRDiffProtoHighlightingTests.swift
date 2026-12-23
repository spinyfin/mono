import AppKit
import SwiftUI
import XCTest
@testable import Boss
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
#endif

@MainActor
final class PRDiffProtoHighlightingTests: XCTestCase {
    func testSwitchDefaultsOnAndCanBeTurnedOff() {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        XCTAssertTrue(model.isNativeDiffProtoHighlightingEnabled)
        model.featureFlags = [flag(false)]
        XCTAssertFalse(model.isNativeDiffProtoHighlightingEnabled)
    }

    #if canImport(DiffViewer)
    func testSwitchedOffHighlighterLeavesOnlyProtoPlain() async throws {
        let document = DiffDocument(patch: Data("""
        --- a/card.proto
        +++ b/card.proto
        @@ -1 +1 @@
        -message Old {}
        +message New {}
        --- a/card.swift
        +++ b/card.swift
        @@ -1 +1 @@
        -struct Old {}
        +struct New {}
        """.utf8))
        XCTAssertEqual(document.files.count, 2)
        let proto = document.files[0].id
        let swift = document.files[1].id

        func colours(_ file: DiffFileID, _ language: String, highlightsProto: Bool) async throws -> DiffSyntaxHighlights {
            try await PRDiffHighlighter.highlighter(highlightsProto: highlightsProto).highlights(
                document: document, file: file, oldContents: nil, newContents: nil, language: language)
        }

        let on = try await colours(proto, "proto", highlightsProto: true)
        XCTAssertFalse(on.lines.isEmpty)
        for language in ["proto", "PROTO"] {
            let off = try await colours(proto, language, highlightsProto: false)
            XCTAssertTrue(off.lines.isEmpty)
            XCTAssertEqual(off.newStatus, .unsupportedLanguage)
        }
        let other = try await colours(swift, "swift", highlightsProto: false)
        XCTAssertFalse(other.lines.isEmpty)
    }

    func testTurningTheSwitchOffRedrawsAnOpenDiff() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        let file = PRDiffFile(path: "card.proto", additions: 1, deletions: 1, status: "modified",
                              omissionReason: nil, patch: "@@ -1 +1 @@\n-message Old {}\n+message New {}",
                              previousPath: nil)
        let diff = PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/1", baseSha: "base",
                                  headSha: "head", fetchedAt: "2026-12-17T15:00:00Z", files: [file])
        let reader = model.prDiffs.reader(for: diff.prUrl)
        model.prDiffs.contents.send = { _, id in id }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
        defer { window.close() }
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil { self.nativeView(window.contentView)?.document != nil }

        // A new document clears the selection, so losing it shows the rebuild.
        let view = try XCTUnwrap(nativeView(window.contentView))
        view.selectAll(nil)
        XCTAssertNotNil(view.selectedText)
        model.featureFlags = [flag(false)]
        try await waitUntil {
            self.nativeView(window.contentView)?.highlighter is PRDiffPlainProtoHighlighter
                && self.nativeView(window.contentView)?.selectedText == nil
        }
    }

    private func nativeView(_ view: NSView?) -> DiffNSView? {
        guard let view else { return nil }
        if let native = view as? DiffNSView { return native }
        return view.subviews.lazy.compactMap { self.nativeView($0) }.first
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while !condition(), Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertTrue(condition(), "Diff surface did not settle")
    }
    #endif

    private func flag(_ enabled: Bool) -> FeatureFlag {
        FeatureFlag(name: "native_diff_proto_highlighting", description: "", category: "app",
                    defaultEnabled: true, enabled: enabled, capabilityPresent: nil)
    }
}
